//! Wayland takes a window's icon from the menu entry named like the window's app id, not from the program.
//! So the app id is the name of whatever entry starts this AppImage (Gear Lever calls it
//! `stemmy.appimage_0`); without one, a hidden `stemmy` entry and its icon are written.

use std::path::{Path, PathBuf};

const ID: &str = "stemmy";
/// First line of the entry we write, so someone else's file is never overwritten.
const MARK: &str = "# Written by Stemmy for its window icon.";

pub fn app_id() -> String {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")));
    match (cfg!(target_os = "linux"), std::env::var("APPIMAGE"), data) {
        (true, Ok(image), Some(data)) if !image.is_empty() => {
            resolve(&data, &image).unwrap_or_else(|| ID.into())
        }
        _ => ID.into(),
    }
}

fn resolve(data: &Path, image: &str) -> Option<String> {
    let apps = data.join("applications");
    let ours = apps.join(format!("{ID}.desktop"));
    let found = std::fs::read_dir(&apps)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "desktop"))
        .find(|p| {
            std::fs::read_to_string(p).is_ok_and(|t| !t.starts_with(MARK) && starts(&t, image))
        });
    if let Some(entry) = found {
        // A leftover of ours would only be a second, stale entry.
        if std::fs::read_to_string(&ours).is_ok_and(|t| t.starts_with(MARK)) {
            let _ = std::fs::remove_file(&ours);
        }
        return entry.file_stem()?.to_str().map(str::to_string);
    }
    if std::fs::read_to_string(&ours).is_ok_and(|t| !t.starts_with(MARK)) {
        return None; // hand-made: leave it
    }
    let icons = data.join("icons/hicolor/256x256/apps");
    std::fs::create_dir_all(&icons).ok()?;
    std::fs::create_dir_all(&apps).ok()?;
    let png = include_bytes!("../../assets/icon/stemmy-256.png");
    std::fs::write(icons.join(format!("{ID}.png")), png).ok()?;
    std::fs::write(
        ours,
        format!(
            "{MARK}\n[Desktop Entry]\nType=Application\nName=Stemmy\nExec=\"{image}\" %F\nIcon={ID}\n\
             NoDisplay=true\nStartupWMClass={ID}\n"
        ),
    )
    .ok()?;
    None
}

/// Whether a menu entry's Exec line runs this file.
fn starts(entry: &str, image: &str) -> bool {
    entry.lines().any(|line| {
        line.strip_prefix("Exec=").is_some_and(|exec| {
            exec.match_indices(image).any(|(at, _)| {
                // The whole path, not the front of a longer one.
                exec[at + image.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c == ' ' || c == '"')
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_entry_that_starts_us_or_writes_one() {
        let data = std::env::temp_dir().join(format!("stemmy-desktop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let image = "/a/stemmy.appimage";
        assert_eq!(resolve(&data, image), None);
        let ours = data.join("applications/stemmy.desktop");
        assert!(std::fs::read_to_string(&ours).unwrap().contains(image));
        std::fs::write(
            data.join("applications/other.desktop"),
            "Exec=/a/stemmy.appimage.old\n",
        )
        .unwrap();
        assert_eq!(resolve(&data, image), None, "a longer path is another file");
        std::fs::write(
            data.join("applications/stemmy.appimage_0.desktop"),
            "Exec=env X=1 /a/stemmy.appimage %F\n",
        )
        .unwrap();
        assert_eq!(resolve(&data, image).as_deref(), Some("stemmy.appimage_0"));
        assert!(!ours.exists(), "our hidden entry is removed");
        let _ = std::fs::remove_dir_all(&data);
    }
}
