//! Separation runs in a child process of this same program: GPU memory is returned when it ends,
//! a driver crash cannot take the window down, and Cancel is just a kill.
//!
//! The child prints one line per event: `msg <text>`, `progress <done> <total>`, `done <folder>`,
//! `error <text>`.

use crate::{
    decode, library, models,
    models::Model,
    roformer::{self, Roformer},
    tags,
};
use demucs_onnx::{audio, resample::resample, Device, Separator, SeparatorOptions};
use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

fn say(line: String) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Both models work at this rate, in stereo.
const RATE: u32 = 44_100;

enum Engine {
    Demucs(Box<Separator>),
    Roformer(Box<Roformer>),
}

impl Engine {
    fn new(model: Model, graph: &Path, cpu: bool) -> Result<Engine, String> {
        if model == Model::Best {
            return Ok(Engine::Roformer(Box::new(Roformer::new(graph, cpu)?)));
        }
        let mut options = SeparatorOptions::default();
        options.session.device = if cpu { Device::Cpu } else { Device::Auto };
        options.batch = 1;
        let separator = Separator::new(graph, options).map_err(|e| e.to_string())?;
        Ok(Engine::Demucs(Box::new(separator)))
    }

    fn device(&self) -> Device {
        match self {
            Engine::Demucs(s) => s.device(),
            Engine::Roformer(r) => r.device,
        }
    }

    fn sources(&self) -> Vec<String> {
        match self {
            Engine::Demucs(s) => s.config().sources.clone(),
            Engine::Roformer(_) => roformer::SOURCES.map(String::from).to_vec(),
        }
    }
}

/// Splits `input` into a new song folder, or as another split of the song in `into`.
/// Returns the song's folder.
pub fn split(
    input: &Path,
    into: Option<&Path>,
    model: Model,
    cpu: bool,
) -> Result<PathBuf, String> {
    let mut last = 0;
    let graph = models::ensure(model, &mut |done, total| {
        let percent = done * 100 / total.max(1);
        if percent != last {
            last = percent;
            say(format!(
                "msg Downloading the model (first time only): {percent}%"
            ));
        }
    })?;
    say("msg Reading the song".into());
    let decoded = decode::decode(input)?;
    say("msg Starting the model".into());
    // The network takes a moment to load, then either kind is written the same way.
    let mut engine = Engine::new(model, &graph, cpu)?;
    let song = audio::remix(resample(decoded, RATE), 2);
    say(format!(
        "msg Splitting on the {}",
        if engine.device() == Device::Cpu {
            "processor (slower)"
        } else {
            "graphics card"
        }
    ));
    // Everything is written into a ".part" folder and renamed when complete.
    let (dir, part, stems) = match into {
        Some(dir) => {
            let part = library::part_of(&dir.join(model.id()));
            (dir.to_path_buf(), part.clone(), part)
        }
        None => {
            let title = input.file_stem().and_then(|s| s.to_str()).unwrap_or("song");
            let dir = library::free_dir(title);
            let part = library::part_of(&dir);
            let stems = part.join(model.id());
            (dir, part, stems)
        }
    };
    let _ = std::fs::remove_dir_all(&part);
    std::fs::create_dir_all(&stems).map_err(|e| e.to_string())?;
    let sources = engine.sources();
    let mut writer =
        audio::StemWriter::create(&stems, &sources, RATE, 2, audio::OutputFormat::Int16)
            .map_err(|e| e.to_string())?;
    let progress = |done, total| say(format!("progress {done} {total}"));
    match &mut engine {
        Engine::Demucs(separator) => separator
            .separate(
                &song.samples,
                song.frames,
                |_, count, block| writer.write(block, count),
                progress,
            )
            .map_err(|e| e.to_string())?,
        Engine::Roformer(roformer) => {
            let block = roformer.separate(&song.samples, song.frames, progress)?;
            writer
                .write(&block, song.frames)
                .map_err(|e| e.to_string())?;
        }
    }
    writer.finish().map_err(|e| e.to_string())?;
    if into.is_none() {
        // Kept so the song can be split again even if the original is moved.
        let mut name = std::ffi::OsString::from("source");
        if let Some(ext) = input.extension() {
            name.push(".");
            name.push(ext);
        }
        std::fs::copy(input, part.join(name)).map_err(|e| e.to_string())?;
        let (tags, cover) = tags::read(input);
        tags::save_cover(cover, Some(input), &part);
        let song = library::Song {
            tags: Some(tags),
            // Numbered like the folder, so two songs of one name can be told apart.
            title: dir
                .file_name()
                .map_or_else(|| "song".into(), |n| n.to_string_lossy().into_owned()),
            added: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            dir: part.clone(),
            ..Default::default()
        };
        song.save()?;
        std::fs::rename(&part, &dir).map_err(|e| e.to_string())?;
    } else {
        let to = dir.join(model.id());
        let _ = std::fs::remove_dir_all(&to);
        std::fs::rename(&part, &to).map_err(|e| e.to_string())?;
    }
    Ok(dir)
}

/// `stemmy --worker <4|6> <gpu|cpu> <file> [song folder]`. Never returns.
pub fn child_main(args: &[std::ffi::OsString]) -> ! {
    let model = args
        .first()
        .and_then(|a| a.to_str())
        .and_then(Model::from_id);
    let (Some(model), Some(device), Some(file)) = (model, args.get(1), args.get(2)) else {
        exit_now(2);
    };
    let into = args.get(3).map(Path::new);
    match split(Path::new(file), into, model, device == "cpu") {
        Ok(dir) => {
            say(format!("done {}", dir.display()));
            exit_now(0)
        }
        Err(e) => {
            say(format!("error {}", e.replace('\n', " ")));
            exit_now(1)
        }
    }
}

/// The WebGPU library crashes in its own exit handlers: leave without running them.
pub fn exit_now(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    #[cfg(unix)]
    unsafe {
        libc::_exit(code)
    }
    #[cfg(not(unix))]
    std::process::exit(code)
}

pub enum Event {
    Message(String),
    Progress(usize, usize),
    Done(PathBuf),
    Failed(String),
}

pub fn parse_line(line: &str) -> Option<Event> {
    let (kind, rest) = line.split_once(' ')?;
    match kind {
        "msg" => Some(Event::Message(rest.into())),
        "progress" => {
            let (a, b) = rest.split_once(' ')?;
            Some(Event::Progress(a.parse().ok()?, b.parse().ok()?))
        }
        "done" => Some(Event::Done(rest.into())),
        "error" => Some(Event::Failed(rest.into())),
        _ => None,
    }
}

pub fn spawn(
    file: &Path,
    into: Option<&Path>,
    model: Model,
    cpu: bool,
    mut on_event: impl FnMut(Event) + Send + 'static,
) -> std::io::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["--worker", model.id(), if cpu { "cpu" } else { "gpu" }])
        .arg(file)
        .args(into)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn()?;
    let out = child.stdout.take().expect("piped");
    std::thread::spawn(move || {
        let mut finished = false;
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(event) = parse_line(&line) {
                finished |= matches!(event, Event::Done(_) | Event::Failed(_));
                on_event(event);
            }
        }
        if !finished {
            on_event(Event::Failed("the splitter stopped unexpectedly".into()));
        }
    });
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_parsed() {
        assert!(matches!(
            parse_line("progress 3 31"),
            Some(Event::Progress(3, 31))
        ));
        assert!(
            matches!(parse_line("done /a b/c"), Some(Event::Done(p)) if p == Path::new("/a b/c"))
        );
        assert!(parse_line("noise").is_none());
    }
}
