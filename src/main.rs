#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

use filehop::copy::{self, Event, Options, Progress, Stats};
use filehop::format::{event_text, human_bytes, human_duration, summary};

/// Oldest log lines are dropped past this count.
const MAX_LOG_LINES: usize = 5000;
/// Transfer speed is averaged over this much recent time.
const SPEED_WINDOW: Duration = Duration::from_secs(5);
/// How often the progress display refreshes while copying.
const PROGRESS_REFRESH: Duration = Duration::from_millis(250);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FileHop")
            .with_inner_size([760.0, 600.0])
            .with_min_inner_size([520.0, 400.0])
            .with_drag_and_drop(true)
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
                    .expect("valid icon PNG"),
            ),
        ..Default::default()
    };
    eframe::run_native(
        "FileHop",
        options,
        Box::new(|_cc| Ok(Box::new(FileHop::default()))),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Overwrite {
    Skip,
    Always,
    IfNewer,
    IfChanged,
}

enum Msg {
    Event(Stats, Event),
    Done(Result<Stats, String>),
}

struct Job {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    started: Instant,
    stats: Stats,
    /// (time, processed bytes) within the last `SPEED_WINDOW`, oldest first.
    samples: VecDeque<(Instant, u64)>,
}

impl Job {
    fn sample(&mut self, now: Instant) {
        let done = self.progress.done_bytes.load(Ordering::Relaxed);
        if self
            .samples
            .back()
            .is_none_or(|&(t, _)| now - t >= PROGRESS_REFRESH)
        {
            self.samples.push_back((now, done));
        }
        while self.samples.len() > 2 && now - self.samples[0].0 > SPEED_WINDOW {
            self.samples.pop_front();
        }
    }

    /// Bytes per second over the recent window; `None` until there is a second of data.
    fn speed(&self) -> Option<f64> {
        let (&(t0, b0), &(t1, b1)) = (self.samples.front()?, self.samples.back()?);
        let secs = (t1 - t0).as_secs_f64();
        (secs >= 1.0).then(|| b1.saturating_sub(b0) as f64 / secs)
    }

    /// Fraction done (`None` while the total is still being counted) and the bar text.
    fn progress_view(&self) -> (Option<f32>, String) {
        let p = &self.progress;
        let scanned = p.scanned.load(Ordering::Acquire);
        let done = p.done_bytes.load(Ordering::Relaxed);
        let total = p.total_bytes.load(Ordering::Relaxed);
        let done_files = p.done_files.load(Ordering::Relaxed);
        let total_files = p.total_files.load(Ordering::Relaxed);

        let mut parts = Vec::with_capacity(4);
        let fraction = if scanned {
            let fraction = if total > 0 {
                done as f64 / total as f64
            } else if total_files > 0 {
                done_files as f64 / total_files as f64
            } else {
                1.0
            };
            let fraction = fraction.clamp(0.0, 1.0) as f32;
            parts.push(format!(
                "{:.0}% · {} of {}",
                fraction * 100.0,
                human_bytes(done),
                human_bytes(total)
            ));
            parts.push(format!("{done_files} of {total_files} files"));
            Some(fraction)
        } else {
            parts.push(format!(
                "{} of {}+ (counting…)",
                human_bytes(done),
                human_bytes(total)
            ));
            parts.push(format!("{done_files} files"));
            None
        };
        if let Some(speed) = self.speed() {
            parts.push(format!("{}/s", human_bytes(speed as u64)));
            if scanned && speed >= 1.0 {
                let left = total.saturating_sub(done) as f64 / speed;
                parts.push(format!("{} left", human_duration(left)));
            }
        }
        (fraction, parts.join(" · "))
    }
}

enum LogKind {
    Info,
    Skip,
    Error,
}

/// What a source is, looked up once when it is added: checking on every frame
/// would freeze the window on a slow or disconnected network share.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    File,
    Folder,
    /// Dropped paths, until a worker thread has looked them up.
    Checking,
    Missing,
}

struct FileHop {
    sources: Vec<(PathBuf, SourceKind)>,
    /// Kinds of dropped sources, looked up on worker threads.
    kinds_tx: Sender<(PathBuf, SourceKind)>,
    kinds_rx: Receiver<(PathBuf, SourceKind)>,
    dest: String,
    recursive: bool,
    overwrite: Overwrite,
    dry_run: bool,
    /// Windows: files of `copy::UNBUFFERED_MIN` or more skip the OS file cache.
    bypass_cache: bool,
    /// Files copied at once; 0 = automatic.
    threads: usize,
    job: Option<Job>,
    log: VecDeque<(LogKind, String)>,
    status: String,
    /// The window was asked to close during a copy; waiting for an answer.
    confirm_close: bool,
    /// Close once the cancelled copy has stopped.
    close_when_stopped: bool,
}

impl Default for FileHop {
    fn default() -> Self {
        let (kinds_tx, kinds_rx) = mpsc::channel();
        Self {
            sources: Vec::new(),
            kinds_tx,
            kinds_rx,
            dest: String::new(),
            recursive: true,
            overwrite: Overwrite::Skip,
            dry_run: false,
            bypass_cache: true,
            threads: 0,
            job: None,
            log: VecDeque::new(),
            status: "Add sources and pick a destination.".into(),
            confirm_close: false,
            close_when_stopped: false,
        }
    }
}

impl FileHop {
    /// `kind` is known for dialog picks; `Checking` looks it up off the UI thread.
    fn add_sources(
        &mut self,
        ctx: &egui::Context,
        paths: impl IntoIterator<Item = PathBuf>,
        kind: SourceKind,
    ) {
        for path in paths {
            if self.sources.iter().any(|(p, _)| *p == path) {
                continue;
            }
            if kind == SourceKind::Checking {
                let (tx, ctx, path) = (self.kinds_tx.clone(), ctx.clone(), path.clone());
                thread::spawn(move || {
                    let kind = match std::fs::metadata(&path) {
                        Ok(m) if m.is_dir() => SourceKind::Folder,
                        Ok(_) => SourceKind::File,
                        Err(_) => SourceKind::Missing,
                    };
                    let _ = tx.send((path, kind));
                    ctx.request_repaint();
                });
            }
            self.sources.push((path, kind));
        }
    }

    fn poll_kinds(&mut self) {
        while let Ok((path, kind)) = self.kinds_rx.try_recv() {
            // The source may have been removed meanwhile.
            if let Some(entry) = self.sources.iter_mut().find(|(p, _)| *p == path) {
                entry.1 = kind;
            }
        }
    }

    fn push_log(&mut self, kind: LogKind, line: String) {
        if self.log.len() == MAX_LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back((kind, line));
    }

    fn start(&mut self, ctx: &egui::Context) {
        let opts = Options {
            recursive: self.recursive,
            force: self.overwrite == Overwrite::Always,
            update: self.overwrite == Overwrite::IfNewer,
            changed: self.overwrite == Overwrite::IfChanged,
            dry_run: self.dry_run,
            cache_large_files: !self.bypass_cache,
            threads: self.threads,
            sources: self.sources.iter().map(|(p, _)| p.clone()).collect(),
            dest: PathBuf::from(self.dest.trim()),
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let progress = Arc::new(Progress::default());
        let worker_progress = Arc::clone(&progress);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = copy::run(&opts, &worker_cancel, &worker_progress, &mut |stats, event| {
                let _ = tx.send(Msg::Event(stats.clone(), event));
                ctx.request_repaint();
            });
            let _ = tx.send(Msg::Done(result));
            ctx.request_repaint();
        });

        self.log.clear();
        if self.dry_run {
            self.push_log(LogKind::Info, "Dry run: nothing will be written.".into());
        }
        self.status = "Copying…".into();
        let started = Instant::now();
        self.job = Some(Job {
            rx,
            cancel,
            progress,
            started,
            stats: Stats::default(),
            samples: VecDeque::from([(started, 0)]),
        });
    }

    /// Drains worker messages; clears `job` once the worker reports completion.
    fn poll_job(&mut self) {
        let Some(job) = &mut self.job else { return };
        let mut lines = Vec::new();
        let mut done = None;
        while let Ok(msg) = job.rx.try_recv() {
            match msg {
                Msg::Event(stats, event) => {
                    job.stats = stats;
                    lines.push(describe(event));
                }
                Msg::Done(result) => done = Some(result),
            }
        }
        job.sample(Instant::now());
        let elapsed = job.started.elapsed();
        let cancelled = job.cancel.load(Ordering::Relaxed);
        let live = summary(&job.stats, elapsed);
        for (kind, line) in lines {
            self.push_log(kind, line);
        }

        match done {
            None => self.status = format!("Copying… {live}"),
            Some(Ok(stats)) => {
                let prefix = match (cancelled, self.dry_run) {
                    (true, _) => "Cancelled",
                    (false, true) => "Dry run finished",
                    (false, false) => "Finished",
                };
                self.status = format!("{prefix}: {}", summary(&stats, elapsed));
                self.job = None;
            }
            Some(Err(msg)) => {
                self.push_log(LogKind::Error, msg.clone());
                self.status = format!("Not started: {msg}");
                self.job = None;
            }
        }
    }
}

fn describe(event: Event) -> (LogKind, String) {
    let kind = match event {
        Event::Skipped { .. } => LogKind::Skip,
        Event::Error { .. } => LogKind::Error,
        _ => LogKind::Info,
    };
    (kind, event_text(&event))
}

impl eframe::App for FileHop {
    /// Runs before every `ui` call and also while the window is minimized, so a
    /// close request during a copy is always intercepted.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_job();
        self.poll_kinds();
        if self.close_when_stopped && self.job.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.job.is_some() {
            // Closing would kill the copy mid-file and leave a partial file behind.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.close_when_stopped {
                // The prompt is drawn by `ui`, which does not run while minimized.
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                self.confirm_close = true;
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let busy = self.job.is_some();
        if !busy {
            self.confirm_close = false;
        }
        if self.confirm_close {
            self.confirm_close_ui(ui.ctx());
        }
        if busy {
            // Large files send no events for a long time; keep the speed and ETA live.
            ui.ctx().request_repaint_after(PROGRESS_REFRESH);
        }

        if !busy {
            let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect()
            });
            let ctx = ui.ctx().clone();
            self.add_sources(&ctx, dropped, SourceKind::Checking);
        }

        egui::Panel::top("controls").show(ui, |ui| {
            ui.add_space(6.0);
            ui.add_enabled_ui(!busy, |ui| self.controls_ui(ui));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let can_start = !busy && !self.sources.is_empty() && !self.dest.trim().is_empty();
                let label = if self.dry_run { "Preview" } else { "Copy" };
                if ui
                    .add_enabled(can_start, egui::Button::new(RichText::new(label).strong()))
                    .clicked()
                {
                    self.start(ui.ctx());
                }
                if let Some(job) = &self.job {
                    if ui.button("Cancel").clicked() {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                    ui.spinner();
                }
                ui.label(&self.status);
            });
            if let Some(job) = &self.job {
                ui.add_space(4.0);
                let (fraction, text) = job.progress_view();
                ui.add(
                    egui::ProgressBar::new(fraction.unwrap_or(0.0))
                        .text(text)
                        .animate(fraction.is_none()),
                );
            }
            ui.add_space(6.0);
        });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Log");
                if ui.add_enabled(!self.log.is_empty(), egui::Button::new("Clear")).clicked() {
                    self.log.clear();
                }
            });
            egui::ScrollArea::vertical()
                .auto_shrink([false; 2])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for (kind, line) in &self.log {
                        let text = RichText::new(line).monospace();
                        ui.label(match kind {
                            LogKind::Info => text,
                            LogKind::Skip => text.color(Color32::from_rgb(200, 160, 40)),
                            LogKind::Error => text.color(Color32::from_rgb(220, 70, 70)),
                        });
                    }
                });
        });
    }
}

impl FileHop {
    fn confirm_close_ui(&mut self, ctx: &egui::Context) {
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("confirm_close")).show(ctx, |ui| {
            ui.set_max_width(380.0);
            ui.heading("A copy is still running");
            ui.label(if cfg!(windows) {
                "Closing cancels it. Files already copied stay; files being \
                 copied right now are removed."
            } else {
                "Closing cancels it. Files already copied stay; files being \
                 copied right now are finished first."
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel copy and close").clicked() {
                    answer = Some(true);
                }
                if ui.button("Keep copying").clicked() {
                    answer = Some(false);
                }
            });
        });
        if let Some(close) = answer {
            self.confirm_close = false;
            if close && let Some(job) = &self.job {
                job.cancel.store(true, Ordering::Relaxed);
                self.close_when_stopped = true;
            }
        }
    }

    fn controls_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Sources");
            if ui.button("Add files…").clicked()
                && let Some(files) = rfd::FileDialog::new().pick_files()
            {
                self.add_sources(ui.ctx(), files, SourceKind::File);
            }
            if ui.button("Add folder…").clicked()
                && let Some(folders) = rfd::FileDialog::new().pick_folders()
            {
                self.add_sources(ui.ctx(), folders, SourceKind::Folder);
            }
            if ui
                .add_enabled(!self.sources.is_empty(), egui::Button::new("Clear"))
                .clicked()
            {
                self.sources.clear();
            }
        });

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if self.sources.is_empty() {
                ui.weak("Drop files or folders here, or use the buttons above.");
                return;
            }
            egui::ScrollArea::vertical()
                .id_salt("sources")
                .max_height(140.0)
                .show(ui, |ui| {
                    let mut remove = None;
                    for (i, (path, kind)) in self.sources.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.small_button("✖").on_hover_text("Remove").clicked() {
                                remove = Some(i);
                            }
                            let icon = match kind {
                                SourceKind::File => "📄",
                                SourceKind::Folder => "📁",
                                SourceKind::Checking => "⏳",
                                SourceKind::Missing => "⚠",
                            };
                            let label = ui.label(format!("{icon} {}", path.display()));
                            if *kind == SourceKind::Missing {
                                label.on_hover_text("Not found or not reachable right now");
                            }
                        });
                    }
                    if let Some(i) = remove {
                        self.sources.remove(i);
                    }
                });
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.strong("Destination");
            let browse = ui.button("Browse…");
            ui.add(
                egui::TextEdit::singleline(&mut self.dest)
                    .hint_text("Folder or file path")
                    .desired_width(f32::INFINITY),
            );
            if browse.clicked()
                && let Some(dir) = rfd::FileDialog::new().pick_folder()
            {
                self.dest = dir.display().to_string();
            }
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.recursive, "Include folder contents");
            ui.checkbox(&mut self.dry_run, "Dry run");
        });
        ui.horizontal(|ui| {
            ui.label("Existing files:");
            ui.radio_value(&mut self.overwrite, Overwrite::Skip, "Skip");
            ui.radio_value(&mut self.overwrite, Overwrite::Always, "Overwrite");
            ui.radio_value(&mut self.overwrite, Overwrite::IfNewer, "Overwrite if newer");
            ui.radio_value(&mut self.overwrite, Overwrite::IfChanged, "Overwrite if changed")
                .on_hover_text(
                    "Copy when size or modification time differ; skip identical files. \
                     Times within 2 seconds count as equal.",
                );
        });
        ui.horizontal(|ui| {
            ui.label("Parallel copies:");
            let label = |n: usize| match n {
                0 => "Auto".to_string(),
                1 => "1 (sequential)".to_string(),
                n => n.to_string(),
            };
            egui::ComboBox::from_id_salt("threads")
                .selected_text(label(self.threads))
                .show_ui(ui, |ui| {
                    for n in [0, 1, 4, 8, 16, 32] {
                        ui.selectable_value(&mut self.threads, n, label(n));
                    }
                })
                .response
                .on_hover_text(format!(
                    "Auto copies {} files at once on SSDs and network shares, \
                     and one at a time when a spinning hard disk is involved.",
                    copy::AUTO_THREADS
                ));
        });
        if cfg!(windows) {
            ui.checkbox(
                &mut self.bypass_cache,
                format!(
                    "Bypass the file cache for files of {} or more (local disks)",
                    human_bytes(copy::UNBUFFERED_MIN)
                ),
            )
            .on_hover_text(
                "Keeps one huge copy from pushing everything else out of memory, \
                 at some cost in speed. Copies to or from network shares always \
                 use the cache: there, bypassing it made copies several times slower.",
            );
        }
    }
}

