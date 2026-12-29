//! Artist, title, album and cover art, as written inside an audio file.

use serde::{Deserialize, Serialize};
use std::path::Path;
use symphonia::core::{
    formats::FormatOptions,
    io::MediaSourceStream,
    meta::{MetadataOptions, MetadataRevision, StandardTagKey},
    probe::Hint,
};

/// Empty strings mean the file does not say.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Tags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub year: String,
}

/// How songs are named in the list and on exported files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Style {
    #[default]
    ArtistTitle,
    Title,
    TitleArtist,
    ArtistAlbumTitle,
    FileName,
}

impl Style {
    pub const ALL: [Style; 5] = [
        Style::ArtistTitle,
        Style::Title,
        Style::TitleArtist,
        Style::ArtistAlbumTitle,
        Style::FileName,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Style::ArtistTitle => "Artist - Title",
            Style::Title => "Title",
            Style::TitleArtist => "Title - Artist",
            Style::ArtistAlbumTitle => "Artist - Album - Title",
            Style::FileName => "File name",
        }
    }

    pub fn from_label(s: &str) -> Option<Style> {
        Style::ALL.into_iter().find(|x| x.label() == s)
    }

    /// Parts the file does not have are left out; with no title tag, the file's name is used.
    pub fn name(self, tags: &Tags, file_name: &str) -> String {
        if tags.title.is_empty() || self == Style::FileName {
            return file_name.into();
        }
        let (artist, album, title) = (&tags.artist, &tags.album, &tags.title);
        let parts: &[&String] = match self {
            Style::ArtistTitle => &[artist, title],
            Style::TitleArtist => &[title, artist],
            Style::ArtistAlbumTitle => &[artist, album, title],
            _ => &[title],
        };
        parts
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(" - ")
    }
}

fn take(rev: &MetadataRevision, tags: &mut Tags, cover: &mut Option<Vec<u8>>) {
    for tag in rev.tags() {
        let value = tag.value.to_string().trim().to_string();
        let slot = match tag.std_key {
            Some(StandardTagKey::TrackTitle) => &mut tags.title,
            Some(StandardTagKey::Artist) => &mut tags.artist,
            Some(StandardTagKey::AlbumArtist) if tags.artist.is_empty() => &mut tags.artist,
            Some(StandardTagKey::Album) => &mut tags.album,
            Some(StandardTagKey::Date | StandardTagKey::ReleaseDate) => {
                if let Some(year) = value.get(..4).filter(|y| y.parse::<u16>().is_ok()) {
                    tags.year = year.into();
                }
                continue;
            }
            _ => continue,
        };
        if !value.is_empty() {
            *slot = value;
        }
    }
    if cover.is_none() {
        *cover = rev.visuals().first().map(|v| v.data.to_vec());
    }
}

/// What the file says about itself. A file that cannot be read says nothing.
pub fn read(path: &Path) -> (Tags, Option<Vec<u8>>) {
    let (mut tags, mut cover) = (Tags::default(), None);
    let Ok(file) = std::fs::File::open(path) else {
        return (tags, cover);
    };
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let Ok(mut probed) = symphonia::default::get_probe().format(
        &hint,
        stream,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) else {
        return (tags, cover);
    };
    // Tags before the audio (MP3) and tags inside the container (FLAC, M4A, OGG).
    if let Some(rev) = probed.metadata.get().as_ref().and_then(|m| m.current()) {
        take(rev, &mut tags, &mut cover);
    }
    if let Some(rev) = probed.format.metadata().current() {
        take(rev, &mut tags, &mut cover);
    }
    (tags, cover)
}

/// Writes `cover.jpg` into a song's folder: the picture in the file, else one lying beside it.
pub fn save_cover(embedded: Option<Vec<u8>>, original: Option<&Path>, song_dir: &Path) {
    let beside = || {
        let dir = original?.parent()?;
        ["cover", "folder", "front", "Cover", "Folder", "Front"]
            .iter()
            .flat_map(|n| ["jpg", "jpeg", "png"].map(|e| dir.join(format!("{n}.{e}"))))
            .find_map(|p| std::fs::read(p).ok())
    };
    let Some(picture) = embedded
        .or_else(beside)
        .and_then(|b| image::load_from_memory(&b).ok())
    else {
        return;
    };
    let small = picture.thumbnail(256, 256).to_rgb8();
    let _ = small.save(song_dir.join("cover.jpg"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_style() {
        let mut tags = Tags {
            title: "Song".into(),
            artist: "Band".into(),
            album: "Record".into(),
            year: "2000".into(),
        };
        assert_eq!(Style::ArtistTitle.name(&tags, "01"), "Band - Song");
        assert_eq!(
            Style::ArtistAlbumTitle.name(&tags, "01"),
            "Band - Record - Song"
        );
        assert_eq!(Style::FileName.name(&tags, "01"), "01");
        tags.artist.clear();
        assert_eq!(Style::TitleArtist.name(&tags, "01"), "Song");
        tags.title.clear();
        assert_eq!(Style::ArtistTitle.name(&tags, "01"), "01");
    }
}
