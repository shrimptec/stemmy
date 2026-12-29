#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! Stemmy: split a song into its instruments, on your own computer.
//!
//! No arguments (or audio files) opens the window. `split <file> [--six] [--cpu]`,
//! `self-update [--check]` and `--version` work from a terminal.

mod decode;
mod desktop;
mod library;
mod models;
mod net;
mod player;
mod roformer;
mod tags;
mod ui;
mod update;
mod updater;
mod worker;

use std::{ffi::OsString, path::PathBuf};

/// Opens a folder or web page with the system's program for it.
pub fn open(path: &std::path::Path) -> Result<(), String> {
    let program = if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let mut c = std::process::Command::new(program);
    c.arg(path);
    // The AppImage's own libraries must not leak into other programs.
    for k in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
        c.env_remove(k);
    }
    c.spawn().map(|_| ()).map_err(|e| e.to_string())
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let text: Vec<&str> = args.iter().filter_map(|a| a.to_str()).collect();
    match text.first().copied() {
        Some("--worker") => worker::child_main(&args[1..]),
        Some("--version") => println!("stemmy {}", update::VERSION),
        Some("self-update") => std::process::exit(update::run_cli(text.contains(&"--check"))),
        Some("split") => {
            let Some(file) = args.get(1) else {
                eprintln!("usage: stemmy split <file> [--six|--best] [--cpu]");
                std::process::exit(2);
            };
            let model = if text.contains(&"--best") {
                models::Model::Best
            } else if text.contains(&"--six") {
                models::Model::Six
            } else {
                models::Model::Four
            };
            match worker::split(file.as_ref(), None, model, text.contains(&"--cpu")) {
                Ok(dir) => {
                    println!("done {}", dir.display());
                    worker::exit_now(0);
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    worker::exit_now(1);
                }
            }
        }
        _ => {
            if let Err(e) = ui::run(
                args.iter()
                    .map(PathBuf::from)
                    .filter(|p| p.is_file())
                    .collect(),
            ) {
                eprintln!("stemmy: {e}");
                std::process::exit(1);
            }
        }
    }
}
