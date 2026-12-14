# AGENTS.md

Rust (edition 2024) desktop app for copying files and folders, built on eframe/egui 0.38. Primary platform is Windows; Linux and macOS build too.

## Layout

Library crate `filehop` (`src/lib.rs`: `copy`, `format`, private `disk`) shared by two binaries:

- `src/bin/filehop-cli.rs` — command line (clap, indicatif): options map onto `copy::Options`; a thread redraws the bar from `Progress` every 100 ms; Ctrl+C sets the cancel flag (ctrlc). Exit codes 0/1/2/130, tested in `tests/cli.rs`.
- `src/format.rs` — texts shared by both front ends: `event_text`, `summary`, `human_bytes`, `human_duration`.
- `src/main.rs` — GUI: `FileHop` state, `App::logic` (job polling and close interception; also runs while minimized), `App::ui`, source list (pickers, drag-and-drop; each source's `SourceKind` is looked up once, dropped paths on a worker thread), destination, options ("Include folder contents", "Dry run", existing-file handling, "Parallel copies", cache bypass). `start` runs `copy::run` on a worker thread; `poll_job` drains its `Msg`s. `Job` samples `Progress` for the progress bar, speed (last 5 s) and time left. Closing during a copy shows `confirm_close_ui`; after "Cancel copy and close" the window closes once the job has stopped.
- `src/copy.rs` — copy engine. `run(opts, cancel, progress, on_event)`: a `Lister` thread reads each folder once, totals bytes/files into `Progress` and sends `Listed` entries (at most `LIST_AHEAD` queued); the calling thread follows that listing (directory creation, symlinks; never `read_dir` itself); regular files go to a worker pool (`Options::threads`, 0 = auto) or are copied inline with 1 thread. Workers send `Report`s back; only the calling thread touches `Stats` and calls `on_event`. Sources sharing a destination name wait for in-flight copies (`wait_idle`). Folder times and permissions are applied last (`finish_dirs`).
- `os_copy` in `src/copy.rs`: Windows uses `CopyFileExW` with a progress routine (byte progress inside large files, cancel aborts and removes the partial copy, `\\?\` prefix past MAX_PATH via `wide_path`); elsewhere `fs::copy`. Files of `UNBUFFERED_MIN` or more get `COPY_FILE_NO_BUFFERING` when `Ctx::bypass_cache`: not `Options::cache_large_files` and no source or destination on a network share (`disk::is_network`; unbuffered SMB copies measured 3–5× slower).
- `assets/icon.png` (window icon, `include_bytes!` in `main.rs`) and `assets/icon.ico` (16–256 px, embedded in both `.exe` files by `build.rs` with `winresource`).
- `src/disk.rs` — `is_rotational`: seek-penalty query on Windows, `/sys/dev/block/.../queue/rotational` on Linux, `None` elsewhere. Auto mode copies one file at a time when any source or the destination is on a spinning disk, `AUTO_THREADS` otherwise. `is_network`: `GetDriveTypeW == DRIVE_REMOTE` on the volume root (UNC paths, mapped drives); always `false` off Windows.

## Conventions

- egui 0.38 API: `App::ui(&mut self, ui, frame)`, `egui::Panel::{top,bottom}`.
- Never block the UI thread on copying or on the file system (no `is_dir`/`metadata` while drawing: a network share can hang); events arrive over an mpsc channel with `request_repaint`, and the UI repaints every `PROGRESS_REFRESH` while a job runs.
- Let the OS copy files (`os_copy`); never write a read/write loop.
- Per-path failures are `Event::Error` and counted in `Stats::errors`; only invalid requests make `run` return `Err`.
- Every processed file (copied, skipped or failed) adds its full size to `Progress::done_bytes` exactly once (`copy_file`).
- `unsafe` Win32 calls use `windows-sys` and carry a `SAFETY:` comment.

## Checks

```sh
cargo clippy --all-targets                                  # must be warning-free
cargo clippy --all-targets --target x86_64-unknown-linux-gnu # Linux-only code paths
cargo test                                                   # real copies in temp dirs
```

UI changes: run the app and look at the result.

## Git workflow

- Work directly on `main`.
- One commit per fix or feature — never bundle unrelated changes.
- Write clear commit messages describing the fix or feature.
- Run the checks before each commit.

## Documentation

- Update docs with every fix or feature: `README.md` and `CHANGELOG.md` as relevant.
- Docs changes go in the same commit as the code they describe.
