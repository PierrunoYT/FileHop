#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod copy;
mod disk;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};

use copy::{Event, Options, Stats};

/// Oldest log lines are dropped past this count.
const MAX_LOG_LINES: usize = 5000;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FileHop")
            .with_inner_size([760.0, 600.0])
            .with_min_inner_size([520.0, 400.0])
            .with_drag_and_drop(true),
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
}

enum Msg {
    Event(Stats, Event),
    Done(Result<Stats, String>),
}

struct Job {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    stats: Stats,
}

enum LogKind {
    Info,
    Skip,
    Error,
}

struct FileHop {
    sources: Vec<PathBuf>,
    dest: String,
    recursive: bool,
    overwrite: Overwrite,
    dry_run: bool,
    /// Files copied at once; 0 = automatic.
    threads: usize,
    job: Option<Job>,
    log: VecDeque<(LogKind, String)>,
    status: String,
}

impl Default for FileHop {
    fn default() -> Self {
        Self {
            sources: Vec::new(),
            dest: String::new(),
            recursive: true,
            overwrite: Overwrite::Skip,
            dry_run: false,
            threads: 0,
            job: None,
            log: VecDeque::new(),
            status: "Add sources and pick a destination.".into(),
        }
    }
}

impl FileHop {
    fn add_sources(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            if !self.sources.contains(&path) {
                self.sources.push(path);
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
            dry_run: self.dry_run,
            threads: self.threads,
            sources: self.sources.clone(),
            dest: PathBuf::from(self.dest.trim()),
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = copy::run(&opts, &worker_cancel, &mut |stats, event| {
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
        self.job = Some(Job {
            rx,
            cancel,
            started: Instant::now(),
            stats: Stats::default(),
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
    match event {
        Event::Threads { count: 1, reason } => {
            (LogKind::Info, format!("Copying one file at a time ({reason})."))
        }
        Event::Threads { count, reason } => (
            LogKind::Info,
            format!("Copying {count} files at a time ({reason})."),
        ),
        Event::Copied { src, dst } => (
            LogKind::Info,
            format!("{} → {}", src.display(), dst.display()),
        ),
        Event::CreatedDir(dir) => (LogKind::Info, format!("Created {}", dir.display())),
        Event::Skipped { path, reason } => {
            (LogKind::Skip, format!("Skipped {}: {reason}", path.display()))
        }
        Event::Error { path, message } => {
            (LogKind::Error, format!("{}: {message}", path.display()))
        }
    }
}

fn summary(stats: &Stats, elapsed: Duration) -> String {
    format!(
        "{} files ({}), {} folders, {} symlinks, {} skipped, {} errors in {:.1}s",
        stats.files,
        human_bytes(stats.bytes),
        stats.dirs,
        stats.symlinks,
        stats.skipped,
        stats.errors,
        elapsed.as_secs_f32(),
    )
}

impl eframe::App for FileHop {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_job();
        let busy = self.job.is_some();

        if !busy {
            let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect()
            });
            self.add_sources(dropped);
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
    fn controls_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Sources");
            if ui.button("Add files…").clicked()
                && let Some(files) = rfd::FileDialog::new().pick_files()
            {
                self.add_sources(files);
            }
            if ui.button("Add folder…").clicked()
                && let Some(folders) = rfd::FileDialog::new().pick_folders()
            {
                self.add_sources(folders);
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
                    for (i, path) in self.sources.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.small_button("✖").on_hover_text("Remove").clicked() {
                                remove = Some(i);
                            }
                            let icon = if path.is_dir() { "📁" } else { "📄" };
                            ui.label(format!("{icon} {}", path.display()));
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
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}
