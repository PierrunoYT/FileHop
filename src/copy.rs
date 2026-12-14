use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Display;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::disk;

/// Files copied at once when no spinning disk is involved. Small files are
/// bound by per-file open/close/metadata/antivirus latency, not bandwidth.
pub const AUTO_THREADS: usize = 16;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Options {
    /// Copy directories recursively (symlinks inside are preserved).
    pub recursive: bool,
    /// Overwrite existing files.
    pub force: bool,
    /// Overwrite only when the source is newer than the existing file.
    pub update: bool,
    /// Overwrite only when size or modification time differ (robocopy's
    /// default), times within `MTIME_TOLERANCE` counting as equal.
    pub changed: bool,
    /// Report what would happen without writing anything.
    pub dry_run: bool,
    /// Copy files of `UNBUFFERED_MIN` or more through the OS file cache too
    /// (Windows). Off: on local disks they bypass it, so one huge copy doesn't
    /// evict everything else cached, at some cost in speed. Copies involving a
    /// network share always use the cache: unbuffered, they ran 3–5× slower.
    pub cache_large_files: bool,
    /// Files copied at once. 0 picks automatically: 1 when a source or the
    /// destination is on a spinning disk (parallel copies thrash its head),
    /// `AUTO_THREADS` otherwise.
    pub threads: usize,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
}

/// Progress notification; delivered with the running totals.
#[derive(Debug, Clone)]
pub enum Event {
    /// Sent first: how many files are copied at once, and why.
    Threads { count: usize, reason: &'static str },
    Copied { src: PathBuf, dst: PathBuf },
    CreatedDir(PathBuf),
    Skipped { path: PathBuf, reason: &'static str },
    Error { path: PathBuf, message: String },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub skipped: u64,
    pub errors: u64,
    pub bytes: u64,
}

/// Live totals for progress display, updated from every copy thread while
/// `run` works; read them at any time.
#[derive(Debug, Default)]
pub struct Progress {
    /// Size and count of the regular files the copy covers, counted by the
    /// listing that runs ahead of the copy. Final once `scanned` is set.
    pub total_bytes: AtomicU64,
    pub total_files: AtomicU64,
    pub scanned: AtomicBool,
    /// Bytes and files processed so far (copied, skipped or failed). Bytes
    /// include those already written of files still being copied (Windows).
    pub done_bytes: AtomicU64,
    pub done_files: AtomicU64,
}

/// What every file copy needs; shared by the walker and the workers.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    opts: &'a Options,
    cancel: &'a AtomicBool,
    progress: &'a Progress,
    /// Files of `UNBUFFERED_MIN` or more skip the OS file cache.
    bypass_cache: bool,
}

/// Copies every source to the destination. Per-path failures are reported as
/// `Event::Error` and counted in `Stats::errors`; only invalid requests return
/// `Err`. Setting `cancel` stops the copy between entries and, on Windows,
/// aborts files being copied (their partial copies are removed).
pub fn run(
    opts: &Options,
    cancel: &AtomicBool,
    progress: &Progress,
    on_event: &mut dyn FnMut(&Stats, Event),
) -> Result<Stats, String> {
    if opts.sources.is_empty() {
        return Err("no sources selected".into());
    }
    if opts.dest.as_os_str().is_empty() {
        return Err("no destination selected".into());
    }
    let dest_is_dir = fs::metadata(&opts.dest).is_ok_and(|m| m.is_dir());
    if opts.sources.len() > 1 && !dest_is_dir {
        return Err(format!(
            "target '{}' is not a directory",
            opts.dest.display()
        ));
    }

    let (threads, reason) = match opts.threads {
        0 => auto_threads(opts),
        n => (n, "set manually"),
    };
    let ctx = Ctx {
        opts,
        cancel,
        progress,
        bypass_cache: !opts.cache_large_files
            && !opts.sources.iter().chain([&opts.dest]).any(|p| disk::is_network(p)),
    };
    let mut copier = Copier {
        ctx,
        stats: Stats::default(),
        on_event,
        pool: None,
        in_flight: 0,
        top_dsts: HashSet::new(),
        dirs: Vec::new(),
        dirs_to_finish: Vec::new(),
    };
    copier.emit(Event::Threads {
        count: threads,
        reason,
    });

    // One thread lists the sources (each folder read once) and counts the
    // totals as it goes; this thread follows the listing, creating folders and
    // symlinks so parents exist before their files; workers only copy files.
    let queued = AtomicUsize::new(0);
    let (list_tx, list_rx) = mpsc::channel();
    let listing = Listing {
        rx: list_rx,
        queued: &queued,
    };
    let (jobs, job_rx) = mpsc::sync_channel::<FileJob>(threads * 2);
    let job_rx = Mutex::new(job_rx);
    let (report_tx, reports) = mpsc::channel();
    thread::scope(|scope| {
        let lister = Lister {
            opts,
            cancel,
            progress,
            tx: list_tx,
            queued: &queued,
        };
        scope.spawn(move || lister.run());
        if threads == 1 {
            copier.copy_listing(listing, dest_is_dir);
        } else {
            for _ in 0..threads {
                let job_rx = &job_rx;
                let report_tx = report_tx.clone();
                scope.spawn(move || {
                    loop {
                        // Separate statement: the lock is released before copying.
                        let job = job_rx.lock().unwrap_or_else(PoisonError::into_inner).recv();
                        let Ok(job) = job else { break };
                        if !cancel.load(Ordering::Relaxed) {
                            copy_file(ctx, &job.src, &job.dst, &job.meta, &mut |r| {
                                let _ = report_tx.send(r);
                            });
                        }
                        let _ = report_tx.send(Report::JobDone);
                    }
                });
            }
            drop(report_tx);

            copier.pool = Some(Pool { jobs, reports });
            copier.copy_listing(listing, dest_is_dir);
            let Pool { jobs, reports } = copier.pool.take().expect("pool set above");
            drop(jobs);
            // Ends once every worker has finished and dropped its sender.
            for report in reports {
                copier.apply(report);
            }
        }
    });
    copier.finish_dirs();
    Ok(copier.stats)
}

/// How far the listing may run ahead of the copy, in entries (~200 bytes
/// each). Beyond this the totals stay incomplete until the copy catches up,
/// but memory stays bounded for trees of any size.
const LIST_AHEAD: usize = 1 << 17;

/// One step of the depth-first walk over the sources, in copy order.
enum Listed {
    /// A selected source (symlinks followed). If it is a folder and the copy
    /// is recursive, its contents and a `DirEnd` follow.
    Top { src: PathBuf, meta: io::Result<Metadata> },
    /// A subfolder; its contents and a `DirEnd` follow.
    Dir { name: OsString, meta: Metadata },
    File { name: OsString, meta: Metadata },
    Symlink { name: OsString },
    DirEnd,
    /// Reading a folder, or one of its entries, failed.
    Error { path: PathBuf, err: io::Error },
}

/// Walks the sources once, counting totals into `progress` as it goes, and
/// sends every entry to the copier.
struct Lister<'a> {
    opts: &'a Options,
    cancel: &'a AtomicBool,
    progress: &'a Progress,
    tx: Sender<Listed>,
    /// Entries sent but not yet taken by the copier.
    queued: &'a AtomicUsize,
}

impl Lister<'_> {
    fn run(self) {
        self.list_sources();
        self.progress.scanned.store(true, Ordering::Release);
    }

    fn list_sources(&self) -> Option<()> {
        for src in &self.opts.sources {
            let meta = fs::metadata(src);
            let walk = self.opts.recursive && meta.as_ref().is_ok_and(|m| m.is_dir());
            if let Ok(m) = &meta
                && !m.is_dir()
            {
                self.count(m);
            }
            self.send(Listed::Top {
                src: src.clone(),
                meta,
            })?;
            if walk {
                self.list_dir(src)?;
                self.send(Listed::DirEnd)?;
            }
        }
        Some(())
    }

    /// `None`: stop (cancelled, or the copier is gone).
    fn list_dir(&self, dir: &Path) -> Option<()> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => {
                return self.send(Listed::Error {
                    path: dir.to_path_buf(),
                    err,
                });
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    self.send(Listed::Error {
                        path: dir.to_path_buf(),
                        err,
                    })?;
                    continue;
                }
            };
            // DirEntry::metadata does not follow symlinks and is cached on Windows.
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(err) => {
                    self.send(Listed::Error {
                        path: entry.path(),
                        err,
                    })?;
                    continue;
                }
            };
            let name = entry.file_name();
            let ft = meta.file_type();
            if ft.is_symlink() {
                self.send(Listed::Symlink { name })?;
            } else if ft.is_dir() {
                self.send(Listed::Dir { name, meta })?;
                self.list_dir(&entry.path())?;
                self.send(Listed::DirEnd)?;
            } else {
                self.count(&meta);
                self.send(Listed::File { name, meta })?;
            }
        }
        Some(())
    }

    fn count(&self, meta: &Metadata) {
        self.progress.total_bytes.fetch_add(meta.len(), Ordering::Relaxed);
        self.progress.total_files.fetch_add(1, Ordering::Relaxed);
    }

    fn send(&self, item: Listed) -> Option<()> {
        // Only reached when a huge tree is listed far faster than it is copied.
        while self.queued.load(Ordering::Relaxed) >= LIST_AHEAD {
            if self.cancel.load(Ordering::Relaxed) {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        self.queued.fetch_add(1, Ordering::Relaxed);
        self.tx.send(item).ok()
    }
}

/// The copier's end of the listing.
struct Listing<'a> {
    rx: Receiver<Listed>,
    queued: &'a AtomicUsize,
}

impl Iterator for Listing<'_> {
    type Item = Listed;

    fn next(&mut self) -> Option<Listed> {
        let item = self.rx.recv().ok()?;
        self.queued.fetch_sub(1, Ordering::Relaxed);
        Some(item)
    }
}

fn auto_threads(opts: &Options) -> (usize, &'static str) {
    let spinning = opts
        .sources
        .iter()
        .chain([&opts.dest])
        .any(|p| disk::is_rotational(p) == Some(true));
    if spinning {
        (1, "spinning disk detected")
    } else {
        (AUTO_THREADS, "no spinning disk detected")
    }
}

struct FileJob {
    src: PathBuf,
    dst: PathBuf,
    meta: Metadata,
}

/// Result of one file copy, produced on any thread and applied by the walker.
enum Report {
    Copied { src: PathBuf, dst: PathBuf, bytes: u64 },
    Skipped { path: PathBuf, reason: &'static str },
    Failed { path: PathBuf, message: String },
    /// A worker finished a job (after its other reports).
    JobDone,
}

impl Report {
    fn failed(path: &Path, err: impl Display) -> Self {
        Report::Failed {
            path: path.to_path_buf(),
            message: err.to_string(),
        }
    }
}

struct Pool {
    jobs: SyncSender<FileJob>,
    reports: Receiver<Report>,
}

struct Copier<'a> {
    ctx: Ctx<'a>,
    stats: Stats,
    on_event: &'a mut dyn FnMut(&Stats, Event),
    /// Present while copying in parallel; files go to its workers.
    pool: Option<Pool>,
    /// Jobs sent to the pool that haven't reported `JobDone`.
    in_flight: usize,
    /// Top-level destinations so far, compared as the file system would.
    top_dsts: HashSet<PathBuf>,
    /// Folders the listing is inside of, innermost last; `None` for one that
    /// is not copied (refused or not creatable), so its contents are skipped.
    dirs: Vec<Option<OpenDir>>,
    /// Copied directories whose time (and permissions, when created) are set
    /// once all files are in.
    dirs_to_finish: Vec<DirFinish>,
}

struct OpenDir {
    src: PathBuf,
    dst: PathBuf,
    /// `None` in a dry run.
    finish: Option<DirFinish>,
}

struct DirFinish {
    path: PathBuf,
    mtime: Option<SystemTime>,
    /// Only for directories this copy created; existing ones keep theirs.
    perms: Option<fs::Permissions>,
}

impl Copier<'_> {
    fn cancelled(&self) -> bool {
        self.ctx.cancel.load(Ordering::Relaxed)
    }

    /// Follows the listing to its end, or until cancelled (dropping it then
    /// stops the lister).
    fn copy_listing(&mut self, listing: Listing, dest_is_dir: bool) {
        for item in listing {
            if self.cancelled() {
                break;
            }
            match item {
                Listed::Top { src, meta } => {
                    let walks =
                        self.ctx.opts.recursive && meta.as_ref().is_ok_and(|m| m.is_dir());
                    let dir = self.copy_top(src, meta, dest_is_dir);
                    if walks {
                        self.dirs.push(dir);
                    }
                }
                Listed::Dir { name, meta } => {
                    let dir = match self.child(&name) {
                        Some((src, dst)) => self.open_dir(src, dst, &meta),
                        None => None,
                    };
                    self.dirs.push(dir);
                }
                Listed::File { name, meta } => match self.child(&name) {
                    Some((src, dst)) => self.file(src, dst, meta),
                    None => {
                        // Not copied, but part of the totals.
                        let progress = self.ctx.progress;
                        progress.done_bytes.fetch_add(meta.len(), Ordering::Relaxed);
                        progress.done_files.fetch_add(1, Ordering::Relaxed);
                    }
                },
                Listed::Symlink { name } => {
                    if let Some((src, dst)) = self.child(&name) {
                        self.copy_symlink(&src, &dst);
                    }
                }
                Listed::DirEnd => {
                    if let Some(Some(OpenDir {
                        finish: Some(finish),
                        ..
                    })) = self.dirs.pop()
                    {
                        self.dirs_to_finish.push(finish);
                    }
                }
                Listed::Error { path, err } => {
                    // Inside a folder that isn't copied, its errors are noise.
                    if matches!(self.dirs.last(), Some(Some(_))) {
                        self.fail(&path, err);
                    }
                }
            }
        }
    }

    /// Source and destination of an entry of the current folder, or `None`
    /// when that folder isn't copied.
    fn child(&self, name: &OsString) -> Option<(PathBuf, PathBuf)> {
        let dir = self.dirs.last()?.as_ref()?;
        Some((dir.src.join(name), dir.dst.join(name)))
    }

    fn wait_idle(&mut self) {
        while self.in_flight > 0 {
            match self.pool.as_ref().map(|p| p.reports.recv()) {
                Some(Ok(report)) => self.apply(report),
                _ => break,
            }
        }
    }

    /// Copies one file here, or hands it to a worker when copying in parallel.
    fn file(&mut self, src: PathBuf, dst: PathBuf, meta: Metadata) {
        let Some(pool) = &self.pool else {
            let ctx = self.ctx;
            return copy_file(ctx, &src, &dst, &meta, &mut |r| self.apply(r));
        };
        // Cannot fail: workers keep receiving until `jobs` is dropped.
        let _ = pool.jobs.send(FileJob { src, dst, meta });
        self.in_flight += 1;
        while let Some(Ok(report)) = self.pool.as_ref().map(|p| p.reports.try_recv()) {
            self.apply(report);
        }
    }

    fn apply(&mut self, report: Report) {
        let event = match report {
            Report::Copied { src, dst, bytes } => {
                self.stats.files += 1;
                self.stats.bytes += bytes;
                Event::Copied { src, dst }
            }
            Report::Skipped { path, reason } => {
                self.stats.skipped += 1;
                Event::Skipped { path, reason }
            }
            Report::Failed { path, message } => {
                self.stats.errors += 1;
                Event::Error { path, message }
            }
            Report::JobDone => {
                self.in_flight -= 1;
                return;
            }
        };
        self.emit(event);
    }

    /// Deepest first (they were recorded after their children), and only after
    /// every file is written: writing into a folder changes its time, and a
    /// read-only folder would block its contents.
    fn finish_dirs(&mut self) {
        for dir in std::mem::take(&mut self.dirs_to_finish) {
            if let Some(mtime) = dir.mtime
                && let Err(e) = set_dir_mtime(&dir.path, mtime)
            {
                self.fail(&dir.path, format!("cannot preserve folder time: {e}"));
            }
            if let Some(perms) = dir.perms
                && let Err(e) = fs::set_permissions(&dir.path, perms)
            {
                self.fail(&dir.path, format!("cannot preserve permissions: {e}"));
            }
        }
    }

    /// A selected source (symlinks followed). Returns the open folder when it
    /// is a folder being copied.
    fn copy_top(
        &mut self,
        src: PathBuf,
        meta: io::Result<Metadata>,
        dest_is_dir: bool,
    ) -> Option<OpenDir> {
        let opts = self.ctx.opts;
        let dst = if dest_is_dir {
            match entry_name(&src) {
                Some(name) => opts.dest.join(name),
                None => {
                    self.fail(&src, "cannot determine file name");
                    return None;
                }
            }
        } else {
            opts.dest.clone()
        };
        // Two sources with the same name land on the same files. Let the
        // earlier one finish first so the later one sees its files as
        // existing, exactly as a sequential copy would, instead of racing it.
        if !self.top_dsts.insert(dest_key(&dst)) {
            self.wait_idle();
        }
        let meta = match meta {
            Ok(m) => m,
            Err(e) => {
                self.fail(&src, e);
                return None;
            }
        };
        if !meta.is_dir() {
            self.file(src, dst, meta);
            return None;
        }
        if !opts.recursive {
            self.fail(&src, "is a folder (enable \"Include folder contents\")");
            return None;
        }
        match is_within(&src, &dst) {
            Ok(false) => self.open_dir(src, dst, &meta),
            Ok(true) => {
                let msg = format!("cannot copy a directory into itself ('{}')", dst.display());
                self.fail(&src, msg);
                None
            }
            Err(e) => {
                self.fail(&src, e);
                None
            }
        }
    }

    /// Creates the destination folder if needed; `None` when it can't be used.
    fn open_dir(&mut self, src: PathBuf, dst: PathBuf, meta: &Metadata) -> Option<OpenDir> {
        let created = match fs::symlink_metadata(&dst) {
            Ok(m) if m.is_dir() => false,
            Ok(_) => {
                self.fail(&dst, "cannot overwrite non-directory with directory");
                return None;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !self.ctx.opts.dry_run
                    && let Err(e) = fs::create_dir(&dst)
                {
                    self.fail(&dst, e);
                    return None;
                }
                self.stats.dirs += 1;
                self.emit(Event::CreatedDir(dst.clone()));
                true
            }
            Err(e) => {
                self.fail(&dst, e);
                return None;
            }
        };
        let finish = (!self.ctx.opts.dry_run).then(|| DirFinish {
            path: dst.clone(),
            mtime: meta.modified().ok(),
            perms: created.then(|| meta.permissions()),
        });
        Some(OpenDir { src, dst, finish })
    }

    fn copy_symlink(&mut self, src: &Path, dst: &Path) {
        let target = match fs::read_link(src) {
            Ok(t) => t,
            Err(e) => return self.fail(src, e),
        };
        match fs::symlink_metadata(dst) {
            Ok(dst_meta) => {
                if dst_meta.is_dir() {
                    return self.fail(dst, "cannot overwrite directory with symlink");
                }
                if !self.ctx.opts.force {
                    return self.skip(dst, "already exists");
                }
                if !self.ctx.opts.dry_run
                    && let Err(e) = remove_link(dst)
                {
                    return self.fail(dst, e);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return self.fail(dst, e),
        }

        if !self.ctx.opts.dry_run
            && let Err(e) = make_symlink(&target, src, dst)
        {
            return self.fail(dst, e);
        }
        self.stats.symlinks += 1;
        self.emit_copied(src, dst);
    }

    fn emit(&mut self, event: Event) {
        (self.on_event)(&self.stats, event);
    }

    fn emit_copied(&mut self, src: &Path, dst: &Path) {
        self.emit(Event::Copied {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
        });
    }

    fn skip(&mut self, path: &Path, reason: &'static str) {
        self.apply(Report::Skipped {
            path: path.to_path_buf(),
            reason,
        });
    }

    fn fail(&mut self, path: &Path, err: impl Display) {
        self.apply(Report::failed(path, err));
    }
}

/// Copies one regular file; safe to run on any thread. Whatever the outcome,
/// the file then counts as processed with its full size in `ctx.progress`.
fn copy_file(
    ctx: Ctx,
    src: &Path,
    dst: &Path,
    meta: &Metadata,
    report: &mut dyn FnMut(Report),
) {
    let mut counted = 0;
    copy_file_counting(ctx, src, dst, meta, &mut counted, report);
    let progress = ctx.progress;
    progress
        .done_bytes
        .fetch_add(meta.len().saturating_sub(counted), Ordering::Relaxed);
    progress.done_files.fetch_add(1, Ordering::Relaxed);
}

/// `counted`: bytes already added to `done_bytes` while copying.
fn copy_file_counting(
    ctx: Ctx,
    src: &Path,
    dst: &Path,
    meta: &Metadata,
    counted: &mut u64,
    report: &mut dyn FnMut(Report),
) {
    let opts = ctx.opts;
    match fs::symlink_metadata(dst) {
        Ok(dst_meta) => {
            if dst_meta.is_dir() {
                return report(Report::failed(
                    dst,
                    "cannot overwrite directory with non-directory",
                ));
            }
            if same_file(src, dst) {
                return report(Report::failed(
                    src,
                    format!("'{}' is the same file", dst.display()),
                ));
            }
            let skip = if opts.changed {
                is_unchanged(meta, &dst_meta).then_some("unchanged (same size and time)")
            } else if opts.update {
                (!is_newer(meta, &dst_meta)).then_some("destination is not older")
            } else {
                (!opts.force).then_some("already exists")
            };
            if let Some(reason) = skip {
                return report(Report::Skipped {
                    path: dst.to_path_buf(),
                    reason,
                });
            }
            if !opts.dry_run
                && let Err(e) = prepare_overwrite(dst, &dst_meta)
            {
                return report(Report::failed(dst, e));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return report(Report::failed(dst, e)),
    }

    let bytes = if opts.dry_run {
        meta.len()
    } else {
        let on_bytes = &mut |n| {
            ctx.progress.done_bytes.fetch_add(n, Ordering::Relaxed);
            *counted += n;
        };
        let unbuffered = ctx.bypass_cache && meta.len() >= UNBUFFERED_MIN;
        match os_copy(src, dst, unbuffered, ctx.cancel, on_bytes) {
            Ok(n) => n,
            Err(_) if ctx.cancel.load(Ordering::Relaxed) => {
                return report(Report::Skipped {
                    path: src.to_path_buf(),
                    reason: "cancelled",
                });
            }
            Err(e) => return report(Report::failed(src, e)),
        }
    };
    report(Report::Copied {
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        bytes,
    });
    // CopyFileExW already preserves the modification time on Windows.
    #[cfg(not(windows))]
    if !opts.dry_run
        && let Ok(mtime) = meta.modified()
        && let Err(e) = set_mtime(dst, mtime)
    {
        report(Report::failed(
            dst,
            format!("cannot preserve modification time: {e}"),
        ));
    }
}

/// Files at least this large are copied without the OS file cache (Windows)
/// when `Ctx::bypass_cache`. Smaller files gain from the cache, so they always
/// use it.
pub const UNBUFFERED_MIN: u64 = 1 << 30;

/// The OS's own file copy, which carries over permissions. Reports copied
/// bytes through `on_bytes` as they are written and returns the total.
///
/// CopyFileExW (kernel-side copy, ODX offload on SMB, keeps timestamps and
/// attributes, sizes the destination up front) with a progress routine, which
/// also lets `cancel` abort a large file midway; CopyFileExW then deletes the
/// partial copy. `unbuffered` adds COPY_FILE_NO_BUFFERING.
#[cfg(windows)]
fn os_copy(
    src: &Path,
    dst: &Path,
    unbuffered: bool,
    cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> io::Result<u64> {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        COPY_FILE_NO_BUFFERING, CopyFileExW, LPPROGRESS_ROUTINE_CALLBACK_REASON,
        PROGRESS_CANCEL, PROGRESS_CONTINUE,
    };

    struct State<'a> {
        transferred: u64,
        cancel: &'a AtomicBool,
        on_bytes: &'a mut dyn FnMut(u64),
    }

    unsafe extern "system" fn routine(
        _total_size: i64,
        transferred: i64,
        _stream_size: i64,
        _stream_transferred: i64,
        _stream: u32,
        _reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
        _src: HANDLE,
        _dst: HANDLE,
        data: *const c_void,
    ) -> u32 {
        // SAFETY: `data` is the `State` that outlives the CopyFileExW call
        // making this callback, on the same thread.
        let state = unsafe { &mut *(data as *mut State) };
        let transferred = transferred as u64;
        if transferred > state.transferred {
            (state.on_bytes)(transferred - state.transferred);
            state.transferred = transferred;
        }
        if state.cancel.load(Ordering::Relaxed) {
            PROGRESS_CANCEL
        } else {
            PROGRESS_CONTINUE
        }
    }

    let (src_w, dst_w) = (wide_path(src)?, wide_path(dst)?);
    let mut state = State {
        transferred: 0,
        cancel,
        on_bytes,
    };
    // SAFETY: both paths are NUL-terminated; `state` lives across the call.
    let ok = unsafe {
        CopyFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            Some(routine),
            (&raw mut state).cast(),
            std::ptr::null_mut(),
            if unbuffered { COPY_FILE_NO_BUFFERING } else { 0 },
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(state.transferred)
}

#[cfg(not(windows))]
fn os_copy(
    src: &Path,
    dst: &Path,
    _unbuffered: bool,
    _cancel: &AtomicBool,
    on_bytes: &mut dyn FnMut(u64),
) -> io::Result<u64> {
    // copy_file_range / clonefile; no progress until the file is done.
    let n = fs::copy(src, dst)?;
    on_bytes(n);
    Ok(n)
}

/// NUL-terminated absolute path, with the `\\?\` prefix past MAX_PATH as std::fs
/// adds it, so long paths keep working.
#[cfg(windows)]
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let abs = std::path::absolute(path)?;
    let raw: Vec<u16> = abs.as_os_str().encode_wide().collect();
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    let mut wide = Vec::with_capacity(raw.len() + 9);
    if raw.len() >= 248 && !raw.starts_with(&verbatim) {
        let unc: Vec<u16> = r"\\".encode_utf16().collect();
        if let Some(rest) = raw.strip_prefix(unc.as_slice()) {
            wide.extend(r"\\?\UNC\".encode_utf16());
            wide.extend_from_slice(rest);
        } else {
            wide.extend_from_slice(&verbatim);
            wide.extend_from_slice(&raw);
        }
    } else {
        wide.extend_from_slice(&raw);
    }
    wide.push(0);
    Ok(wide)
}

/// `path` as the file system compares it: case-insensitively on Windows.
fn dest_key(path: &Path) -> PathBuf {
    if cfg!(windows) {
        path.to_string_lossy().to_lowercase().into()
    } else {
        path.to_path_buf()
    }
}

/// Name used when copying `src` into a directory; resolves `.`/`..` via canonicalization.
fn entry_name(src: &Path) -> Option<OsString> {
    match src.file_name() {
        Some(name) => Some(name.to_os_string()),
        None => fs::canonicalize(src).ok()?.file_name().map(|n| n.to_os_string()),
    }
}

/// Whether `dst` (which may not exist yet) lies inside directory `dir`.
fn is_within(dir: &Path, dst: &Path) -> io::Result<bool> {
    let dir = fs::canonicalize(dir)?;
    let dst = match fs::canonicalize(dst) {
        Ok(p) => p,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let parent = match dst.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            // A missing parent makes the later create_dir fail with a clear error.
            let Ok(parent) = fs::canonicalize(parent) else {
                return Ok(false);
            };
            match dst.file_name() {
                Some(name) => parent.join(name),
                None => parent,
            }
        }
        Err(e) => return Err(e),
    };
    Ok(dst.starts_with(&dir))
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// FAT stores times in 2-second steps and some network shares round them, so
/// closer times count as equal; otherwise every sync to them would recopy.
const MTIME_TOLERANCE: std::time::Duration = std::time::Duration::from_secs(2);

fn is_newer(src: &Metadata, dst: &Metadata) -> bool {
    match (src.modified(), dst.modified()) {
        (Ok(s), Ok(d)) => s.duration_since(d).is_ok_and(|ahead| ahead > MTIME_TOLERANCE),
        _ => true,
    }
}

fn is_unchanged(src: &Metadata, dst: &Metadata) -> bool {
    src.len() == dst.len()
        && match (src.modified(), dst.modified()) {
            (Ok(s), Ok(d)) => {
                let diff = s.duration_since(d).unwrap_or_else(|e| e.duration());
                diff <= MTIME_TOLERANCE
            }
            _ => false,
        }
}

/// Makes an existing destination file writable by `fs::copy`: symlinks are
/// replaced rather than written through, read-only files are unlocked.
fn prepare_overwrite(path: &Path, meta: &Metadata) -> io::Result<()> {
    if meta.file_type().is_symlink() {
        return remove_link(path);
    }
    if !meta.permissions().readonly() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        clear_readonly(path, meta)
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(path)
    }
}

#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path, meta: &Metadata) -> io::Result<()> {
    let mut perms = meta.permissions();
    perms.set_readonly(false);
    fs::set_permissions(path, perms)
}

fn remove_link(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        // Directory symlinks and junctions on Windows need remove_dir.
        Err(e) if cfg!(windows) => fs::remove_dir(path).map_err(|_| e),
        other => other,
    }
}

#[cfg(unix)]
fn make_symlink(target: &Path, _src: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dst)
}

#[cfg(windows)]
fn make_symlink(target: &Path, src: &Path, dst: &Path) -> io::Result<()> {
    if fs::metadata(src).is_ok_and(|m| m.is_dir()) {
        std::os::windows::fs::symlink_dir(target, dst)
    } else {
        std::os::windows::fs::symlink_file(target, dst)
    }
}

#[cfg(not(windows))]
fn set_mtime(path: &Path, mtime: SystemTime) -> io::Result<()> {
    fs::File::open(path)?.set_modified(mtime)
}

#[cfg(not(windows))]
fn set_dir_mtime(path: &Path, mtime: SystemTime) -> io::Result<()> {
    set_mtime(path, mtime)
}

/// Directories open only with backup semantics; writing attributes is all
/// that setting a time needs, so a read-only folder is no obstacle.
#[cfg(windows)]
fn set_dir_mtime(path: &Path, mtime: SystemTime) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
    };

    fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?
        .set_modified(mtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    fn run(opts: &Options) -> Result<Stats, String> {
        super::run(opts, &AtomicBool::new(false), &Progress::default(), &mut |_, _| {})
    }

    #[test]
    fn cancel_stops_before_copying() {
        let t = TempDir::new();
        let src = t.write("a.txt", "a");
        let stats = super::run(
            &opts(&[&src], &t.path("b.txt")),
            &AtomicBool::new(true),
            &Progress::default(),
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(stats.files, 0);
        assert!(!t.path("b.txt").exists());
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "filehop-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        fn write(&self, rel: &str, contents: &str) -> PathBuf {
            let path = self.path(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn opts(sources: &[&Path], dest: &Path) -> Options {
        Options {
            sources: sources.iter().map(|p| p.to_path_buf()).collect(),
            dest: dest.to_path_buf(),
            ..Options::default()
        }
    }

    fn set_mtime_for_test(path: &Path, mtime: SystemTime) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    #[test]
    fn copies_tree_to_new_destination() {
        let t = TempDir::new();
        t.write("src/a.txt", "a");
        t.write("src/sub/b.txt", "bb");
        let dest = t.path("out");

        let mut o = opts(&[&t.path("src")], &dest);
        o.recursive = true;
        let stats = run(&o).unwrap();

        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "a");
        assert_eq!(fs::read_to_string(dest.join("sub/b.txt")).unwrap(), "bb");
        assert_eq!((stats.files, stats.dirs, stats.bytes, stats.errors), (2, 2, 3, 0));
    }

    #[test]
    fn copies_into_existing_directory() {
        let t = TempDir::new();
        let a = t.write("a.txt", "a");
        let b = t.write("b.txt", "b");
        fs::create_dir(t.path("out")).unwrap();

        let stats = run(&opts(&[&a, &b], &t.path("out"))).unwrap();

        assert_eq!(stats.files, 2);
        assert_eq!(fs::read_to_string(t.path("out/a.txt")).unwrap(), "a");
        assert_eq!(fs::read_to_string(t.path("out/b.txt")).unwrap(), "b");
    }

    #[test]
    fn multiple_sources_need_directory_destination() {
        let t = TempDir::new();
        let a = t.write("a.txt", "a");
        let b = t.write("b.txt", "b");
        assert!(run(&opts(&[&a, &b], &t.path("missing"))).is_err());
    }

    #[test]
    fn existing_file_needs_force() {
        let t = TempDir::new();
        let src = t.write("src.txt", "new");
        let dst = t.write("dst.txt", "old");

        let stats = run(&opts(&[&src], &dst)).unwrap();
        assert_eq!((stats.files, stats.skipped), (0, 1));
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");

        let mut o = opts(&[&src], &dst);
        o.force = true;
        let stats = run(&o).unwrap();
        assert_eq!((stats.files, stats.skipped), (1, 0));
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    }

    #[test]
    fn force_overwrites_read_only_file() {
        let t = TempDir::new();
        let src = t.write("src.txt", "new");
        let dst = t.write("dst.txt", "old");
        let mut perms = fs::metadata(&dst).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&dst, perms).unwrap();

        let mut o = opts(&[&src], &dst);
        o.force = true;
        let stats = run(&o).unwrap();

        assert_eq!(stats.errors, 0);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    }

    #[test]
    fn changed_copies_on_size_or_time_difference() {
        let t = TempDir::new();
        let now = SystemTime::now();
        let check = |src_text: &str, src_age: i64, expect_copy: bool| {
            let src = t.write("src.txt", src_text);
            let dst = t.write("dst.txt", "same");
            let at = |secs: i64| {
                if secs >= 0 {
                    now - Duration::from_secs(secs as u64)
                } else {
                    now + Duration::from_secs((-secs) as u64)
                }
            };
            set_mtime_for_test(&src, at(src_age));
            set_mtime_for_test(&dst, now);
            let mut o = opts(&[&src], &dst);
            o.changed = true;
            let stats = run(&o).unwrap();
            assert_eq!(stats.files == 1, expect_copy, "{src_text} {src_age}");
            assert_eq!(stats.skipped == 1, !expect_copy, "{src_text} {src_age}");
        };
        check("same", 0, false); // unchanged
        check("same", 1, false); // within tolerance (FAT rounding)
        check("same", -1, false);
        check("same", -3600, true); // edited
        check("same", 3600, true); // older version restored
        check("sam", 0, true); // smaller, same time (e.g. truncated earlier copy)
        check("longer", 0, true);
        check("diff", 0, false); // same size and time: content isn't compared
    }

    #[test]
    fn update_ignores_differences_within_tolerance() {
        let t = TempDir::new();
        let src = t.write("src.txt", "new");
        let dst = t.write("dst.txt", "old");
        let now = SystemTime::now();
        set_mtime_for_test(&src, now + Duration::from_secs(1));
        set_mtime_for_test(&dst, now);
        let mut o = opts(&[&src], &dst);
        o.update = true;
        assert_eq!(run(&o).unwrap().skipped, 1);
    }

    #[test]
    fn update_copies_only_newer_sources() {
        let t = TempDir::new();
        let src = t.write("src.txt", "new");
        let dst = t.write("dst.txt", "old");
        let now = SystemTime::now();
        set_mtime_for_test(&src, now - Duration::from_secs(3600));
        set_mtime_for_test(&dst, now);

        let mut o = opts(&[&src], &dst);
        o.update = true;
        assert_eq!(run(&o).unwrap().skipped, 1);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");

        set_mtime_for_test(&src, now + Duration::from_secs(3600));
        assert_eq!(run(&o).unwrap().files, 1);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    }

    #[test]
    fn preserves_modification_time() {
        let t = TempDir::new();
        let src = t.write("src.txt", "x");
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        set_mtime_for_test(&src, mtime);
        let dst = t.path("dst.txt");

        run(&opts(&[&src], &dst)).unwrap();

        assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn preserves_folder_times() {
        let t = TempDir::new();
        t.write("src/sub/a.txt", "a");
        t.write("src/b.txt", "b");
        fs::create_dir(t.path("out")).unwrap();
        fs::create_dir(t.path("out/src")).unwrap(); // existing destination folder
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_400_000_000);
        // Children first: setting a time doesn't touch the parent's.
        set_dir_mtime(&t.path("src/sub"), older).unwrap();
        set_dir_mtime(&t.path("src"), old).unwrap();

        for threads in [1, 8] {
            let mut o = opts(&[&t.path("src")], &t.path("out"));
            o.recursive = true;
            o.threads = threads;
            o.force = true;
            assert_eq!(run(&o).unwrap().errors, 0);

            let mtime = |rel: &str| fs::metadata(t.path(rel)).unwrap().modified().unwrap();
            assert_eq!(mtime("out/src"), old, "{threads}");
            assert_eq!(mtime("out/src/sub"), older, "{threads}");
        }
    }

    #[test]
    fn same_file_with_force_is_not_truncated() {
        let t = TempDir::new();
        let src = t.write("a.txt", "keep");
        let mut o = opts(&[&src], &t.path("./a.txt"));
        o.force = true;

        let stats = run(&o).unwrap();

        assert_eq!(stats.errors, 1);
        assert_eq!(fs::read_to_string(&src).unwrap(), "keep");
    }

    #[test]
    fn refuses_to_copy_directory_into_itself() {
        let t = TempDir::new();
        t.write("src/a.txt", "a");
        t.write("src/sub/b.txt", "bb");
        let mut o = opts(&[&t.path("src")], &t.path("src/inner"));
        o.recursive = true;
        let progress = Progress::default();

        let stats = super::run(&o, &AtomicBool::new(false), &progress, &mut |_, _| {}).unwrap();

        assert_eq!(stats.errors, 1);
        assert!(!t.path("src/inner").exists());
        // The refused files still count as processed, so the bar ends full.
        assert_eq!(progress.done_files.load(Ordering::Relaxed), 2);
        assert_eq!(progress.done_bytes.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn directory_requires_recursive() {
        let t = TempDir::new();
        t.write("src/a.txt", "a");

        let stats = run(&opts(&[&t.path("src")], &t.path("out"))).unwrap();

        assert_eq!(stats.errors, 1);
        assert!(!t.path("out").exists());
    }

    #[test]
    fn parallel_copy_matches_sequential() {
        let t = TempDir::new();
        for i in 0..200 {
            t.write(&format!("src/d{}/f{i}.txt", i % 7), &i.to_string());
        }
        for threads in [1, 8] {
            let dest = t.path(&format!("out{threads}"));
            let mut o = opts(&[&t.path("src")], &dest);
            o.recursive = true;
            o.threads = threads;
            let stats = run(&o).unwrap();

            assert_eq!((stats.files, stats.dirs, stats.errors), (200, 8, 0));
            for i in 0..200 {
                let f = dest.join(format!("d{}/f{i}.txt", i % 7));
                assert_eq!(fs::read_to_string(f).unwrap(), i.to_string());
            }
        }
    }

    #[test]
    fn parallel_copy_into_read_only_folder() {
        let t = TempDir::new();
        for i in 0..50 {
            t.write(&format!("src/ro/f{i}.txt"), "x");
        }
        let ro = t.path("src/ro");
        let mut perms = fs::metadata(&ro).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro, perms).unwrap();

        let mut o = opts(&[&t.path("src")], &t.path("out"));
        o.recursive = true;
        o.threads = 8;
        let stats = run(&o).unwrap();

        // Restore so TempDir cleanup can delete them.
        for dir in [&ro, &t.path("out/ro")] {
            let mut perms = fs::metadata(dir).unwrap().permissions();
            assert!(perms.readonly());
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            fs::set_permissions(dir, perms).unwrap();
        }
        assert_eq!((stats.files, stats.errors), (50, 0));
    }

    #[test]
    fn parallel_sources_with_same_name_do_not_race() {
        let t = TempDir::new();
        for i in 0..100 {
            t.write(&format!("a/sub/f{i}.txt"), "a");
            t.write(&format!("b/sub/f{i}.txt"), "b");
        }
        fs::create_dir(t.path("out")).unwrap();
        let mut o = opts(&[&t.path("a/sub"), &t.path("b/sub")], &t.path("out"));
        o.recursive = true;
        o.threads = 8;

        let stats = run(&o).unwrap();

        assert_eq!((stats.files, stats.skipped, stats.errors), (100, 100, 0));
        for i in 0..100 {
            assert_eq!(fs::read_to_string(t.path(&format!("out/sub/f{i}.txt"))).unwrap(), "a");
        }
    }

    #[test]
    fn progress_reaches_totals() {
        let t = TempDir::new();
        t.write("src/a.txt", "abc");
        t.write("src/sub/b.txt", "de");
        t.write("dst/src/a.txt", "old");
        let big = vec![7u8; 3 << 20];
        fs::write(t.path("src/big.bin"), &big).unwrap();
        for threads in [1, 4] {
            let progress = Progress::default();
            let mut o = opts(&[&t.path("src")], &t.path("dst"));
            o.recursive = true;
            o.threads = threads;
            super::run(&o, &AtomicBool::new(false), &progress, &mut |_, _| {}).unwrap();

            let total = 3 + 2 + big.len() as u64;
            assert!(progress.scanned.load(Ordering::Acquire));
            assert_eq!(progress.total_bytes.load(Ordering::Relaxed), total);
            assert_eq!(progress.total_files.load(Ordering::Relaxed), 3);
            // The skipped a.txt counts as processed too.
            assert_eq!(progress.done_bytes.load(Ordering::Relaxed), total);
            assert_eq!(progress.done_files.load(Ordering::Relaxed), 3);
            assert_eq!(fs::read(t.path("dst/src/big.bin")).unwrap(), big);
            fs::remove_file(t.path("dst/src/big.bin")).unwrap();
            fs::remove_file(t.path("dst/src/sub/b.txt")).unwrap();
        }
    }

    #[test]
    fn os_copy_reports_every_byte() {
        let t = TempDir::new();
        // Not a multiple of the sector size, so unbuffered copying must handle the tail.
        let data: Vec<u8> = (0..(5 << 20) + 123).map(|i| (i % 251) as u8).collect();
        fs::write(t.path("big.bin"), &data).unwrap();
        for unbuffered in [false, true] {
            let copy = t.path(&format!("copy-{unbuffered}.bin"));
            let mut reported = 0;
            let n = os_copy(
                &t.path("big.bin"),
                &copy,
                unbuffered,
                &AtomicBool::new(false),
                &mut |b| reported += b,
            )
            .unwrap();
            assert_eq!((n, reported), (data.len() as u64, data.len() as u64));
            assert_eq!(fs::read(&copy).unwrap(), data);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cancel_aborts_file_copy_and_removes_partial() {
        let t = TempDir::new();
        fs::write(t.path("big.bin"), vec![1u8; 1 << 20]).unwrap();
        let err = os_copy(
            &t.path("big.bin"),
            &t.path("copy.bin"),
            false,
            &AtomicBool::new(true),
            &mut |_| {},
        );
        assert!(err.is_err());
        assert!(!t.path("copy.bin").exists());
    }

    #[cfg(windows)]
    #[test]
    fn copies_paths_longer_than_max_path() {
        let t = TempDir::new();
        let src = t.write("a.txt", "long");
        let mut dst = t.path("");
        for _ in 0..6 {
            dst.push("d".repeat(50));
        }
        fs::create_dir_all(&dst).unwrap();
        let dst = dst.join("a.txt");
        assert!(dst.as_os_str().len() > 300);

        let stats = run(&opts(&[&src], &dst)).unwrap();

        assert_eq!(stats.errors, 0);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "long");
    }

    #[test]
    fn dry_run_writes_nothing() {
        let t = TempDir::new();
        t.write("src/a.txt", "abc");
        let mut o = opts(&[&t.path("src")], &t.path("out"));
        o.recursive = true;
        o.dry_run = true;

        let stats = run(&o).unwrap();

        assert_eq!((stats.files, stats.dirs, stats.bytes), (1, 1, 3));
        assert!(!t.path("out").exists());
    }
}
