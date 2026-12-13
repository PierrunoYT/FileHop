use std::ffi::OsString;
use std::fmt::Display;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Options {
    /// Copy directories recursively (symlinks inside are preserved).
    pub recursive: bool,
    /// Overwrite existing files.
    pub force: bool,
    /// Overwrite only when the source is newer than the existing file.
    pub update: bool,
    /// Report what would happen without writing anything.
    pub dry_run: bool,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
}

/// Progress notification; delivered with the running totals.
#[derive(Debug, Clone)]
pub enum Event {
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

/// Copies every source to the destination. Per-path failures are reported as
/// `Event::Error` and counted in `Stats::errors`; only invalid requests return
/// `Err`. Setting `cancel` stops the copy between entries.
pub fn run(
    opts: &Options,
    cancel: &AtomicBool,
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

    let mut copier = Copier {
        opts,
        stats: Stats::default(),
        cancel,
        on_event,
    };
    for src in &opts.sources {
        if copier.cancelled() {
            break;
        }
        if dest_is_dir {
            match entry_name(src) {
                Some(name) => copier.copy_top(src, &opts.dest.join(name)),
                None => copier.fail(src, "cannot determine file name"),
            }
        } else {
            copier.copy_top(src, &opts.dest);
        }
    }
    Ok(copier.stats)
}

struct Copier<'a> {
    opts: &'a Options,
    stats: Stats,
    cancel: &'a AtomicBool,
    on_event: &'a mut dyn FnMut(&Stats, Event),
}

impl Copier<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Selected sources: symlinks are followed.
    fn copy_top(&mut self, src: &Path, dst: &Path) {
        let meta = match fs::metadata(src) {
            Ok(m) => m,
            Err(e) => return self.fail(src, e),
        };
        if !meta.is_dir() {
            return self.copy_file(src, dst, &meta);
        }
        if !self.opts.recursive {
            return self.fail(src, "is a folder (enable \"Include folder contents\")");
        }
        match is_within(src, dst) {
            Ok(false) => self.copy_dir(src, dst, &meta),
            Ok(true) => self.fail(
                src,
                format!("cannot copy a directory into itself ('{}')", dst.display()),
            ),
            Err(e) => self.fail(src, e),
        }
    }

    fn copy_dir(&mut self, src: &Path, dst: &Path, meta: &Metadata) {
        let created = match fs::symlink_metadata(dst) {
            Ok(m) if m.is_dir() => false,
            Ok(_) => return self.fail(dst, "cannot overwrite non-directory with directory"),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !self.opts.dry_run
                    && let Err(e) = fs::create_dir(dst)
                {
                    return self.fail(dst, e);
                }
                self.stats.dirs += 1;
                self.emit(Event::CreatedDir(dst.to_path_buf()));
                true
            }
            Err(e) => return self.fail(dst, e),
        };

        let entries = match fs::read_dir(src) {
            Ok(entries) => entries,
            Err(e) => return self.fail(src, e),
        };
        for entry in entries {
            if self.cancelled() {
                return;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    self.fail(src, e);
                    continue;
                }
            };
            let child_src = entry.path();
            // DirEntry::metadata does not follow symlinks and is cached on Windows.
            let child_meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    self.fail(&child_src, e);
                    continue;
                }
            };
            let child_dst = dst.join(entry.file_name());
            let ft = child_meta.file_type();
            if ft.is_symlink() {
                self.copy_symlink(&child_src, &child_dst);
            } else if ft.is_dir() {
                self.copy_dir(&child_src, &child_dst, &child_meta);
            } else {
                self.copy_file(&child_src, &child_dst, &child_meta);
            }
        }

        // Applied after the children so a read-only source dir doesn't block them.
        if created
            && !self.opts.dry_run
            && let Err(e) = fs::set_permissions(dst, meta.permissions())
        {
            self.fail(dst, format!("cannot preserve permissions: {e}"));
        }
    }

    fn copy_file(&mut self, src: &Path, dst: &Path, meta: &Metadata) {
        match fs::symlink_metadata(dst) {
            Ok(dst_meta) => {
                if dst_meta.is_dir() {
                    return self.fail(dst, "cannot overwrite directory with non-directory");
                }
                if same_file(src, dst) {
                    return self.fail(src, format!("'{}' is the same file", dst.display()));
                }
                if self.opts.update {
                    if !is_newer(meta, &dst_meta) {
                        return self.skip(dst, "destination is not older");
                    }
                } else if !self.opts.force {
                    return self.skip(dst, "already exists");
                }
                if !self.opts.dry_run
                    && let Err(e) = prepare_overwrite(dst, &dst_meta)
                {
                    return self.fail(dst, e);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return self.fail(dst, e),
        }

        if self.opts.dry_run {
            self.stats.files += 1;
            self.stats.bytes += meta.len();
            return self.emit_copied(src, dst);
        }
        // fs::copy uses the OS fast path (CopyFileExW, copy_file_range, clonefile)
        // and carries over permissions.
        let copied = match fs::copy(src, dst) {
            Ok(n) => n,
            Err(e) => return self.fail(src, e),
        };
        self.stats.files += 1;
        self.stats.bytes += copied;
        self.emit_copied(src, dst);
        // CopyFileExW already preserves the modification time on Windows.
        #[cfg(not(windows))]
        if let Ok(mtime) = meta.modified()
            && let Err(e) = set_mtime(dst, mtime)
        {
            self.fail(dst, format!("cannot preserve modification time: {e}"));
        }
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
                if !self.opts.force {
                    return self.skip(dst, "already exists");
                }
                if !self.opts.dry_run
                    && let Err(e) = remove_link(dst)
                {
                    return self.fail(dst, e);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return self.fail(dst, e),
        }

        if !self.opts.dry_run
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
        self.stats.skipped += 1;
        self.emit(Event::Skipped {
            path: path.to_path_buf(),
            reason,
        });
    }

    fn fail(&mut self, path: &Path, err: impl Display) {
        self.stats.errors += 1;
        self.emit(Event::Error {
            path: path.to_path_buf(),
            message: err.to_string(),
        });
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

fn is_newer(src: &Metadata, dst: &Metadata) -> bool {
    match (src.modified(), dst.modified()) {
        (Ok(s), Ok(d)) => s > d,
        _ => true,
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
fn set_mtime(path: &Path, mtime: std::time::SystemTime) -> io::Result<()> {
    fs::File::open(path)?.set_times(fs::FileTimes::new().set_modified(mtime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::{Duration, SystemTime};

    fn run(opts: &Options) -> Result<Stats, String> {
        super::run(opts, &AtomicBool::new(false), &mut |_, _| {})
    }

    #[test]
    fn cancel_stops_before_copying() {
        let t = TempDir::new();
        let src = t.write("a.txt", "a");
        let stats = super::run(
            &opts(&[&src], &t.path("b.txt")),
            &AtomicBool::new(true),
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
        let mut o = opts(&[&t.path("src")], &t.path("src/inner"));
        o.recursive = true;

        let stats = run(&o).unwrap();

        assert_eq!(stats.errors, 1);
        assert!(!t.path("src/inner").exists());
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
