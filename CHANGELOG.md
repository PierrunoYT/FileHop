# Changelog

All notable changes to this project are documented in this file.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Parallel file copies: "Parallel copies" setting (Auto, 1, 4, 8, 16, 32). Auto copies 16 files at a time, or one at a time when a source or the destination is on a spinning hard disk (detected on Windows and Linux)

## [0.1.0]

### Added

- egui desktop interface: file/folder pickers, drag-and-drop sources, destination browser
- Recursive folder copying with symlink preservation
- Existing-file handling: skip, overwrite, or overwrite if newer
- Dry run mode
- Live progress, cancellation, and a colour-coded log
- Protection against copying a folder into itself or a file onto itself
- Licensed under GPL-3.0-or-later
