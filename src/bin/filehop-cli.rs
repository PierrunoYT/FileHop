//! Command-line copy with FileHop's engine: `filehop-cli [OPTIONS] SOURCE... DEST`.
//!
//! Exit codes: 0 done, 1 some paths failed, 2 invalid request, 130 cancelled (Ctrl+C).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};

use filehop::copy::{self, Event, Options, Progress};
use filehop::format::{event_text, summary};

#[derive(Parser)]
#[command(
    version,
    about = "Copy files and folders with FileHop's engine",
    override_usage = "filehop-cli [OPTIONS] <SOURCE>... <DEST>"
)]
struct Args {
    /// Files or folders to copy, then the destination: an existing folder, or a
    /// new path when there is one source.
    #[arg(required = true, num_args = 2.., value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// Files copied at once [default: 1 when a spinning disk is involved, 16 otherwise].
    #[arg(short, long, value_parser = clap::value_parser!(u16).range(1..=256))]
    threads: Option<u16>,
    /// What to do with files that already exist at the destination.
    #[arg(short, long, value_enum, default_value_t = Overwrite::Skip)]
    overwrite: Overwrite,
    /// Refuse folder sources instead of copying their contents.
    #[arg(long)]
    no_recursive: bool,
    /// Report what would happen without writing anything.
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Copy files of 1 GiB or more through the OS file cache too (Windows; by
    /// default they bypass it on local disks, so a huge copy doesn't push
    /// everything else out of memory; network shares always use the cache).
    #[arg(long)]
    cache_large_files: bool,
    /// Print every copied file, created folder and skipped file.
    #[arg(short, long)]
    verbose: bool,
    /// Hide the progress bar (it is also hidden when stderr isn't a terminal).
    #[arg(short, long)]
    quiet: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Overwrite {
    /// Keep existing files.
    Skip,
    /// Always overwrite.
    Always,
    /// Overwrite when the source is newer (2 s tolerance).
    Newer,
    /// Overwrite when size or modification time differ (2 s tolerance).
    Changed,
}

const REFRESH: Duration = Duration::from_millis(100);

fn main() -> ExitCode {
    let args = Args::parse();
    let mut sources = args.paths;
    let dest = sources.pop().expect("clap requires two paths");
    let opts = Options {
        recursive: !args.no_recursive,
        force: args.overwrite == Overwrite::Always,
        update: args.overwrite == Overwrite::Newer,
        changed: args.overwrite == Overwrite::Changed,
        dry_run: args.dry_run,
        cache_large_files: args.cache_large_files,
        threads: args.threads.map_or(0, usize::from),
        sources,
        dest,
    };

    let cancel = Arc::new(AtomicBool::new(false));
    let handler_cancel = Arc::clone(&cancel);
    // Without a handler Ctrl+C still ends the process, just without a summary.
    let _ = ctrlc::set_handler(move || handler_cancel.store(true, Ordering::Relaxed));

    let progress = Progress::default();
    let bar = if args.quiet {
        ProgressBar::hidden()
    } else {
        ProgressBar::no_length().with_style(counting_style())
    };
    let verbose = args.verbose;
    let started = Instant::now();
    let finished = AtomicBool::new(false);

    let result = thread::scope(|scope| {
        scope.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                update_bar(&bar, &progress);
                thread::sleep(REFRESH);
            }
        });
        let result = copy::run(&opts, &cancel, &progress, &mut |_, event| match event {
            Event::Error { .. } => bar.suspend(|| eprintln!("error: {}", event_text(&event))),
            _ if verbose => bar.suspend(|| println!("{}", event_text(&event))),
            _ => {}
        });
        finished.store(true, Ordering::Relaxed);
        result
    });
    bar.finish_and_clear();

    match result {
        Ok(stats) => {
            let cancelled = cancel.load(Ordering::Relaxed);
            let prefix = match (cancelled, opts.dry_run) {
                (true, _) => "Cancelled",
                (false, true) => "Dry run finished",
                (false, false) => "Finished",
            };
            println!("{prefix}: {}", summary(&stats, started.elapsed()));
            if cancelled {
                ExitCode::from(130)
            } else if stats.errors > 0 {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(msg) => {
            eprintln!("filehop-cli: {msg}");
            ExitCode::from(2)
        }
    }
}

fn counting_style() -> ProgressStyle {
    ProgressStyle::with_template(
        "{spinner} {bytes} ({binary_bytes_per_sec}) · {msg} · counting…",
    )
    .expect("valid template")
}

fn bar_style() -> ProgressStyle {
    ProgressStyle::with_template(
        "{wide_bar} {percent:>3}% {bytes}/{total_bytes} · {binary_bytes_per_sec} · {eta} left · {msg}",
    )
    .expect("valid template")
}

fn update_bar(bar: &ProgressBar, p: &Progress) {
    let done_files = p.done_files.load(Ordering::Relaxed);
    let total_files = p.total_files.load(Ordering::Relaxed);
    if p.scanned.load(Ordering::Acquire) {
        let total = p.total_bytes.load(Ordering::Relaxed);
        if bar.length() != Some(total) {
            bar.set_length(total);
            bar.set_style(bar_style());
        }
        bar.set_message(format!("{done_files}/{total_files} files"));
    } else {
        bar.set_message(format!("{done_files} files"));
        bar.tick();
    }
    bar.set_position(p.done_bytes.load(Ordering::Relaxed));
}
