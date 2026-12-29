//! Stemmy updating itself. The public repo's releases hold the builds and a `latest.json` feed; a download is
//! installed only if it matches the SHA-256 the feed gives (there is no signing key).
//! Linux: the AppImage is replaced in one rename. Windows: the zip is unpacked over the program folder, the
//! running files renamed to `.old` first (Windows allows renaming a running program, not overwriting it).

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fmt,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const FEED_URL: &str =
    "https://github.com/shrimptec/stemmy/releases/latest/download/latest.json";
pub const ASSET_PREFIX: &str = "https://github.com/shrimptec/stemmy/releases/download/";
/// The feed lists one build per platform. Only Linux (the AppImage) can replace itself; the others are
/// told a new version exists and where to download it.
pub const PLATFORM: &str = if cfg!(windows) {
    "windows-x86_64"
} else if cfg!(target_os = "linux") {
    "linux-x86_64"
} else {
    "macos"
};
/// Where every build can be downloaded by hand.
pub const RELEASES_PAGE: &str = "https://github.com/shrimptec/stemmy/releases/latest";

const MAX_FEED_BYTES: u64 = 256 * 1024;
const MAX_IMAGE_BYTES: u64 = 300 * 1024 * 1024;
const MIN_IMAGE_BYTES: usize = 1024 * 1024;
const NOTES_LIMIT: usize = 4000;

/// A failure with a reason fit to show the user as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateError(pub String);

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn fail<T>(m: impl Into<String>) -> Result<T, UpdateError> {
    Err(UpdateError(m.into()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    pub notes: String,
    pub url: String,
    pub sha256: String,
}

/// How a download can fail, so a 404 on the feed (nothing published yet) is not an error.
#[derive(Debug)]
pub enum FetchError {
    Status(u16),
    Other(String),
}

/// Gets `url`, giving up on anything bigger than `limit` bytes.
pub type Fetch<'a> = &'a dyn Fn(&str, u64) -> Result<Vec<u8>, FetchError>;

/// Where things are and what is running. `Config::default()` is production; tests build their own.
#[derive(Clone)]
pub struct Config {
    pub feed_url: String,
    pub asset_prefix: String,
    pub platform: String,
    pub current: String,
    /// `$APPIMAGE` as the process saw it.
    pub appimage: Option<String>,
    pub min_image_bytes: usize,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            feed_url: FEED_URL.into(),
            asset_prefix: ASSET_PREFIX.into(),
            platform: PLATFORM.into(),
            current: VERSION.into(),
            appimage: std::env::var("APPIMAGE").ok().filter(|s| !s.is_empty()),
            min_image_bytes: MIN_IMAGE_BYTES,
        }
    }
}

// ---------------------------------------------------------------- versions

fn version_tuple(text: &str) -> Vec<u64> {
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// `candidate` strictly newer than `current`, number by number.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    version_tuple(candidate) > version_tuple(current)
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---------------------------------------------------------------- the feed

fn plain_file_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A strictly checked `latest.json`; anything off is an error.
/// `Ok(None)`: a valid feed, but this release has no build for this platform (a Linux-only release
/// is not offered to Windows).
pub fn parse_feed(raw: &[u8], cfg: &Config) -> Result<Option<Update>, UpdateError> {
    let unreadable = || UpdateError("the update feed is not readable".into());
    let feed: Value = serde_json::from_slice(raw).map_err(|_| unreadable())?;
    let feed = feed.as_object().ok_or_else(unreadable)?;
    let version = match feed.get("version").and_then(Value::as_str) {
        Some(v)
            if v.split('.').count() == 3
                && v.split('.')
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) =>
        {
            v
        }
        _ => return fail("the update feed has no valid version"),
    };
    let entry = feed
        .get("platforms")
        .and_then(Value::as_object)
        .and_then(|p| p.get(&cfg.platform))
        .and_then(Value::as_object);
    let Some(entry) = entry else {
        return Ok(None);
    };
    let (Some(url), Some(digest)) = (
        entry.get("url").and_then(Value::as_str),
        entry.get("sha256").and_then(Value::as_str),
    ) else {
        return fail("the update feed entry is incomplete");
    };
    let expected = format!("{}v{}/", cfg.asset_prefix, version);
    match url.strip_prefix(&expected) {
        Some(file) if plain_file_name(file) => {}
        _ => return fail("the update points outside the releases repository - refusing it"),
    }
    if digest.len() != 64 || !digest.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return fail("the update checksum is malformed");
    }
    Ok(Some(Update {
        version: version.to_string(),
        notes: feed
            .get("notes")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(NOTES_LIMIT)
            .collect(),
        url: url.to_string(),
        sha256: digest.to_string(),
    }))
}

/// The newer release, or `None` when this copy is current (or nothing is published yet).
pub fn check(fetch: Fetch, cfg: &Config) -> Result<Option<Update>, UpdateError> {
    let raw = match fetch(&cfg.feed_url, MAX_FEED_BYTES) {
        Ok(r) => r,
        Err(FetchError::Status(404)) => return Ok(None),
        Err(FetchError::Status(c)) => return fail(format!("the update server answered {c}")),
        Err(FetchError::Other(e)) => return fail(e),
    };
    let Some(update) = parse_feed(&raw, cfg)? else {
        return Ok(None);
    };
    Ok(is_newer(&update.version, &cfg.current).then_some(update))
}

// ---------------------------------------------------------------- the file

/// Fail unless `data` is the build the feed described.
pub fn verify(update: &Update, data: &[u8], cfg: &Config) -> Result<(), UpdateError> {
    if !is_newer(&update.version, &cfg.current) {
        return fail(format!(
            "{} is not newer than this copy ({})",
            update.version, cfg.current
        ));
    }
    let magic: &[u8] = if cfg.platform.starts_with("windows") {
        b"PK"
    } else {
        b"\x7fELF"
    };
    if data.len() < cfg.min_image_bytes || !data.starts_with(magic) {
        return fail("the downloaded file is not a Stemmy build - not installing it");
    }
    if sha256_hex(data) != update.sha256 {
        return fail("the download does not match its checksum - not installing it");
    }
    Ok(())
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".stemmy-probe-{}", std::process::id()));
    let ok = std::fs::File::create(&probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// The file this copy would replace (the AppImage, or stemmy.exe), or why it cannot update itself.
pub fn self_target(cfg: &Config) -> Result<PathBuf, UpdateError> {
    let path = if cfg!(windows) {
        let exe = std::env::current_exe().map_err(|e| UpdateError(e.to_string()))?;
        // A build run from the source folder never overwrites itself.
        if exe.components().any(|c| c.as_os_str() == "target") {
            return fail("this copy was built from source, so it does not update itself");
        }
        exe
    } else {
        let Some(raw) = cfg.appimage.as_deref() else {
            return fail(
                "this copy was not started from the AppImage, so it cannot replace itself",
            );
        };
        std::fs::canonicalize(raw).map_err(|_| UpdateError("the AppImage file is gone".into()))?
    };
    match path.parent() {
        Some(dir) if path.is_file() && dir_writable(dir) => Ok(path),
        _ => fail("the folder holding the program is read-only"),
    }
}

/// Unpacks a release zip over `dir`. Each existing file is renamed to `.old` first.
pub fn unpack_over(data: &[u8], dir: &Path) -> Result<(), UpdateError> {
    let bad = |e: &dyn fmt::Display| UpdateError(format!("could not unpack the new version ({e})"));
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|e| bad(&e))?;
    // Read everything before touching any file, so a damaged zip changes nothing.
    let mut files = Vec::new();
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| bad(&e))?;
        let name = f.name().map_err(|e| bad(&e))?.into_owned();
        if !plain_file_name(&name) {
            return fail("the update zip has an unexpected path - refusing it");
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut bytes).map_err(|e| bad(&e))?;
        files.push((dir.join(name), bytes));
    }
    for (path, bytes) in files {
        if std::fs::read(&path).is_ok_and(|have| have == bytes) {
            continue;
        }
        if path.exists() {
            let old = old_name(&path);
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&path, &old).map_err(|e| bad(&e))?;
        }
        std::fs::write(&path, bytes).map_err(|e| bad(&e))?;
    }
    Ok(())
}

fn old_name(target: &Path) -> PathBuf {
    let mut n = target
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    n.push(".old");
    target.with_file_name(n)
}

/// Verify, then replace `target` in one step. The previous file stays reachable as `<name>.old` (a hard link to
/// the old file, so nothing is ever rewritten in place).
pub fn install(
    update: &Update,
    data: &[u8],
    target: &Path,
    cfg: &Config,
) -> Result<(), UpdateError> {
    verify(update, data, cfg)?;
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if cfg.platform.starts_with("windows") {
        return unpack_over(data, dir);
    }
    let werr = |e: std::io::Error| UpdateError(format!("could not write the new version ({e})"));
    let tmp = dir.join(format!(".stemmy-update-{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp);
        return Err(werr(e));
    }
    let old = old_name(target);
    if target.exists() {
        let _ = std::fs::remove_file(&old);
        if std::fs::hard_link(target, &old).is_err() {
            let _ = std::fs::copy(target, &old); // only a safety net
        }
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(werr(e));
    }
    Ok(())
}

/// Download, check and install. Returns the file that was replaced.
pub fn download_and_install(
    fetch: Fetch,
    update: &Update,
    cfg: &Config,
) -> Result<PathBuf, UpdateError> {
    let target = self_target(cfg)?;
    let data = match fetch(&update.url, MAX_IMAGE_BYTES) {
        Ok(d) => d,
        Err(FetchError::Status(c)) => {
            return fail(format!("the update server answered {c} for the download"))
        }
        Err(FetchError::Other(e)) => return fail(e),
    };
    install(update, &data, &target, cfg)?;
    Ok(target)
}

/// Removes the `.old` files a previous update left. Call once at start-up.
pub fn cleanup_old(cfg: &Config) {
    let Ok(t) = self_target(cfg) else { return };
    let _ = std::fs::remove_file(old_name(&t));
    if cfg!(windows) {
        for e in t
            .parent()
            .into_iter()
            .flat_map(std::fs::read_dir)
            .flatten()
            .flatten()
        {
            if e.file_name().to_string_lossy().ends_with(".dll.old") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Starts the new AppImage a moment from now, on its own. The wait lets this window finish closing first, so the
/// new copy does not find the old one still closing.
pub fn relaunch(target: &Path) -> Result<(), UpdateError> {
    #[cfg(windows)]
    let mut c = Command::new(target);
    #[cfg(not(windows))]
    let mut c = Command::new("sh");
    #[cfg(not(windows))]
    c.arg("-c").arg("sleep 1; exec \"$0\"").arg(target);
    for k in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
        c.env_remove(k);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    c.spawn()
        .map(|_| ())
        .map_err(|e| UpdateError(format!("could not start the new version ({e})")))
}

// ---------------------------------------------------------------- the real network

/// The production `Fetch`: https only, size limited, redirects followed (GitHub serves files from another host).
pub fn http_fetch(url: &str, limit: u64) -> Result<Vec<u8>, FetchError> {
    crate::net::ensure_tls();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(Duration::from_secs(180)))
        .user_agent(format!("stemmy/{VERSION} (self-update)"))
        .build()
        .into();
    let resp = agent.get(url).call().map_err(|e| match e {
        ureq::Error::StatusCode(c) => FetchError::Status(c),
        e => FetchError::Other(format!("could not reach the update server ({e})")),
    })?;
    resp.into_body()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| FetchError::Other(format!("the update download failed ({e})")))
}

// ---------------------------------------------------------------- command line

/// `--self-update [--check]` / `stemmy self-update [--check]`: what to print and the exit code.
pub fn cli_with(fetch: Fetch, cfg: &Config, check_only: bool) -> (i32, String) {
    let update = match check(fetch, cfg) {
        Ok(Some(u)) => u,
        Ok(None) => return (0, format!("stemmy {} is the newest version", cfg.current)),
        Err(e) => return (1, format!("error: {e}")),
    };
    if check_only {
        return (
            0,
            format!(
                "{} is available (this copy is {})",
                update.version, cfg.current
            ),
        );
    }
    match download_and_install(fetch, &update, cfg) {
        Ok(t) => (0, format!("updated to {}: {}", update.version, t.display())),
        Err(e) => (1, format!("error: {e}")),
    }
}

/// Runs `cli_with` against the real feed and prints the result. Returns the exit code.
pub fn run_cli(check_only: bool) -> i32 {
    let (code, msg) = cli_with(&http_fetch, &Config::default(), check_only);
    if code == 0 {
        println!("{msg}");
    } else {
        eprintln!("{msg}");
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_OF_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn cfg() -> Config {
        Config {
            current: "0.2.0".into(),
            appimage: None,
            min_image_bytes: 8,
            ..Config::default()
        }
    }

    fn feed(version: &str, url: &str, sha: &str) -> Vec<u8> {
        serde_json::json!({"version": version, "notes": "n", "platforms": {PLATFORM: {"url": url, "sha256": sha}}}).to_string().into_bytes()
    }

    fn url(v: &str) -> String {
        format!("{ASSET_PREFIX}v{v}/stemmy_{v}_x86_64.AppImage")
    }

    fn elf(extra: &[u8]) -> Vec<u8> {
        let mut d = b"\x7fELF".to_vec();
        d.extend_from_slice(extra);
        d
    }

    fn update_for(data: &[u8], v: &str) -> Update {
        Update {
            version: v.into(),
            notes: String::new(),
            url: url(v),
            sha256: sha256_hex(data),
        }
    }

    #[test]
    fn sha256_known_answer() {
        assert_eq!(sha256_hex(b"abc"), SHA_OF_ABC);
    }

    #[test]
    fn versions_compare_number_by_number() {
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
    }

    #[test]
    fn a_good_feed_is_read() {
        let u = parse_feed(&feed("0.3.0", &url("0.3.0"), SHA_OF_ABC), &cfg())
            .unwrap()
            .unwrap();
        assert_eq!(
            (u.version.as_str(), u.sha256.as_str()),
            ("0.3.0", SHA_OF_ABC)
        );
    }

    #[test]
    fn bad_feeds_are_refused() {
        let c = cfg();
        assert!(parse_feed(b"not json", &c).is_err());
        assert!(parse_feed(b"[]", &c).is_err());
        assert!(
            parse_feed(&feed("0.3", &url("0.3.0"), SHA_OF_ABC), &c).is_err(),
            "version shape"
        );
        assert!(
            parse_feed(
                &feed("0.3.0", "https://evil.example/Stemmy.AppImage", SHA_OF_ABC),
                &c
            )
            .is_err(),
            "outside the repo"
        );
        assert!(
            parse_feed(&feed("0.3.0", &url("0.2.9"), SHA_OF_ABC), &c).is_err(),
            "url names another version"
        );
        assert!(
            parse_feed(
                &feed("0.3.0", &format!("{}/../x", url("0.3.0")), SHA_OF_ABC),
                &c
            )
            .is_err(),
            "path tricks"
        );
        assert!(
            parse_feed(&feed("0.3.0", &url("0.3.0"), "ABC"), &c).is_err(),
            "checksum shape"
        );
    }

    #[test]
    fn a_release_without_a_build_for_this_system_is_not_offered() {
        // A Linux-only release: Windows copies see a valid feed with nothing for them.
        let win = Config {
            platform: "windows-x86_64".into(),
            ..cfg()
        };
        let linux_only = feed("0.3.0", &url("0.3.0"), SHA_OF_ABC);
        let json: serde_json::Value = serde_json::from_slice(&linux_only).unwrap();
        let mut only_linux = json.clone();
        only_linux["platforms"] =
            serde_json::json!({"linux-x86_64": json["platforms"][PLATFORM].clone()});
        let raw = only_linux.to_string().into_bytes();
        assert_eq!(parse_feed(&raw, &win).unwrap(), None);
        assert_eq!(check(&|_, _| Ok(raw.clone()), &win).unwrap(), None);
        // A malformed entry for the platform that is listed is still an error.
        let mut bad = only_linux.clone();
        bad["platforms"] = serde_json::json!({"windows-x86_64": {"url": "https://evil.example/x.zip", "sha256": SHA_OF_ABC}});
        assert!(parse_feed(bad.to_string().as_bytes(), &win).is_err());
    }

    #[test]
    fn the_download_page_is_inside_the_releases_repository() {
        assert!(RELEASES_PAGE.starts_with("https://github.com/shrimptec/stemmy/"));
        assert!(ASSET_PREFIX.starts_with("https://github.com/shrimptec/stemmy/"));
        assert!(FEED_URL.starts_with("https://github.com/shrimptec/stemmy/"));
    }

    #[test]
    fn check_reports_newer_only() {
        let c = cfg();
        let newer = feed("0.3.0", &url("0.3.0"), SHA_OF_ABC);
        let same = feed("0.2.0", &url("0.2.0"), SHA_OF_ABC);
        assert!(check(&|_, _| Ok(newer.clone()), &c).unwrap().is_some());
        assert!(check(&|_, _| Ok(same.clone()), &c).unwrap().is_none());
        assert!(
            check(&|_, _| Err(FetchError::Status(404)), &c)
                .unwrap()
                .is_none(),
            "nothing published yet"
        );
        assert!(check(&|_, _| Err(FetchError::Status(500)), &c).is_err());
        assert!(check(&|_, _| Err(FetchError::Other("offline".into())), &c).is_err());
    }

    #[test]
    fn verify_checks_version_type_and_checksum() {
        let c = cfg();
        let data = elf(b"hello world");
        assert!(verify(&update_for(&data, "0.3.0"), &data, &c).is_ok());
        assert!(
            verify(&update_for(&data, "0.2.0"), &data, &c).is_err(),
            "not newer"
        );
        let mut bad = update_for(&data, "0.3.0");
        bad.sha256 = SHA_OF_ABC.into();
        assert!(verify(&bad, &data, &c).is_err(), "checksum");
        let script = b"#!/bin/sh\necho hi, this is long enough".to_vec();
        assert!(
            verify(&update_for(&script, "0.3.0"), &script, &c).is_err(),
            "not an ELF file"
        );
        let tiny = elf(b"");
        assert!(
            verify(&update_for(&tiny, "0.3.0"), &tiny, &c).is_err(),
            "too small"
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("stemmy-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn install_replaces_the_file_and_keeps_the_old_one() {
        let dir = scratch("install");
        let target = dir.join("Stemmy.AppImage");
        std::fs::write(&target, b"old build").unwrap();
        let data = elf(b"new build, long enough");
        install(&update_for(&data, "0.3.0"), &data, &target, &cfg()).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);
        assert_eq!(
            std::fs::read(dir.join("Stemmy.AppImage.old")).unwrap(),
            b"old build"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "no temp file left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_download_leaves_the_old_file_alone() {
        let dir = scratch("bad");
        let target = dir.join("Stemmy.AppImage");
        std::fs::write(&target, b"old build").unwrap();
        let data = elf(b"tampered, but long enough");
        let mut u = update_for(&data, "0.3.0");
        u.sha256 = SHA_OF_ABC.into();
        assert!(install(&u, &data, &target, &cfg()).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old build");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_appimage_updates_itself() {
        assert!(
            self_target(&cfg()).is_err(),
            "no $APPIMAGE: a cargo run build must never overwrite itself"
        );
        let dir = scratch("target");
        let f = dir.join("Stemmy.AppImage");
        std::fs::write(&f, b"x").unwrap();
        let c = Config {
            appimage: Some(f.to_string_lossy().into()),
            ..cfg()
        };
        assert_eq!(self_target(&c).unwrap(), std::fs::canonicalize(&f).unwrap());
        let gone = Config {
            appimage: Some(dir.join("nope").to_string_lossy().into()),
            ..cfg()
        };
        assert!(self_target(&gone).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_and_install_end_to_end_with_a_fake_server() {
        let dir = scratch("e2e");
        let f = dir.join("Stemmy.AppImage");
        std::fs::write(&f, b"old build").unwrap();
        let c = Config {
            appimage: Some(f.to_string_lossy().into()),
            ..cfg()
        };
        let data = elf(b"the new build, long enough");
        let u = update_for(&data, "0.3.0");
        let served = data.clone();
        let target = download_and_install(&move |_, _| Ok(served.clone()), &u, &c).unwrap();
        assert_eq!(std::fs::read(target).unwrap(), data);
        assert!(download_and_install(&|_, _| Err(FetchError::Status(404)), &u, &c).is_err());
        cleanup_old(&c);
        assert!(!dir.join("Stemmy.AppImage.old").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_reports_check_and_update() {
        let dir = scratch("cli");
        let f = dir.join("Stemmy.AppImage");
        std::fs::write(&f, b"old build").unwrap();
        let c = Config {
            appimage: Some(f.to_string_lossy().into()),
            ..cfg()
        };
        let data = elf(b"the new build, long enough");
        let feed_json = feed("0.3.0", &url("0.3.0"), &sha256_hex(&data));
        let served = move |u: &str, _| {
            if u.ends_with("latest.json") {
                Ok(feed_json.clone())
            } else {
                Ok(data.clone())
            }
        };
        let (code, msg) = cli_with(&served, &c, true);
        assert_eq!(code, 0);
        assert!(msg.contains("0.3.0 is available"), "{msg}");
        assert_eq!(
            std::fs::read(&f).unwrap(),
            b"old build",
            "--check changes nothing"
        );
        let (code, msg) = cli_with(&served, &c, false);
        assert_eq!(code, 0, "{msg}");
        assert!(msg.starts_with("updated to 0.3.0"), "{msg}");
        assert!(std::fs::read(&f).unwrap().starts_with(b"\x7fELF"));
        let (code, _) = cli_with(&|_, _| Err(FetchError::Other("offline".into())), &c, true);
        assert_eq!(code, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_windows_zip_replaces_changed_files_and_refuses_paths() {
        let zip_of = |files: &[(&str, &[u8])]| {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            for (name, data) in files {
                z.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                z.write_all(data).unwrap();
            }
            z.finish().unwrap().into_inner()
        };
        let dir = scratch("zip");
        std::fs::write(dir.join("stemmy.exe"), b"old").unwrap();
        std::fs::write(dir.join("a.dll"), b"same").unwrap();
        unpack_over(&zip_of(&[("stemmy.exe", b"new"), ("a.dll", b"same")]), &dir).unwrap();
        assert_eq!(std::fs::read(dir.join("stemmy.exe")).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("stemmy.exe.old")).unwrap(), b"old");
        assert!(
            !dir.join("a.dll.old").exists(),
            "an unchanged file is left alone"
        );
        assert!(unpack_over(&zip_of(&[("stemmy.exe", b"x"), ("../evil", b"x")]), &dir).is_err());
        assert_eq!(
            std::fs::read(dir.join("stemmy.exe")).unwrap(),
            b"new",
            "nothing changed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
