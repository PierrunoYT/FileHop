//! `filehop-cli` end to end: copies, options and exit codes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "filehop-cli-test-{}-{}",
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

fn cli(args: &[&dyn AsRef<std::ffi::OsStr>]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_filehop-cli"))
        .args(args.iter().map(|a| a.as_ref()))
        .output()
        .unwrap()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn copies_tree_with_threads() {
    let t = TempDir::new();
    t.write("src/a.txt", "a");
    t.write("src/sub/b.txt", "b");
    let out = cli(&[&"--threads", &"4", &t.path("src"), &t.path("out")]);

    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(read(&t.path("out/sub/b.txt")), "b");
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Finished: 2 files"));
}

#[test]
fn overwrite_modes() {
    let t = TempDir::new();
    // Different size, so "changed" copies although both were just written.
    let src = t.write("src.txt", "newer");
    let dst = t.write("dst.txt", "old");

    assert_eq!(cli(&[&src, &dst]).status.code(), Some(0));
    assert_eq!(read(&dst), "old");
    assert_eq!(cli(&[&"--overwrite", &"changed", &src, &dst]).status.code(), Some(0));
    assert_eq!(read(&dst), "newer");
}

#[test]
fn dry_run_writes_nothing() {
    let t = TempDir::new();
    let src = t.write("a.txt", "a");
    let out = cli(&[&"-n", &src, &t.path("b.txt")]);
    assert_eq!(out.status.code(), Some(0));
    assert!(!t.path("b.txt").exists());
}

#[test]
fn per_path_errors_exit_1() {
    let t = TempDir::new();
    let out = cli(&[&t.path("missing.txt"), &t.path("out.txt")]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
}

#[test]
fn invalid_requests_exit_2() {
    let t = TempDir::new();
    let a = t.write("a.txt", "a");
    let b = t.write("b.txt", "b");
    // Several sources need an existing folder.
    assert_eq!(cli(&[&a, &b, &t.path("nope")]).status.code(), Some(2));
    // Only one path.
    assert_eq!(cli(&[&a]).status.code(), Some(2));
    assert_eq!(cli(&[&"--threads", &"0", &a, &b]).status.code(), Some(2));
}
