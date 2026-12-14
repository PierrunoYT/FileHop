//! User-facing texts shared by the GUI and the command line.

use std::time::Duration;

use crate::copy::{Event, Stats};

pub fn event_text(event: &Event) -> String {
    match event {
        Event::Threads { count: 1, reason } => format!("Copying one file at a time ({reason})."),
        Event::Threads { count, reason } => format!("Copying {count} files at a time ({reason})."),
        Event::Copied { src, dst } => format!("{} → {}", src.display(), dst.display()),
        Event::CreatedDir(dir) => format!("Created {}", dir.display()),
        Event::Skipped { path, reason } => format!("Skipped {}: {reason}", path.display()),
        Event::Error { path, message } => format!("{}: {message}", path.display()),
    }
}

pub fn summary(stats: &Stats, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    let mut line = format!(
        "{} files ({}), {} folders, {} symlinks, {} skipped, {} errors in {:.1}s",
        stats.files,
        human_bytes(stats.bytes),
        stats.dirs,
        stats.symlinks,
        stats.skipped,
        stats.errors,
        secs,
    );
    if secs >= 0.1 && stats.bytes > 0 {
        line += &format!(" ({}/s average)", human_bytes((stats.bytes as f64 / secs) as u64));
    }
    line
}

/// Whole seconds, minutes or hours: "42 s", "3 min 05 s", "1 h 20 min".
pub fn human_duration(secs: f64) -> String {
    let secs = secs.ceil() as u64;
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min {:02} s", secs / 60, secs % 60),
        _ => format!("{} h {:02} min", secs / 3600, secs % 3600 / 60),
    }
}

pub fn human_bytes(bytes: u64) -> String {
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
