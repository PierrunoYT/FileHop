# Changelog

All notable changes to this project are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Parallel file copies: "Parallel copies" setting (Auto, 1, 4, 8, 16, 32). Auto copies 16 files at a time, or one at a time when a source or the destination is on a spinning hard disk (detected on Windows and Linux)
- Progress bar with percentage, bytes and files done, transfer speed (over the last 5 seconds) and estimated time left; the total is counted alongside the copy. On Windows it updates while a large file is being copied
- Average speed in the finished summary
- On Windows, cancelling stops large files midway and removes the partial copy
- "Overwrite if changed": copies only when size or modification time differ, so repeated syncs skip identical files
- App icon (window, taskbar and both `.exe` files)
- `filehop-cli` command-line tool with an indicatif progress bar, `--threads`, `--overwrite`, `--dry-run`, `--verbose`, `--quiet`, Ctrl+C cancellation and exit codes
- "Bypass the file cache for files of 1 GiB or more" setting (on by default) and `filehop-cli --cache-large-files`, for when speed matters more than keeping other files cached

### Changed

- "Overwrite if newer" treats modification times within 2 seconds as equal, so FAT drives and network shares that round times don't recopy unchanged files
- On Windows, files of 1 GiB or more on local disks are copied without the OS file cache (COPY_FILE_NO_BUFFERING), so a huge copy no longer pushes everything else out of memory. Copies to or from network shares (UNC paths, mapped drives) keep the cache: over SMB, unbuffered copies of a 2 GiB file ran at about 30 MiB/s against 90–200 MiB/s cached

### Fixed

- The window no longer freezes while a source on a slow or disconnected network share is listed: whether a source is a file or folder is looked up once, off the UI thread, and unreachable sources are marked
- Copied folders keep their modification time instead of getting the time of the copy (like robocopy's `/DCOPY:T`)
- Each folder is read once: the listing that counts the totals for the progress bar now also drives the copy, instead of a separate scan reading every folder a second time (dry run of 10,000 files over SMB: 0.42 s → 0.31 s). Files inside a refused folder (e.g. copying a folder into itself) now count as processed, so the progress bar still ends full
- Closing the window during a copy asks first ("Cancel copy and close" or "Keep copying") and then stops cleanly, instead of killing the copy and leaving a half-written file behind

## [0.1.0]

### Added

- egui desktop interface: file/folder pickers, drag-and-drop sources, destination browser
- Recursive folder copying with symlink preservation
- Existing-file handling: skip, overwrite, or overwrite if newer
- Dry run mode
- Live progress, cancellation, and a colour-coded log
- Protection against copying a folder into itself or a file onto itself
- Licensed under GPL-3.0-or-later
