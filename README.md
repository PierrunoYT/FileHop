<p align="center"><img src="assets/icon.png" alt="FileHop logo: a document hopping along a blue arc between two folders" width="160"></p>

<h1 align="center">FileHop</h1>

<p align="center"><strong>Copy files and folders fast, with a clear view of what happens.</strong></p>

<p align="center">
  <img src="https://img.shields.io/badge/platforms-Windows%20%7C%20Linux-0078D4" alt="Platforms: Windows | Linux">
  <img src="https://img.shields.io/badge/made%20with-Rust-dea584?logo=rust" alt="Made with Rust">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-4c1" alt="License: GPL-3.0"></a>
</p>

<p align="center">
  <a href="#build-and-run">Get started</a> ·
  <a href="#features">Features</a> ·
  <a href="#command-line">Command line</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

FileHop is a free, open-source file copier written in Rust with
[eframe/egui](https://github.com/emilk/egui). Drop files and folders on the window, pick a
destination and copy: FileHop lets the operating system do the copying, runs many copies at once
on SSDs, and shows bytes, speed and time left while it works. The same engine is available from a
terminal as `filehop-cli`.

FileHop is one of the open-source desktop apps from [Pierruno](https://pierruno.dev/).

## Features

- **Simple sources and destination.** Add files and folders with the pickers or drag them onto the
  window; copy into an existing folder or to a new file or folder path.
- **The OS does the copying.** `CopyFileExW` on Windows (kernel-side copy, server-side offload on
  SMB shares), `copy_file_range` or reflinks on Linux. Permissions and modification times are kept,
  for folders too.
- **Parallel copies.** 16 files at a time on SSDs and network shares, one at a time when a spinning
  hard disk is involved, detected automatically. Choose 1–32 under **Parallel copies**.
- **Progress with speed and time left.** Percentage, bytes and files done, speed over the last
  5 seconds and an estimate of the time left. On Windows the bar also moves inside large files.
- **Existing files.** Skip, overwrite, overwrite if newer, or overwrite if changed (size or
  modification time differ). Times within 2 seconds count as equal, so repeated syncs to FAT drives
  and network shares skip unchanged files.
- **Large files.** On Windows, files of 1 GiB or more on local disks bypass the OS file cache, so
  one huge copy doesn't push everything else out of memory (switch it off for maximum speed).
  Copies to or from network shares keep using the cache; bypassing it made them several times
  slower. Paths longer than 260 characters work.
- **Dry run.** See what would be copied, skipped or created without writing anything.
- **Cancel at any time.** On Windows this also stops a large file midway and removes the partial copy.
  Closing the window during a copy asks first, then cancels cleanly.
- **Log.** Colour-coded copies, skips and errors, and a summary with the average speed.
- **Recursive copies.** Symlinks inside folders are recreated as symlinks.

### Safety checks

- Refuses to copy a folder into itself.
- Refuses to copy a file onto itself, even when overwriting.
- A symlink at the destination is replaced, never written through.
- Sources that share a name (e.g. `a\photos` and `b\photos`) are copied one after the other, so
  parallel copies never write the same file at once.

## Platforms

| | Windows | Linux |
| --- | :---: | :---: |
| Copy, progress, dry run, overwrite modes | ✓ | ✓ |
| Spinning-disk detection | ✓ | ✓ |
| Progress inside large files, cancel midway | ✓ | |
| Bypass the file cache for files ≥ 1 GiB (local disks) | ✓ | |
| Window and `.exe` icon | ✓ | window only |

macOS should build as well but has not been tested.

## Build and run

You need a recent stable [Rust toolchain](https://rustup.rs/) (edition 2024).

```sh
cargo run --release                                # the window
cargo run --release --bin filehop-cli -- --help    # the command line
```

Binaries: `target/release/filehop` (`filehop.exe` on Windows; no console window in release builds)
and `target/release/filehop-cli`.

## Command line

```sh
filehop-cli [OPTIONS] <SOURCE>... <DEST>

  -t, --threads <N>        files copied at once (default: 1 on spinning disks, 16 otherwise)
  -o, --overwrite <MODE>   skip (default) | always | newer | changed
  -n, --dry-run            report what would happen without writing anything
      --cache-large-files  copy files ≥ 1 GiB through the OS file cache too (Windows)
      --no-recursive       refuse folder sources
  -v, --verbose            print every copied file, created folder and skipped file
  -q, --quiet              hide the progress bar
```

```sh
filehop-cli D:\Photos E:\Backup                      # copy D:\Photos into E:\Backup
filehop-cli -o changed D:\Photos E:\Backup           # sync again: only changed files
filehop-cli -n -v D:\Projects E:\Backup              # list what would happen
```

The progress bar goes to stderr and is hidden when stderr isn't a terminal. Errors go to stderr,
the summary to stdout. Exit codes: `0` done, `1` some paths failed, `2` invalid request, `130`
cancelled with Ctrl+C.

## Notes

- On Windows, recreating symlinks requires Developer Mode or administrator rights; otherwise each
  symlink is logged as an error and the rest of the copy continues.
- Antivirus software can slow down copies of many small files, more for unsigned programs such as a
  self-built FileHop than for signed ones.

## Development

```sh
cargo clippy --all-targets
cargo test
```

The window and `.exe` icons come from `assets/icon.png` (256 px, embedded as the window icon) and
`assets/icon.ico`, which `build.rs` embeds into both Windows executables.

## License

FileHop is free software, licensed under the [GNU General Public License v3.0 or later](LICENSE).
It comes with no warranty; see [LICENSE](LICENSE) for details.
