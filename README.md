# FileHop

A small desktop app for copying files and folders, built with Rust and [egui](https://github.com/emilk/egui).

## Features

- Add sources with file/folder pickers or by dragging them onto the window
- Copy into an existing folder, or to a new file/folder path
- Recursive folder copies; symlinks inside folders are recreated as symlinks
- Existing files: skip, overwrite, overwrite only if the source is newer, or overwrite only if size or modification time differ (fast repeated syncs; times within 2 seconds count as equal, for FAT drives and network shares)
- Dry run to preview what would be copied
- Live progress bar with bytes copied, files done, transfer speed and time left; on Windows it also moves while a large file is being copied
- Cancel at any time (on Windows this also stops a large file midway and removes its partial copy), and a colour-coded log of copies, skips and errors
- Uses the OS's native fast copy; preserves permissions and modification times
- On Windows, files of 1 GiB or more bypass the OS file cache so they don't push other programs' cached data out of memory
- Copies many files in parallel (16 at a time by default), and one at a time when a spinning hard disk is involved; adjustable under "Parallel copies"

### Safety checks

- Refuses to copy a folder into itself
- Refuses to copy a file onto itself, even when overwriting
- A symlink at the destination is replaced, never written through

## Building

Requires a recent stable Rust toolchain (edition 2024).

```sh
cargo run --release
```

The release binary is written to `target/release/filehop` (`filehop.exe` on Windows) and starts without a console window on Windows.

## Command line

`filehop-cli` (`target/release/filehop-cli`) runs the same copy engine from a terminal, with a progress bar showing bytes, speed and time left:

```sh
filehop-cli [OPTIONS] <SOURCE>... <DEST>

  -t, --threads <N>        files copied at once (default: 1 on spinning disks, 16 otherwise)
  -o, --overwrite <MODE>   skip (default) | always | newer | changed
  -n, --dry-run            report what would happen without writing anything
      --no-recursive       refuse folder sources
  -v, --verbose            print every copied file, created folder and skipped file
  -q, --quiet              hide the progress bar
```

Errors go to stderr, the summary to stdout. Exit codes: 0 done, 1 some paths failed, 2 invalid request, 130 cancelled with Ctrl+C.

Run the tests with:

```sh
cargo test
```

## Notes

- On Windows, recreating symlinks requires Developer Mode or administrator rights; otherwise each symlink is logged as an error and the rest of the copy continues.

## License

Licensed under the GNU General Public License v3.0 or later. See [LICENSE](LICENSE).
