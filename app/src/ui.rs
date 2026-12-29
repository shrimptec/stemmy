//! The window.

use crate::library::Strip;
use crate::tags::Style;
use crate::{
    decode, library,
    models::Model,
    player::{self, Mix, Track},
    updater::{self, Updater},
    worker::{self, Event},
};
use eframe::egui::{self, pos2, vec2, Color32, Rect, RichText, Sense, Stroke};
use std::{
    collections::VecDeque,
    path::PathBuf,
    process::Child,
    sync::{
        atomic::Ordering::Relaxed,
        mpsc::{channel, Receiver, Sender},
        Arc,
    },
    time::Instant,
};

/// A split to do: `song` is set when it is another split of a song already in the library.
#[derive(Clone, PartialEq)]
struct Work {
    input: PathBuf,
    song: Option<PathBuf>,
    model: Model,
    /// `song` is a new copy, thrown away if the split does not finish.
    copy: bool,
}

impl Work {
    fn name(&self) -> String {
        name_of(self.song.as_deref().unwrap_or(&self.input))
    }
}

struct Job {
    work: Work,
    cpu: bool,
    /// When the first piece came back, for the time left.
    since: Option<(Instant, f32)>,
    child: Child,
    message: String,
    fraction: f32,
}

/// The song on screen.
struct Open {
    song: library::Song,
    model: Model,
    track: Arc<Track>,
    mix: Arc<Mix>,
    /// Held so the sound keeps playing.
    _stream: Option<cpal::Stream>,
    strips: Vec<Strip>,
}

impl Open {
    fn gains(&self) -> Vec<f32> {
        let volume: Vec<f32> = self.strips.iter().map(|s| s.volume).collect();
        let mute: Vec<bool> = self.strips.iter().map(|s| s.mute).collect();
        let solo: Vec<bool> = self.strips.iter().map(|s| s.solo).collect();
        player::audible(&volume, &mute, &solo)
    }

    /// Remembers the controls with the song.
    fn keep_mix(&mut self) -> Result<(), String> {
        let mix = self
            .track
            .stems
            .iter()
            .zip(&self.strips)
            .map(|(stem, strip)| (stem.name.clone(), *strip))
            .collect();
        self.song.mixes.insert(self.model.id().into(), mix);
        self.song.save()
    }
}

/// Where to start a song that is being loaded: carried over when switching between its splits.
#[derive(Clone, Copy, Default)]
struct Resume {
    seconds: f64,
    playing: bool,
}

enum Msg {
    Worker(Event),
    Loaded(Box<library::Song>, Model, Resume, Result<Track, String>),
    Saved(Result<String, String>),
    /// Songs from earlier versions have had their tags read.
    Tagged,
}

struct App {
    style: Style,
    /// The open song's cover.
    cover: Option<egui::TextureHandle>,
    /// Playback volume over all stems.
    master: f32,
    songs: Vec<library::Song>,
    model: Model,
    queue: VecDeque<Work>,
    search: String,
    /// Song folder and the new title being typed.
    renaming: Option<(PathBuf, String)>,
    export_dir: Option<PathBuf>,
    last: Option<PathBuf>,
    job: Option<Job>,
    open: Option<Open>,
    loading: Option<PathBuf>,
    status: String,
    settings_open: bool,
    updater: Updater,
    check_on_start: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Prefs {
    /// Master volume, 1.0 = as recorded.
    master: Option<f32>,
    six: bool,
    /// The "New songs" choice and the split last shown; `six` is what 0.1.x wrote.
    model: Option<String>,
    last_model: Option<String>,
    names: Option<String>,
    no_update_check: bool,
    /// The song folder that was open, and the split shown.
    last: Option<PathBuf>,
    export_dir: Option<PathBuf>,
}

fn prefs_path() -> PathBuf {
    library::data_dir().join("settings.json")
}

pub fn run(files: Vec<PathBuf>) -> eframe::Result {
    let icon =
        eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon/stemmy-256.png"))
            .unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Stemmy")
            .with_app_id(crate::desktop::app_id())
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([760.0, 440.0])
            .with_icon(icon),
        // OpenGL: less memory than wgpu; vsync off keeps resizing smooth.
        renderer: eframe::Renderer::Glow,
        glow_options: eframe::egui_glow::GlowConfiguration {
            vsync: false,
            ..Default::default()
        },
        ..Default::default()
    };
    eframe::run_native(
        "Stemmy",
        options,
        Box::new(|cc| {
            neutral(&cc.egui_ctx);
            Ok(Box::new(App::new(&cc.egui_ctx, files)))
        }),
    )
}

/// Grey selections instead of egui's blue; follows the system's light or dark.
fn neutral(ctx: &egui::Context) {
    for (theme, fill, text) in [
        (egui::Theme::Dark, Color32::from_gray(80), Color32::WHITE),
        (egui::Theme::Light, Color32::from_gray(185), Color32::BLACK),
    ] {
        ctx.style_mut_of(theme, |s| {
            s.visuals.selection.bg_fill = fill;
            s.visuals.selection.stroke.color = text;
        });
    }
}

impl App {
    fn new(ctx: &egui::Context, files: Vec<PathBuf>) -> App {
        let prefs: Prefs = std::fs::read(prefs_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let (tx, rx) = channel();
        let mut app = App {
            style: prefs
                .names
                .as_deref()
                .and_then(Style::from_label)
                .unwrap_or_default(),
            cover: None,
            master: prefs.master.map_or(1.0, |v| v.clamp(0.0, 1.5)),
            songs: library::list(),
            model: prefs
                .model
                .as_deref()
                .and_then(Model::from_id)
                .unwrap_or(if prefs.six { Model::Six } else { Model::Four }),
            queue: VecDeque::new(),
            search: String::new(),
            renaming: None,
            export_dir: prefs.export_dir.clone(),
            last: prefs.last.clone(),
            job: None,
            open: None,
            loading: None,
            status: String::new(),
            settings_open: std::env::var_os("STEMMY_SETTINGS").is_some(),
            updater: Updater::new(),
            check_on_start: !prefs.no_update_check,
            tx,
            rx,
        };
        app.updater.at_start(ctx, app.check_on_start);
        app.read_old_tags(ctx);
        let resume_last = files.is_empty();
        app.add(ctx, files);
        if resume_last {
            let model = prefs
                .last_model
                .as_deref()
                .and_then(Model::from_id)
                .unwrap_or_default();
            if let Some(song) = app
                .songs
                .iter()
                .find(|s| Some(&s.dir) == prefs.last.as_ref())
            {
                let song = song.clone();
                app.load(ctx, song, model, Resume::default());
            }
        }
        // For screenshots: show a song straight away.
        if let Ok(title) = std::env::var("STEMMY_SELECT") {
            if let Some(song) = app.songs.iter().find(|s| s.title == title).cloned() {
                app.open_song(ctx, song);
            }
        }
        app
    }

    /// Off the window thread: it reads audio files and shrinks pictures.
    fn read_old_tags(&self, ctx: &egui::Context) {
        let mut songs = self.songs.clone();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut any = false;
            for song in &mut songs {
                if song.read_tags() {
                    // Read again just before writing: the mix may have changed meanwhile.
                    if let Some(mut now) = library::read(&song.dir) {
                        now.tags = song.tags.clone();
                        any |= now.save().is_ok();
                    }
                }
            }
            if any {
                let _ = tx.send(Msg::Tagged);
                ctx.request_repaint();
            }
        });
    }

    fn save_prefs(&self) {
        let prefs = Prefs {
            names: Some(self.style.label().into()),
            master: Some(self.master),
            six: self.model == Model::Six,
            no_update_check: !self.check_on_start,
            last: self.last.clone(),
            model: Some(self.model.id().into()),
            last_model: self.open.as_ref().map(|o| o.model.id().into()),
            export_dir: self.export_dir.clone(),
        };
        let _ = std::fs::create_dir_all(library::data_dir());
        let _ = std::fs::write(prefs_path(), serde_json::to_vec(&prefs).unwrap_or_default());
    }

    fn add(&mut self, ctx: &egui::Context, files: Vec<PathBuf>) {
        for file in files {
            let known = file
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| decode::EXTENSIONS.iter().any(|k| k.eq_ignore_ascii_case(e)));
            if !known {
                self.status = format!("Not an audio file Stemmy can read: {}", file.display());
                continue;
            }
            // The same audio again opens the song instead of making a twin.
            if let Some(song) = library::find_same(&self.songs, &file).cloned() {
                if song.split_dir(self.model).is_some() {
                    self.status = format!("{} is already in your songs", song.name(self.style));
                    self.load(ctx, song, self.model, Resume::default());
                } else {
                    self.split_again(ctx, &song, self.model);
                }
                continue;
            }
            self.enqueue(Work {
                input: file,
                song: None,
                model: self.model,
                copy: false,
            });
        }
        self.next_job(ctx);
    }

    fn enqueue(&mut self, work: Work) {
        let busy = self.job.as_ref().is_some_and(|j| j.work == work);
        if !busy && !self.queue.contains(&work) {
            self.queue.push_back(work);
        }
    }

    /// Whether this split of this song is running or waiting.
    fn pending(&self, song: &library::Song, model: Model) -> bool {
        self.job
            .iter()
            .map(|j| &j.work)
            .chain(&self.queue)
            .any(|w| w.model == model && w.song.as_ref() == Some(&song.dir))
    }

    fn split_again(&mut self, ctx: &egui::Context, song: &library::Song, model: Model) {
        self.enqueue(Work {
            input: song.resplit_input(),
            song: Some(song.dir.clone()),
            model,
            copy: false,
        });
        self.next_job(ctx);
    }

    /// A separate entry from the same audio, split with `model`, with its own name and mix.
    fn duplicate(&mut self, ctx: &egui::Context, song: &library::Song, model: Model) {
        let name = format!("{} ({})", song.name(self.style), engine_name(model));
        match library::copy_of(song, name) {
            Ok(dir) => {
                self.enqueue(Work {
                    input: song.resplit_input(),
                    song: Some(dir),
                    model,
                    copy: true,
                });
                self.next_job(ctx);
            }
            Err(e) => self.status = format!("Could not duplicate it: {e}"),
        }
    }

    fn next_job(&mut self, ctx: &egui::Context) {
        if self.job.is_none() {
            if let Some(work) = self.queue.pop_front() {
                self.start(ctx, work, false);
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context, work: Work, cpu: bool) {
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        let spawned = worker::spawn(
            &work.input,
            work.song.as_deref(),
            work.model,
            cpu,
            move |e| {
                let _ = tx.send(Msg::Worker(e));
                ctx.request_repaint();
            },
        );
        match spawned {
            Ok(child) => {
                self.status.clear();
                self.job = Some(Job {
                    work,
                    cpu,
                    since: None,
                    child,
                    message: "Starting".into(),
                    fraction: 0.0,
                });
            }
            Err(e) => self.status = format!("Could not start the splitter: {e}"),
        }
    }

    /// Opens a song in the split chosen for new songs, or else the one it has.
    fn open_song(&mut self, ctx: &egui::Context, song: library::Song) {
        let model = [self.model, Model::Best, Model::Six, Model::Four]
            .into_iter()
            .find(|m| song.split_dir(*m).is_some())
            .unwrap_or(self.model);
        self.load(ctx, song, model, Resume::default());
    }

    fn load(&mut self, ctx: &egui::Context, song: library::Song, model: Model, resume: Resume) {
        self.open = None; // stops the sound and frees the old song first
        let Some(dir) = song.split_dir(model) else {
            self.status = format!("{} has no stems", song.title);
            return;
        };
        self.loading = Some(song.dir.clone());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let track = player::load(&dir, library::names(model));
            let _ = tx.send(Msg::Loaded(Box::new(song), model, resume, track));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Worker(event) => self.worker_event(ctx, event),
                Msg::Loaded(song, model, resume, track) => {
                    // Its tags may have been read since the load began.
                    let song = library::read(&song.dir).unwrap_or(*song);
                    // A later click replaces an earlier one.
                    if self.loading.as_ref() != Some(&song.dir) {
                        continue;
                    }
                    self.loading = None;
                    match track {
                        Ok(track) => {
                            self.cover = load_cover(ctx, &song.dir);
                            self.show(song, model, resume, track);
                        }
                        Err(e) => self.status = e,
                    }
                }
                Msg::Saved(Ok(m)) | Msg::Saved(Err(m)) => self.status = m,
                Msg::Tagged => {
                    self.songs = library::list();
                    if let Some(open) = &mut self.open {
                        if let Some(song) = self.songs.iter().find(|s| s.dir == open.song.dir) {
                            open.song.tags = song.tags.clone();
                            self.cover = load_cover(ctx, &open.song.dir);
                        }
                    }
                }
            }
        }
        if let Some(path) = self.updater.poll() {
            match crate::update::relaunch(&path) {
                Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => self.status = e.0,
            }
        }
    }

    fn worker_event(&mut self, ctx: &egui::Context, event: Event) {
        let Some(job) = &mut self.job else { return };
        match event {
            Event::Message(m) => job.message = m,
            Event::Progress(done, total) => {
                job.fraction = done as f32 / total.max(1) as f32;
                job.since.get_or_insert((Instant::now(), job.fraction));
            }
            Event::Done(dir) => {
                let _ = job.child.wait();
                let work = job.work.clone();
                self.job = None;
                self.songs = library::list();
                if let Some(song) = library::read(&dir) {
                    let playing = self
                        .open
                        .as_ref()
                        .is_some_and(|o| o.mix.playing.load(Relaxed));
                    match &self.open {
                        // A new split of the song on screen: switch to it where we are.
                        Some(o) if o.song.dir == dir => {
                            let resume = Resume {
                                seconds: o.mix.position() / o.track.rate as f64,
                                playing,
                            };
                            self.load(ctx, song, work.model, resume);
                        }
                        // Do not cut off a song that is playing.
                        _ if playing => {
                            self.status = format!("Finished splitting {}", song.name(self.style))
                        }
                        _ => self.load(ctx, song, work.model, Resume::default()),
                    }
                }
                self.next_job(ctx);
            }
            Event::Failed(e) => {
                let _ = job.child.wait();
                let (work, cpu) = (job.work.clone(), job.cpu);
                let split_started = job.fraction > 0.0
                    || job.message.contains("graphics card")
                    || job.message.contains("Starting the model");
                self.job = None;
                remove_partial();
                if !cpu && split_started {
                    // The graphics driver failed: try once more without it.
                    self.start(ctx, work, true);
                } else {
                    self.status = format!("Could not split {}: {e}", work.name());
                    discard(&work);
                    self.next_job(ctx);
                }
            }
        }
    }

    fn show(&mut self, song: library::Song, model: Model, resume: Resume, track: Track) {
        let track = Arc::new(track);
        let saved = song.mixes.get(model.id());
        let strips = track
            .stems
            .iter()
            .map(|s| {
                saved
                    .and_then(|m| m.get(&s.name))
                    .copied()
                    .unwrap_or_default()
            })
            .collect();
        let mix = Arc::new(Mix::new(track.stems.len()));
        mix.seek(resume.seconds * track.rate as f64);
        let stream = player::open(track.clone(), mix.clone())
            .map_err(|e| self.status = format!("No sound: {e}"))
            .ok();
        self.last = Some(song.dir.clone());
        self.open = Some(Open {
            song,
            model,
            track,
            mix: mix.clone(),
            _stream: stream,
            strips,
        });
        // Gains first, so a carried-over playback never blurts out muted stems.
        if let Some(open) = &self.open {
            for (i, g) in open.gains().into_iter().enumerate() {
                mix.set_gain(i, g * self.master);
            }
        }
        mix.playing.store(resume.playing, Relaxed);
        self.save_prefs();
    }

    fn cancel(&mut self, ctx: &egui::Context) {
        if let Some(mut job) = self.job.take() {
            let _ = job.child.kill();
            let _ = job.child.wait();
            remove_partial();
            discard(&job.work);
            self.status = "Cancelled".into();
            self.next_job(ctx);
        }
    }

    fn library_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(6.0);
        if ui
            .add_sized(
                [ui.available_width(), 30.0],
                egui::Button::new("Add songs\u{2026}"),
            )
            .clicked()
        {
            self.choose(&ctx);
        }
        ui.horizontal(|ui| {
            ui.label("New:");
            let a = ui
                .selectable_value(&mut self.model, Model::Four, "4 stems")
                .on_hover_text("Vocals, drums, bass, other. The cleaner choice.");
            let b = ui
                .selectable_value(&mut self.model, Model::Six, "6 stems")
                .on_hover_text("Adds guitar and piano. The piano track is weak.");
            let c = ui
                .selectable_value(&mut self.model, Model::Best, "Best")
                .on_hover_text(BEST_HINT);
            if a.changed() || b.changed() || c.changed() {
                self.save_prefs();
            }
        });
        ui.separator();
        if self.songs.len() > 6 {
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search songs")
                    .desired_width(f32::INFINITY),
            );
        }
        let wanted = self.search.to_lowercase();
        let (mut pick, mut remove, mut folder, mut rename) = (None, None, None, None);
        let (mut automatic, mut duplicate) = (None, None);
        let mut renamed = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.songs.is_empty() {
                    ui.weak("No songs yet. Add one, or drop it on the window.");
                }
                for song in &self.songs {
                    let name = song.name(self.style);
                    let about = song.tags.as_ref().map_or_else(String::new, |t| {
                        format!("{} {} {}", t.artist, t.album, t.title)
                    });
                    if !format!("{name} {about}").to_lowercase().contains(&wanted) {
                        continue;
                    }
                    if let Some((dir, title)) = &mut self.renaming {
                        if *dir == song.dir {
                            renamed = rename_field(ui, title);
                            continue;
                        }
                    }
                    let selected = self.open.as_ref().map(|o| &o.song.dir) == Some(&song.dir)
                        || self.loading.as_ref() == Some(&song.dir);
                    let r = ui.add_sized(
                        [ui.available_width(), 24.0],
                        egui::Button::selectable(selected, &name)
                            .truncate()
                            .right_text(RichText::new(song.badge()).weak()),
                    );
                    if r.clicked() && !selected {
                        pick = Some(song.clone());
                    }
                    let r = r.on_hover_text(&name);
                    r.context_menu(|ui| {
                        if ui.button("Rename").clicked() {
                            rename = Some((song.dir.clone(), name.clone()));
                            ui.close();
                        }
                        if song.custom.is_some() && ui.button("Use the automatic name").clicked() {
                            automatic = Some(song.dir.clone());
                            ui.close();
                        }
                        ui.menu_button("Duplicate with", |ui| {
                            for model in Model::ALL {
                                if ui.button(split_label(model)).clicked() {
                                    duplicate = Some((song.clone(), model));
                                    ui.close();
                                }
                            }
                        });
                        if ui.button("Open folder").clicked() {
                            folder = Some(song.dir.clone());
                            ui.close();
                        }
                        if ui.button("Move to Trash").clicked() {
                            remove = Some(song.dir.clone());
                            ui.close();
                        }
                    });
                }
            });
        if let Some((song, model)) = duplicate {
            self.duplicate(&ctx, &song, model);
        }
        if let Some(dir) = automatic {
            self.rename(&dir, None);
        }
        if rename.is_some() {
            self.renaming = rename;
        }
        if let Some(keep) = renamed {
            if let Some((dir, title)) = self.renaming.take() {
                if keep && !title.trim().is_empty() {
                    // Leaving the box untouched must not pin the automatic name.
                    let unchanged = self
                        .songs
                        .iter()
                        .any(|s| s.dir == dir && s.name(self.style) == title.trim());
                    if !unchanged {
                        self.rename(&dir, Some(title.trim()));
                    }
                }
            }
        }
        if let Some(song) = pick {
            self.open_song(&ctx, song);
        }
        if let Some(dir) = folder {
            if let Err(e) = crate::open(&dir) {
                self.status = e;
            }
        }
        if let Some(dir) = remove {
            self.remove(&ctx, &dir);
        }
    }

    /// `None` goes back to the name made from the tags.
    fn rename(&mut self, dir: &std::path::Path, name: Option<&str>) {
        let custom = name.map(str::to_string);
        // The open song holds the newest mixer settings: change that copy.
        let song = match self.open.as_mut().filter(|o| o.song.dir == dir) {
            Some(o) => {
                o.song.custom = custom;
                Some(o.song.clone())
            }
            None => library::read(dir).map(|s| library::Song { custom, ..s }),
        };
        if let Some(Err(e)) = song.map(|s| s.save()) {
            self.status = format!("Could not rename: {e}");
        }
        self.songs = library::list();
    }

    fn remove(&mut self, ctx: &egui::Context, dir: &std::path::Path) {
        let of_song = |w: &Work| w.song.as_deref() == Some(dir);
        self.queue.retain(|w| !of_song(w));
        if self.job.as_ref().is_some_and(|j| of_song(&j.work)) {
            self.cancel(ctx);
        }
        if self.open.as_ref().is_some_and(|o| o.song.dir == dir) {
            self.open = None;
        }
        if let Err(e) = trash::delete(dir) {
            self.status = format!("Could not move it to the Trash: {e}");
        }
        self.songs = library::list();
    }

    fn bottom(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(4.0);
        if let Some(job) = &self.job {
            let waiting = match self.queue.len() {
                0 => String::new(),
                n => format!("  ({n} waiting)"),
            };
            let fraction = job.fraction;
            let left = job.since.and_then(|(at, from)| {
                let done = fraction - from;
                (done > 0.05).then(|| at.elapsed().as_secs_f32() * (1.0 - fraction) / done)
            });
            let left = left.map_or_else(String::new, |s| format!(", about {:.0}s left", s.ceil()));
            let text = format!("{}: {}{left}{waiting}", job.work.name(), job.message);
            let mut cancel = false;
            ui.horizontal(|ui| {
                cancel = ui.button("Cancel").clicked();
                ui.spinner();
                ui.label(text);
            });
            ui.add(egui::ProgressBar::new(fraction).show_percentage());
            if cancel {
                self.cancel(&ctx);
            }
        }
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Settings").clicked() {
                    self.settings_open = !self.settings_open;
                }
                if let Some(v) = self.updater.available().map(|u| u.version.clone()) {
                    if ui.button(format!("Update to {v}")).clicked() {
                        self.settings_open = true;
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(&self.status).truncate());
                });
            });
        });
        ui.add_space(4.0);
    }

    fn song_view(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if self.open.is_none() {
            self.welcome(ui);
            return;
        }
        // Which splits there are, looked at before the song is borrowed for drawing.
        let splits = self.open.as_ref().map(|o| {
            Model::ALL.map(|m| (m, o.song.split_dir(m).is_some(), self.pending(&o.song, m)))
        });
        let Some(open) = &mut self.open else { return };
        let playing = open.mix.playing.load(Relaxed);
        let length = open.track.frames as f64;
        let rate = open.track.rate as f64;
        ui.add_space(6.0);
        header(ui, &open.song, self.style, self.cover.as_ref());
        let (mut switch, mut split) = (None, None);
        let mut reset = false;
        ui.horizontal_wrapped(|ui| {
            ui.weak("Split with:");
            for (model, have, pending) in splits.into_iter().flatten() {
                let label = split_label(model);
                let shown = open.model == model;
                if have {
                    if ui.selectable_label(shown, label).clicked() && !shown {
                        switch = Some(model);
                    }
                } else if pending {
                    ui.add_enabled(
                        false,
                        egui::Button::new(format!("Splitting {label}\u{2026}")),
                    );
                } else if ui
                    .button(format!("+ {label}"))
                    .on_hover_text(match model {
                        Model::Four => "Split this song again into 4 stems (cleaner)",
                        Model::Six => "Split this song again, with guitar and piano on their own",
                        Model::Best => BEST_HINT,
                    })
                    .clicked()
                {
                    split = Some(model);
                }
            }
            if open.strips.iter().any(|s| *s != Strip::default()) {
                ui.separator();
                reset = ui
                    .button("Reset mix")
                    .on_hover_text("All stems on, at normal volume")
                    .clicked();
            }
        });
        ui.add_space(2.0);
        let mut toggle = false;
        let (mut export, mut save) = (false, false);
        ui.horizontal(|ui| {
            toggle = ui
                .add_sized(
                    [70.0, 26.0],
                    egui::Button::new(if playing { "Pause" } else { "Play" }),
                )
                .on_hover_text("Space")
                .clicked();
            if ui.button("To start").on_hover_text("Home").clicked() {
                open.mix.seek(0.0);
            }
            ui.monospace(format!(
                "{} / {}",
                time(open.mix.position() / rate),
                time(length / rate)
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                save = ui
                    .button("Save what I hear\u{2026}")
                    .on_hover_text(
                        "One file with your mute, solo and stem volume settings (not the master)",
                    )
                    .clicked();
                export = ui.button("Export stems\u{2026}").clicked();
            });
        });
        let mut mixed = false;
        // Keys, unless something is being typed.
        if !ctx.egui_wants_keyboard_input() {
            for key in pressed_keys(&ctx) {
                match key {
                    Shortcut::Play => toggle = true,
                    Shortcut::Start => open.mix.seek(0.0),
                    Shortcut::Skip(s) => {
                        open.mix.seek((open.mix.position() + s * rate).min(length))
                    }
                    Shortcut::Stem(i, solo) => {
                        if let Some(strip) = open.strips.get_mut(i) {
                            let on = if solo {
                                &mut strip.solo
                            } else {
                                &mut strip.mute
                            };
                            *on = !*on;
                            mixed = true;
                        }
                    }
                }
            }
        }
        if reset {
            open.strips.fill(Strip::default());
            mixed = true;
        }
        if toggle {
            if !playing && open.mix.position() >= length {
                open.mix.seek(0.0);
            }
            open.mix.playing.store(!playing, Relaxed);
        }
        ui.add_space(4.0);
        let mut master_set = false;
        ui.horizontal(|ui| {
            ui.strong("Master");
            ui.spacing_mut().slider_width = 220.0;
            let r = ui
                .add(egui::Slider::new(&mut self.master, 0.0..=1.5).show_value(false))
                .on_hover_text("Volume of everything you play. Double-click to reset.");
            if r.double_clicked() {
                self.master = 1.0;
            }
            master_set = r.drag_stopped() || r.double_clicked() || (r.changed() && !r.dragged());
            ui.monospace(format!("{:.0}%", self.master * 100.0));
        });
        ui.separator();

        let heard = open.gains();
        let count = open.track.stems.len() as f32;
        let row = ((ui.available_height() - 6.0 * count) / count).clamp(44.0, 110.0);
        let mut seek = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (i, stem) in open.track.stems.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            vec2(150.0, row),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_min_size(vec2(150.0, row));
                                ui.horizontal(|ui| {
                                    ui.strong(capital(&stem.name));
                                    let strip = &mut open.strips[i];
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            mixed |= ui
                                                .toggle_value(&mut strip.solo, " S ")
                                                .on_hover_text(format!(
                                                    "Solo: hear only this (Shift+{})",
                                                    i + 1
                                                ))
                                                .changed();
                                            mixed |= ui
                                                .toggle_value(&mut strip.mute, " M ")
                                                .on_hover_text(format!("Mute ({})", i + 1))
                                                .changed();
                                        },
                                    );
                                });
                                ui.spacing_mut().slider_width = 140.0;
                                let r = ui
                                    .add(
                                        egui::Slider::new(&mut open.strips[i].volume, 0.0..=1.5)
                                            .show_value(false),
                                    )
                                    .on_hover_text("Volume. Double-click to reset.");
                                if r.double_clicked() {
                                    open.strips[i].volume = 1.0;
                                }
                                mixed |= r.drag_stopped()
                                    || r.double_clicked()
                                    || (r.changed() && !r.dragged());
                            },
                        );
                        let (rect, response) = ui.allocate_exact_size(
                            vec2(ui.available_width(), row),
                            Sense::click_and_drag(),
                        );
                        waveform(
                            ui,
                            rect,
                            &stem.peaks,
                            open.mix.position() / length,
                            heard[i] > 0.0,
                        );
                        let response = response.on_hover_ui_at_pointer(|ui| {
                            if let Some(p) = ui.ctx().pointer_latest_pos() {
                                let at = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                                ui.label(time(at as f64 * length / rate));
                            }
                        });
                        if response.clicked() || response.dragged() {
                            if let Some(p) = response.interact_pointer_pos() {
                                seek = Some(
                                    ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64
                                );
                            }
                        }
                    });
                }
            });
        if let Some(at) = seek {
            open.mix.seek(at * length);
        }
        for (i, g) in open.gains().into_iter().enumerate() {
            open.mix.set_gain(i, g * self.master);
        }
        if playing {
            ctx.request_repaint_after(std::time::Duration::from_millis(33));
        }

        if export {
            if let Some(to) = rfd::FileDialog::new()
                .set_title("Folder for the stems")
                .set_directory(self.export_dir.clone().unwrap_or_default())
                .pick_folder()
            {
                self.export_dir = Some(to.clone());
                master_set = true; // saves the settings, which remember the folder
                let (song, model) = (open.song.clone(), open.model);
                let name = library::safe_name(&open.song.name(self.style));
                let (tx, ctx) = (self.tx.clone(), ctx.clone());
                std::thread::spawn(move || {
                    let _ = tx.send(Msg::Saved(export_stems(&song, &name, model, &to)));
                    ctx.request_repaint();
                });
                self.status = "Exporting\u{2026}".into();
            }
        }
        if save {
            let name = format!(
                "{} (mix).wav",
                library::safe_name(&open.song.name(self.style))
            );
            if let Some(to) = rfd::FileDialog::new()
                .add_filter("WAV", &["wav"])
                .set_file_name(name)
                .save_file()
            {
                let (track, tx, ctx) = (open.track.clone(), self.tx.clone(), ctx.clone());
                let gains = open.gains();
                std::thread::spawn(move || {
                    let done = player::save_mix(&track, &gains, &to)
                        .map(|_| format!("Saved {}", to.display()));
                    let _ = tx.send(Msg::Saved(done));
                    ctx.request_repaint();
                });
                self.status = "Saving\u{2026}".into();
            }
        }
        if mixed {
            if let Err(e) = open.keep_mix() {
                self.status = format!("Could not save your mix: {e}");
            }
        }
        let song = (switch.is_some() || split.is_some()).then(|| {
            let resume = Resume {
                seconds: open.mix.position() / rate,
                playing: open.mix.playing.load(Relaxed),
            };
            (open.song.clone(), resume)
        });
        if master_set {
            self.save_prefs();
        }
        if let Some((song, resume)) = song {
            if let Some(model) = switch {
                self.load(&ctx, song, model, resume);
            } else if let Some(model) = split {
                self.split_again(&ctx, &song, model);
            }
        }
    }

    /// The middle of the window when no song is open.
    fn welcome(&mut self, ui: &mut egui::Ui) {
        if self.loading.is_some() {
            ui.centered_and_justified(|ui| ui.weak("Opening\u{2026}"));
            return;
        }
        let mut add = false;
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.32);
            ui.heading("Drop a song here");
            ui.weak("Stemmy splits it into vocals, drums, bass and more.");
            ui.add_space(10.0);
            add = ui
                .add_sized([160.0, 34.0], egui::Button::new("Choose songs\u{2026}"))
                .clicked();
        });
        if add {
            self.choose(&ui.ctx().clone());
        }
    }

    fn choose(&mut self, ctx: &egui::Context) {
        if let Some(files) = rfd::FileDialog::new()
            .add_filter("Audio", &decode::EXTENSIONS)
            .pick_files()
        {
            self.add(ctx, files);
        }
    }

    fn settings(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
        let mut changed = false;
        let mut renamed = false;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                changed = updater::section(ui, &mut self.updater, &mut self.check_on_start);
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Name songs as");
                    egui::ComboBox::from_id_salt("names")
                        .selected_text(self.style.label())
                        .show_ui(ui, |ui| {
                            for style in Style::ALL {
                                renamed |= ui
                                    .selectable_value(&mut self.style, style, style.label())
                                    .changed();
                            }
                        });
                });
                ui.weak(
                    "Used in the list and on exported files. Your original files are not touched.",
                );
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Open the songs folder").clicked() {
                        let _ = std::fs::create_dir_all(library::songs_dir());
                        if let Err(e) = crate::open(&library::songs_dir()) {
                            self.status = e;
                        }
                    }
                });
            });
        self.settings_open = open;
        if changed || renamed {
            self.save_prefs();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        if self.job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.add(&ctx, dropped);
        }
        egui::Panel::bottom("status").show(ui, |ui| self.bottom(ui));
        egui::Panel::left("library")
            .default_size(250.0)
            .size_range(200.0..=420.0)
            .show(ui, |ui| self.library_panel(ui));
        egui::CentralPanel::default().show(ui, |ui| self.song_view(ui));
        self.settings(&ctx);
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let painter =
                ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::NULL));
            let all = ctx.content_rect();
            painter.rect_filled(all, 0.0, Color32::from_black_alpha(160));
            painter.text(
                all.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to split",
                egui::FontId::proportional(28.0),
                Color32::WHITE,
            );
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(job) = &mut self.job {
            let _ = job.child.kill();
            let _ = job.child.wait();
            remove_partial();
            discard(&job.work);
        }
        self.queue.iter().for_each(discard);
    }
}

fn waveform(ui: &egui::Ui, rect: Rect, peaks: &[f32], at: f64, heard: bool) {
    let visuals = ui.visuals();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, visuals.extreme_bg_color);
    let base = if heard {
        visuals.text_color()
    } else {
        visuals.weak_text_color().gamma_multiply(0.4)
    };
    let x_played = rect.left() + rect.width() * at as f32;
    let columns = (rect.width() as usize / 2).max(1);
    for c in 0..columns {
        let from = c * peaks.len() / columns;
        let to = ((c + 1) * peaks.len() / columns)
            .max(from + 1)
            .min(peaks.len());
        let peak = peaks
            .get(from..to)
            .map_or(0.0, |p| p.iter().fold(0.0f32, |a, b| a.max(*b)));
        let x = rect.left() + c as f32 * 2.0 + 1.0;
        let half = (peak * rect.height() * 0.47).max(0.5);
        let color = if x <= x_played {
            base
        } else {
            base.gamma_multiply(0.75)
        };
        painter.line_segment(
            [
                pos2(x, rect.center().y - half),
                pos2(x, rect.center().y + half),
            ],
            Stroke::new(1.0, color),
        );
    }
    painter.vline(
        x_played,
        rect.y_range(),
        Stroke::new(1.5, visuals.strong_text_color()),
    );
}

const BEST_HINT: &str = "BS-RoFormer: 6 stems with better separation, especially bass. \
Takes a few minutes per song, and downloads 340 MB the first time.";

/// The box a song is renamed in. `Some(true)`: keep the new name (Enter or a click elsewhere),
/// `Some(false)`: Escape, `None`: still typing.
fn rename_field(ui: &mut egui::Ui, title: &mut String) -> Option<bool> {
    let r = ui.add(egui::TextEdit::singleline(title).desired_width(f32::INFINITY));
    if r.lost_focus() {
        return Some(!ui.input(|i| i.key_pressed(egui::Key::Escape)));
    }
    r.request_focus();
    None
}

fn engine_name(model: Model) -> &'static str {
    match model {
        Model::Four | Model::Six => "Demucs",
        Model::Best => "BS-RoFormer",
    }
}

fn split_label(model: Model) -> String {
    let count = library::names(model).len();
    format!("{} \u{b7} {count} stems", engine_name(model))
}

/// Removes a duplicate whose split never finished.
fn discard(work: &Work) {
    if let (true, Some(dir)) = (work.copy, &work.song) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn load_cover(ctx: &egui::Context, dir: &std::path::Path) -> Option<egui::TextureHandle> {
    let picture = image::open(dir.join("cover.jpg")).ok()?.to_rgba8();
    let size = [picture.width() as usize, picture.height() as usize];
    let image = egui::ColorImage::from_rgba_unmultiplied(size, &picture);
    Some(ctx.load_texture("cover", image, egui::TextureOptions::LINEAR))
}

/// Cover, title and who it is by. A file without tags shows just its name.
fn header(
    ui: &mut egui::Ui,
    song: &library::Song,
    style: Style,
    cover: Option<&egui::TextureHandle>,
) {
    let tags = song.tags.clone().unwrap_or_default();
    // With a title tag, the title is the heading and the rest goes underneath.
    let title = match &song.custom {
        None if !tags.title.is_empty() && style != Style::FileName => tags.title.clone(),
        _ => song.name(style),
    };
    let about: Vec<&str> = [&tags.artist, &tags.album, &tags.year]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .collect();
    ui.horizontal(|ui| {
        if let Some(cover) = cover {
            ui.add(
                egui::Image::from_texture(cover)
                    .fit_to_exact_size(vec2(64.0, 64.0))
                    .corner_radius(6.0),
            );
            ui.add_space(4.0);
        }
        ui.vertical(|ui| {
            if cover.is_some() {
                ui.add_space(10.0);
            }
            ui.add(egui::Label::new(RichText::new(title).heading().strong()).truncate());
            if !about.is_empty() {
                ui.add(egui::Label::new(about.join("  \u{b7}  ")).truncate());
            }
        });
    });
}

enum Shortcut {
    Play,
    Start,
    Skip(f64),
    /// Stem number, and whether it is solo (else mute).
    Stem(usize, bool),
}

/// Takes this frame's shortcut keys. Digits are read by their place on the keyboard, so Shift+1 works.
fn pressed_keys(ctx: &egui::Context) -> Vec<Shortcut> {
    use egui::Key;
    let digits = [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
    ];
    let mut found = Vec::new();
    ctx.input_mut(|i| {
        i.events.retain(|event| {
            let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } = event
            else {
                return true;
            };
            if modifiers.ctrl || modifiers.alt || modifiers.command {
                return true;
            }
            let shortcut = match key {
                Key::Space => Shortcut::Play,
                Key::Home => Shortcut::Start,
                Key::ArrowLeft => Shortcut::Skip(-5.0),
                Key::ArrowRight => Shortcut::Skip(5.0),
                _ => match digits
                    .iter()
                    .position(|d| *d == physical_key.unwrap_or(*key))
                {
                    Some(n) => Shortcut::Stem(n, modifiers.shift),
                    None => return true,
                },
            };
            found.push(shortcut);
            false
        });
    });
    found
}

fn export_stems(
    song: &library::Song,
    name: &str,
    model: Model,
    to: &std::path::Path,
) -> Result<String, String> {
    let from = song.split_dir(model).ok_or("the stems are gone")?;
    let folder = to.join(format!("{name} stems ({})", model.id()));
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    for stem in library::names(model) {
        let file = format!("{stem}.wav");
        std::fs::copy(from.join(&file), folder.join(format!("{name} - {file}")))
            .map_err(|e| e.to_string())?;
    }
    Ok(format!("Exported to {}", folder.display()))
}

/// Half-written songs left by a cancelled or failed split.
fn remove_partial() {
    let list = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
    for song in list(library::songs_dir()) {
        // A new song being written, or a new split inside an existing one.
        let inside = list(song.path()).map(|e| e.path()).filter(|p| p.is_dir());
        for path in inside.chain([song.path()]) {
            if path.extension().is_some_and(|x| x == "part") {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }
}

fn name_of(p: &std::path::Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

fn time(seconds: f64) -> String {
    let s = seconds as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_keys_are_read() {
        use egui::{Event, Key, Modifiers};
        let press = |key, physical, modifiers| Event::Key {
            key,
            physical_key: Some(physical),
            pressed: true,
            repeat: false,
            modifiers,
        };
        let input = egui::RawInput {
            events: vec![
                press(Key::Space, Key::Space, Modifiers::NONE),
                press(Key::Num2, Key::Num2, Modifiers::NONE),
                // Shift+1 types "!" but is still the 1 key.
                press(Key::Exclamationmark, Key::Num1, Modifiers::SHIFT),
                press(Key::Num3, Key::Num3, Modifiers::CTRL),
            ],
            ..Default::default()
        };
        let mut found = Vec::new();
        let mut out = egui::Context::default().run_ui(input, |ui| found = pressed_keys(ui.ctx()));
        // egui insists that textures are taken care of.
        out.textures_delta.clear();
        assert!(matches!(
            found[..],
            [
                Shortcut::Play,
                Shortcut::Stem(1, false),
                Shortcut::Stem(0, true)
            ]
        ));
    }

    #[test]
    fn renaming_takes_enter_and_drops_escape() {
        use egui::{Event, Key, Modifiers};
        for (end, keep) in [(Key::Enter, true), (Key::Escape, false)] {
            let ctx = egui::Context::default();
            let mut title = "Old".to_string();
            let mut frame = |events: Vec<Event>| {
                let mut result = None;
                let input = egui::RawInput {
                    events,
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| result = rename_field(ui, &mut title));
                out.textures_delta.clear();
                result
            };
            assert_eq!(frame(vec![]), None, "it takes focus and waits");
            assert_eq!(frame(vec![]), None);
            assert_eq!(frame(vec![Event::Text("er".into())]), None);
            let press = Event::Key {
                key: end,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            assert_eq!(frame(vec![press]), Some(keep));
            assert!(title.contains("er") && title.contains("Old"), "{title}");
        }
    }
}
