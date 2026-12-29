//! The window's side of self-update: runs the check and the install on worker threads and keeps what the
//! Settings page shows. The rules themselves live in `update.rs`.

use crate::update::{self, Config, Update};
use eframe::egui;
use std::{
    path::PathBuf,
    sync::mpsc::{channel, Receiver, Sender},
};

pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Update),
    Installing(Update),
    Failed(String),
}

enum Msg {
    Checked {
        result: Result<Option<Update>, String>,
        quiet: bool,
    },
    Installed(Result<PathBuf, String>),
}

pub struct Updater {
    pub state: State,
    cfg: Config,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl Updater {
    pub fn new() -> Updater {
        let (tx, rx) = channel();
        Updater {
            state: State::Idle,
            cfg: Config::default(),
            tx,
            rx,
        }
    }

    /// Tidy up after an update, and (if wanted, and only for an installed copy) look for a new version quietly.
    pub fn at_start(&mut self, ctx: &egui::Context, auto: bool) {
        update::cleanup_old(&self.cfg);
        // Only a copy that can replace itself checks quietly.
        if auto && self.can_update().is_ok() {
            self.check(ctx, true);
        }
    }

    /// Why this copy cannot replace itself, if it cannot.
    pub fn can_update(&self) -> Result<(), String> {
        update::self_target(&self.cfg).map(|_| ()).map_err(|e| e.0)
    }

    /// `quiet`: say nothing if it fails (no network at start-up is not worth a message).
    pub fn check(&mut self, ctx: &egui::Context, quiet: bool) {
        if matches!(self.state, State::Checking | State::Installing(_)) {
            return;
        }
        if !quiet {
            self.state = State::Checking;
        }
        let (tx, cfg, ctx) = (self.tx.clone(), self.cfg.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = update::check(&update::http_fetch, &cfg).map_err(|e| e.0);
            let _ = tx.send(Msg::Checked { result, quiet });
            ctx.request_repaint();
        });
    }

    pub fn install(&mut self, ctx: &egui::Context) {
        let State::Available(u) = &self.state else {
            return;
        };
        let u = u.clone();
        self.state = State::Installing(u.clone());
        let (tx, cfg, ctx) = (self.tx.clone(), self.cfg.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result =
                update::download_and_install(&update::http_fetch, &u, &cfg).map_err(|e| e.0);
            let _ = tx.send(Msg::Installed(result));
            ctx.request_repaint();
        });
    }

    /// Takes in what the workers said. Returns the replaced file once an update is installed: the caller then
    /// starts it and closes the window.
    pub fn poll(&mut self) -> Option<PathBuf> {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Checked { result, quiet } => {
                    if matches!(self.state, State::Installing(_)) {
                        continue;
                    }
                    self.state = match result {
                        Ok(Some(u)) => State::Available(u),
                        Ok(None) => State::UpToDate,
                        Err(_) if quiet => State::Idle,
                        Err(e) => State::Failed(e),
                    };
                }
                Msg::Installed(Ok(path)) => return Some(path),
                Msg::Installed(Err(e)) => self.state = State::Failed(e),
            }
        }
        None
    }

    pub fn available(&self) -> Option<&Update> {
        match &self.state {
            State::Available(u) => Some(u),
            _ => None,
        }
    }
}

/// Opens the page every build can be downloaded from.
pub fn open_download_page() -> Result<(), String> {
    crate::open(std::path::Path::new(update::RELEASES_PAGE))
}

/// Settings > Updates. Returns true when the "look at start" box changed.
pub fn section(ui: &mut egui::Ui, u: &mut Updater, check_on: &mut bool) -> bool {
    let ctx = ui.ctx().clone();
    ui.label(format!("Stemmy {}", update::VERSION));
    let can = u.can_update();
    let changed = ui
        .checkbox(check_on, "Look for a new version when Stemmy starts")
        .changed();
    ui.horizontal(|ui| {
        let busy = matches!(u.state, State::Checking | State::Installing(_));
        if ui
            .add_enabled(!busy, egui::Button::new("Check for updates"))
            .clicked()
        {
            u.check(&ctx, false);
        }
        if u.available().is_some() {
            if can.is_ok() {
                if ui
                    .add_enabled(!busy, egui::Button::new("Install and restart"))
                    .clicked()
                {
                    u.install(&ctx);
                }
            } else if ui.button("Open the download page").clicked() {
                let _ = open_download_page();
            }
        }
        let text = match &u.state {
            State::Checking => "Checking…".to_string(),
            State::UpToDate => "You have the newest version.".to_string(),
            State::Available(a) => format!("{} is available.", a.version),
            State::Installing(a) => format!("Installing {}…", a.version),
            State::Failed(e) => format!("Could not update: {e}"),
            State::Idle => String::new(),
        };
        ui.label(text);
    });
    if let Some(a) = u.available() {
        if !a.notes.is_empty() {
            ui.label(egui::RichText::new(&a.notes).weak().small());
        }
    }
    if let (Err(why), true) = (&can, u.available().is_some()) {
        ui.label(egui::RichText::new(why).weak().small());
    }
    changed
}
