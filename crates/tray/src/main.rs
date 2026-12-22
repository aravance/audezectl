//! audezectl-tray: Audeze Maxwell controls in the system tray (StatusNotifierItem: waybar,
//! KDE Plasma, GNOME with the AppIndicator extension, ...).

mod app;
mod icon;
mod notify;
mod worker;

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use clap::Parser;
use ksni::blocking::TrayMethods;
use log::{LevelFilter, Log, Metadata, Record};

#[derive(Parser)]
#[command(name = "audezectl-tray", version, about = "Audeze Maxwell controls in the system tray")]
struct Args {
    /// Seconds between full status reads (mic mute, chat mix, noise filter and power follow within a second or two)
    #[arg(long, value_name = "SECONDS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(5..=3600))]
    interval: u64,
    /// Warn when the battery falls to this percentage (0 disables the warning)
    #[arg(long, value_name = "PERCENT", default_value_t = 15, value_parser = clap::value_parser!(u8).range(0..=100))]
    low_battery: u8,
    /// Log to stderr (-v progress, -vv protocol traffic)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

struct Stderr;

impl Log for Stderr {
    fn enabled(&self, m: &Metadata) -> bool {
        m.level() <= log::max_level()
    }
    fn log(&self, r: &Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{}: {}", r.level().as_str().to_lowercase(), r.args());
        }
    }
    fn flush(&self) {}
}

/// Holds a lock for the life of the process so only one tray icon runs per user.
fn single_instance() -> Result<File, String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let path = dir.join("audezectl-tray.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: flock on a descriptor we own.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("audezectl-tray is already running".into());
    }
    Ok(file)
}

fn main() -> ExitCode {
    let args = Args::parse();
    let level = match args.verbose {
        0 => LevelFilter::Warn,
        1 => LevelFilter::Info,
        2 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };
    if log::set_logger(&Stderr).is_ok() {
        log::set_max_level(level);
    }

    let _instance = match single_instance() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("audezectl-tray: {e}");
            return ExitCode::FAILURE;
        }
    };

    let (tx, rx) = mpsc::channel();
    let handle = match app::TrayApp::new(tx).spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!(
                "audezectl-tray: cannot show a tray icon: {e} (is a tray such as waybar's \"tray\" module running?)"
            );
            return ExitCode::FAILURE;
        }
    };

    let sink = worker::TraySink { handle: handle.clone(), notifier: notify::Notifier::new() };
    let mut w = worker::Worker::new(rx, sink, Box::new(worker::open_first), args.low_battery);
    w.interval = Duration::from_secs(args.interval);
    w.run();

    handle.shutdown().wait();
    ExitCode::SUCCESS
}
