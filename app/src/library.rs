//! Split songs, one folder each.

use crate::{
    models::Model,
    tags::{self, Style, Tags},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("STEMMY_DATA_DIR") {
        return d.into();
    }
    directories::ProjectDirs::from("", "", "stemmy")
        .map(|p| p.data_dir().to_path_buf())
        .unwrap_or_else(|| "stemmy-data".into())
}

pub fn songs_dir() -> PathBuf {
    data_dir().join("songs")
}

/// A song's folder holds `song.json`, a copy of the audio (`source.<ext>`) and one folder of stems
/// per split (`4/`, `6/`). Songs from 0.1.x have their one split in the folder itself, and no copy.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Song {
    pub title: String,
    /// The stems lying in the folder itself (0.1.x songs), else empty.
    #[serde(default)]
    pub stems: Vec<String>,
    /// Seconds since 1970, newest first in the list.
    pub added: u64,
    /// How each split was last set, by stem name ("4" and "6" kept apart).
    #[serde(default)]
    pub mixes: BTreeMap<String, BTreeMap<String, Strip>>,
    /// What the audio file says; `None` until it has been looked at.
    #[serde(default)]
    pub tags: Option<Tags>,
    /// A name typed by hand. It wins over every naming style.
    #[serde(default)]
    pub custom: Option<String>,
    #[serde(skip)]
    pub dir: PathBuf,
}

/// One stem's controls.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Strip {
    pub volume: f32,
    pub mute: bool,
    pub solo: bool,
}

impl Default for Strip {
    fn default() -> Self {
        Strip {
            volume: 1.0,
            mute: false,
            solo: false,
        }
    }
}

pub const FOUR: [&str; 4] = ["vocals", "drums", "bass", "other"];
pub const SIX: [&str; 6] = ["vocals", "drums", "bass", "guitar", "piano", "other"];

pub fn names(model: Model) -> &'static [&'static str] {
    match model {
        Model::Four => &FOUR,
        Model::Six | Model::Best => &SIX,
    }
}

impl Song {
    /// The name shown and used for exports.
    pub fn name(&self, style: Style) -> String {
        match (&self.custom, &self.tags) {
            (Some(name), _) => name.clone(),
            (None, Some(tags)) => style.name(tags, &self.title),
            (None, None) => self.title.clone(),
        }
    }

    /// Reads the tags and cover of a song from an earlier version, from its kept audio.
    pub fn read_tags(&mut self) -> bool {
        let Some(source) = self.tags.is_none().then(|| self.source()).flatten() else {
            return false;
        };
        let (tags, cover) = tags::read(&source);
        tags::save_cover(cover, None, &self.dir);
        self.tags = Some(tags);
        true
    }

    /// Where the stems of this split are, if the song has been split that way.
    pub fn split_dir(&self, model: Model) -> Option<PathBuf> {
        let sub = self.dir.join(model.id());
        if names(model)
            .iter()
            .all(|n| sub.join(format!("{n}.wav")).is_file())
        {
            return Some(sub);
        }
        (model != Model::Best && self.stems.len() == names(model).len()).then(|| self.dir.clone())
    }

    pub fn source(&self) -> Option<PathBuf> {
        std::fs::read_dir(&self.dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_file() && p.file_stem().is_some_and(|s| s == "source"))
    }

    /// What to split again from: the kept audio, or (0.1.x songs) the folder, whose stems are added up.
    pub fn resplit_input(&self) -> PathBuf {
        self.source().unwrap_or_else(|| self.dir.clone())
    }

    /// e.g. "4 · 6"
    pub fn badge(&self) -> String {
        Model::ALL
            .into_iter()
            .filter(|m| self.split_dir(*m).is_some())
            .map(|m| if m == Model::Best { "Best" } else { m.id() })
            .collect::<Vec<_>>()
            .join(" \u{b7} ")
    }

    pub fn save(&self) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let part = self.dir.join("song.json.part");
        std::fs::write(&part, json)
            .and_then(|_| std::fs::rename(&part, self.dir.join("song.json")))
            .map_err(|e| e.to_string())
    }
}

/// A new song folder with this one's audio, cover and tags, and no split yet (so not listed yet).
pub fn copy_of(song: &Song, name: String) -> Result<PathBuf, String> {
    let dir = free_dir(&name);
    copy_into(song, name, &dir)?;
    Ok(dir)
}

fn copy_into(song: &Song, name: String, dir: &Path) -> Result<(), String> {
    let make = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        for file in [song.source(), Some(song.dir.join("cover.jpg"))] {
            let Some(file) = file.filter(|f| f.is_file()) else {
                continue;
            };
            if let Some(n) = file.file_name() {
                std::fs::copy(&file, dir.join(n))?;
            }
        }
        Ok(())
    };
    make().map_err(|e| e.to_string())?;
    Song {
        stems: Vec::new(),
        mixes: BTreeMap::new(),
        custom: Some(name),
        added: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        dir: dir.to_path_buf(),
        ..song.clone()
    }
    .save()
}

/// The song that was made from this very file, if any.
pub fn find_same<'a>(songs: &'a [Song], file: &Path) -> Option<&'a Song> {
    let size = std::fs::metadata(file).ok()?.len();
    songs.iter().find(|s| {
        s.source().is_some_and(|copy| {
            std::fs::metadata(&copy).is_ok_and(|m| m.len() == size)
                && same_bytes(&copy, file).unwrap_or(false)
        })
    })
}

fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    let open = |p| std::fs::File::open(p).map(BufReader::new);
    let (mut a, mut b) = (open(a)?, open(b)?);
    loop {
        let x = a.fill_buf()?;
        let y = b.fill_buf()?;
        if x.is_empty() || y.is_empty() {
            return Ok(x.is_empty() && y.is_empty());
        }
        let n = x.len().min(y.len());
        if x[..n] != y[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

pub fn list() -> Vec<Song> {
    let mut songs: Vec<Song> = std::fs::read_dir(songs_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| read(&e.path()))
        // A duplicate still being split has nothing to show.
        .filter(|s| !s.badge().is_empty())
        .collect();
    songs.sort_by(|a, b| b.added.cmp(&a.added).then_with(|| a.title.cmp(&b.title)));
    songs
}

pub fn read(dir: &Path) -> Option<Song> {
    // A folder still being written ends in ".part".
    if dir.extension().is_some_and(|e| e == "part") {
        return None;
    }
    let mut song: Song =
        serde_json::from_slice(&std::fs::read(dir.join("song.json")).ok()?).ok()?;
    song.dir = dir.to_path_buf();
    // 0.2.0 renamed by changing the title; the folder still has the file's name.
    let folder = dir.file_name().map(|n| n.to_string_lossy().into_owned());
    if let Some(folder) = folder.filter(|f| song.custom.is_none() && *f != safe_name(&song.title)) {
        song.custom = Some(std::mem::replace(&mut song.title, folder));
    }
    Some(song)
}

/// A title made safe as a file name on Linux and Windows.
pub fn safe_name(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(60)
        .collect();
    match clean.trim() {
        "" => "song".into(),
        name => name.into(),
    }
}

/// A folder name that is free, safe on Linux and Windows, and readable.
pub fn free_dir(title: &str) -> PathBuf {
    let clean = safe_name(title);
    let root = songs_dir();
    (1..)
        .map(|n| match n {
            1 => root.join(&clean),
            n => root.join(format!("{clean} ({n})")),
        })
        .find(|p| !p.exists() && !part_of(p).exists())
        .expect("endless iterator")
}

pub fn part_of(dir: &Path) -> PathBuf {
    let mut name = dir.as_os_str().to_os_string();
    name.push(".part");
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_are_safe() {
        let d = free_dir("AC/DC: T.N.T?");
        assert_eq!(d.parent(), Some(songs_dir().as_path()));
        assert_eq!(d.file_name().unwrap(), "AC_DC_ T_N_T_");
        assert_eq!(free_dir("../..").parent(), Some(songs_dir().as_path()));
    }

    #[test]
    fn splits_old_and_new_are_found() {
        let dir = std::env::temp_dir().join(format!("stemmy-lib-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("6")).unwrap();
        // A 0.1.x song: four stems in the folder, then a new six-stem split beside them.
        std::fs::write(
            dir.join("song.json"),
            r#"{"title":"t","stems":["drums","bass","other","vocals"],"added":1}"#,
        )
        .unwrap();
        let song = read(&dir).unwrap();
        assert_eq!(song.split_dir(Model::Four), Some(dir.clone()));
        assert_eq!(song.split_dir(Model::Six), None);
        assert_eq!(song.resplit_input(), dir);
        for n in SIX {
            std::fs::write(dir.join("6").join(format!("{n}.wav")), b"x").unwrap();
        }
        assert_eq!(song.badge(), "4 \u{b7} 6");
        std::fs::write(dir.join("source.mp3"), b"the audio").unwrap();
        assert_eq!(song.resplit_input(), dir.join("source.mp3"));
        let other = dir.join("copy.mp3");
        std::fs::write(&other, b"the audio").unwrap();
        let songs = [song];
        assert!(find_same(&songs, &other).is_some());
        std::fs::write(&other, b"the audiX").unwrap();
        assert!(find_same(&songs, &other).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copy_takes_the_audio_but_not_the_mix() {
        let from = std::env::temp_dir().join(format!("stemmy-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&from);
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("source.mp3"), b"audio").unwrap();
        let mut song = Song {
            title: "t".into(),
            dir: from.clone(),
            ..Default::default()
        };
        song.mixes.insert("4".into(), Default::default());
        let dir = from.join("copy");
        copy_into(&song, "t (Demucs)".into(), &dir).unwrap();
        let copy = read(&dir).unwrap();
        assert_eq!(copy.custom.as_deref(), Some("t (Demucs)"));
        assert!(copy.mixes.is_empty() && copy.source().is_some());
        assert!(copy.badge().is_empty(), "not listed until it has a split");
        let _ = std::fs::remove_dir_all(&from);
    }
}
