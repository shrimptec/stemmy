#!/usr/bin/env python3
"""Builds and stages a Stemmy release. Publishing is a separate, deliberate step.

    python3 scripts/release.py build   0.1.0 --notes notes.md [--dry-run] [--no-windows]
    python3 scripts/release.py publish 0.1.0

Source and releases share the public repo shrimptec/stemmy; installed copies read the newest release's
`latest.json` (app/src/update.rs). The models live in their own release, `models-v1`, never marked latest.
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.request
import zipfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
REPO = "shrimptec/stemmy"
FEED_URL = f"https://github.com/{REPO}/releases/latest/download/latest.json"
ASSET_PREFIX = f"https://github.com/{REPO}/releases/download/"
LINUX = "linux-x86_64"
WINDOWS = "windows-x86_64"
OUT = ROOT / "release"
WIN_TARGET = "x86_64-pc-windows-msvc"


def sh(cmd, **kw):
    print("+", " ".join(str(c) for c in cmd), flush=True)
    return subprocess.run(cmd, check=True, **kw)


def source_version() -> str:
    text = (ROOT / "Cargo.toml").read_text()
    m = re.search(r'^version = "(\d+\.\d+\.\d+)"$', text, re.M)
    if not m:
        sys.exit('Cargo.toml has no version = "X.Y.Z" line')
    return m.group(1)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def parse_feed(raw: bytes, platform: str = LINUX) -> dict:
    """The same strict rules the app applies (core/src/update.rs parse_feed)."""
    feed = json.loads(raw)
    v = feed["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", v):
        raise ValueError("bad version")
    entry = feed["platforms"][platform]
    m = re.fullmatch(re.escape(f"{ASSET_PREFIX}v{v}/") + r"[A-Za-z0-9._-]+", entry["url"])
    if not m or not re.fullmatch(r"[0-9a-f]{64}", entry["sha256"]):
        raise ValueError("bad url or checksum")
    return {"version": v, "url": entry["url"], "sha256": entry["sha256"], "platforms": list(feed["platforms"])}


def leak_guard(*paths: pathlib.Path) -> None:
    """The public files must hold nothing of this machine: no home folder, no user name, no LAN address."""
    home = str(pathlib.Path.home())
    user = pathlib.Path.home().name
    # Optional extra words to refuse, one per line.
    extra = pathlib.Path.home() / ".config/release-blocklist"
    words = [user, *(extra.read_text().split() if extra.is_file() else [])]
    needles = [home.encode(), b"/home/" + user.encode(), b"192.168."]
    # Windows builds hold UTF-16 strings too.
    needles += [w.encode(enc) for w in words for enc in ("utf-8", "utf-16-le")]
    for p in paths:
        files = [p] if p.is_file() else [f for f in p.rglob("*") if f.is_file() and not f.is_symlink()]
        for f in files:
            data = f.read_bytes()
            for n in needles:
                if n in data:
                    sys.exit(f"Personal string {n!r} found in {f}. Not uploading anything.")


def source_guard() -> None:
    """Tracked files must not hold the home path or a blocked word either."""
    block = pathlib.Path.home() / ".config/release-blocklist"
    words = [str(pathlib.Path.home()), pathlib.Path.home().name]
    words += block.read_text().split() if block.is_file() else []
    cmd = ["git", "grep", "-n", "-I", "-i", "-F", *[a for w in words for a in ("-e", w)]]
    found = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True).stdout
    if found:
        sys.exit(f"Blocked words in tracked files:\n{found}")


def remap_flags() -> str:
    home, here = str(pathlib.Path.home()), str(ROOT)
    return f"--remap-path-prefix={home}=~ --remap-path-prefix={here}=src"


def build_linux(v: str, flags: str) -> pathlib.Path:
    print("== linux build", flush=True)
    sh(["cargo", "build", "--release", "-p", "stemmy"], cwd=ROOT, env=dict(os.environ, RUSTFLAGS=flags))
    leak_guard(ROOT / "target" / "release" / "stemmy")
    built = ROOT / "dist" / f"stemmy-{v}-x86_64.AppImage"
    built.unlink(missing_ok=True)
    sh(["sh", "packaging/appimage/build.sh", v], cwd=ROOT, env=dict(os.environ, RUSTFLAGS=flags))
    if not built.is_file():
        sys.exit(f"The build did not produce {built}")
    image = OUT / v / f"stemmy_{v}_x86_64.AppImage"
    shutil.copy2(built, image)
    image.chmod(0o755)
    # The file about to be published must really be this version, and run.
    env = dict(os.environ, APPIMAGE_EXTRACT_AND_RUN="1")
    env.pop("APPIMAGE", None)
    said = subprocess.run([str(image), "--version"], capture_output=True, text=True, timeout=120, env=env).stdout.strip()
    if said != f"stemmy {v}":
        sys.exit(f"The AppImage says {said!r}, expected 'stemmy {v}'. Not uploading it.")
    with tempfile.TemporaryDirectory() as tmp:
        subprocess.run([str(image), "--appimage-extract"], cwd=tmp, check=True, capture_output=True, env=env)
        leak_guard(pathlib.Path(tmp) / "squashfs-root")
    return image


def build_windows(v: str, flags: str) -> pathlib.Path:
    print("== windows build", flush=True)
    target_dir = ROOT / "target" / "windows-release"  # not the temp folder: its path ends up in the exe
    shutil.rmtree(target_dir, ignore_errors=True)
    target_dir.mkdir(parents=True)
    # The Windows SDK files are lower-case; ONNX Runtime asks for them capitalised.
    # ONNX Runtime is built with a newer Visual C++ than cargo-xwin fetches by default. A separate
    # cache leaves the other apps' builds alone.
    cache = pathlib.Path.home() / ".cache/cargo-xwin-vs18"
    xwin = {"XWIN_CACHE_DIR": str(cache), "XWIN_VERSION": "18"}
    sdk = cache / "xwin/sdk/lib/um/x86_64"
    sh(["cargo", "xwin", "cache", "xwin"], env=dict(os.environ, **xwin))
    libs = target_dir / "libs"
    libs.mkdir()
    for name in ("DirectML.lib", "PathCch.lib"):
        (libs / name).symlink_to(sdk / name.lower())
    flags += f" -Lnative={libs}"
    try:
        sh(["cargo", "xwin", "build", "--release", "--target", WIN_TARGET, "-p", "stemmy",
            "--target-dir", str(target_dir)], cwd=ROOT, env=dict(os.environ, RUSTFLAGS=flags, **xwin))
        out = target_dir / WIN_TARGET / "release"
        exe = out / "stemmy.exe"
        if not exe.is_file() or exe.read_bytes()[:2] != b"MZ":
            sys.exit(f"The Windows build did not produce {exe}")
        dlls = sorted(out.glob("*.dll"))
        leak_guard(exe)
        archive = OUT / v / f"stemmy_{v}_windows_x86_64.zip"
        archive.unlink(missing_ok=True)
        with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as z:
            z.write(exe, "stemmy.exe")
            for dll in dlls:
                z.write(dll.resolve(), dll.name)
            z.write(ROOT / "LICENSE", "LICENSE")
        return archive
    finally:
        shutil.rmtree(target_dir, ignore_errors=True)


def build(a):
    v = a.version
    if not re.fullmatch(r"\d+\.\d+\.\d+", v):
        sys.exit("The version must look like 1.2.3")
    if source_version() != v:
        sys.exit(f"Version mismatch: asked for {v}, but Cargo.toml says {source_version()}. Set it first.")
    notes = pathlib.Path(a.notes).read_text().strip()
    if not notes:
        sys.exit("The notes file is empty.")
    if not a.dry_run:
        if subprocess.run(["gh", "repo", "view", REPO], capture_output=True).returncode != 0:
            sys.exit(f"The releases repo {REPO} does not exist yet (or gh is not logged in).")
        if subprocess.run(["gh", "release", "view", f"v{v}", "--repo", REPO], capture_output=True).returncode == 0:
            sys.exit(f"Release v{v} already exists in {REPO}. Pick a new version.")

    source_guard()
    print("== tests", flush=True)
    sh(["cargo", "test", "--workspace"], cwd=ROOT)

    (OUT / v).mkdir(parents=True, exist_ok=True)
    flags = remap_flags()
    image = build_linux(v, flags)
    platforms = {LINUX: image}
    extras: list[pathlib.Path] = []
    if not a.no_windows:
        platforms[WINDOWS] = build_windows(v, flags)

    entries, sums = {}, ""
    for platform, f in platforms.items():
        digest = sha256(f.read_bytes())
        entries[platform] = {"sha256": digest, "url": f"{ASSET_PREFIX}v{v}/{f.name}"}
        sums += f"{digest}  {f.name}\n"
    for f in extras:
        sums += f"{sha256(f.read_bytes())}  {f.name}\n"
    manifest = {
        "version": v,
        "notes": notes,
        "pub_date": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "platforms": entries,
    }
    for platform in entries:
        parse_feed(json.dumps(manifest).encode(), platform)
    (OUT / v / "latest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    (OUT / v / "SHA256SUMS").write_text(sums)

    how = ("**Linux:** download the AppImage, `chmod +x` it and run it. Installed copies update themselves "
           "(Settings, Updates): each file is checked against its SHA-256 before it replaces anything.")
    if WINDOWS in platforms:
        how += ("\n\n**Windows:** unzip the `_windows_x86_64.zip` into a folder you can write to and run "
                "`stemmy.exe`. It updates itself.")
    body = f"{notes}\n\n**SHA-256**\n```\n{sums}```\n{how}"
    files = [*platforms.values(), *extras, OUT / v / "latest.json", OUT / v / "SHA256SUMS"]
    if a.dry_run:
        print(f"\nDry run: built and checked {', '.join(f.name for f in platforms.values())}. Nothing was uploaded.")
        return
    sh(["gh", "release", "create", f"v{v}", "--repo", REPO, "--draft", "--title", f"stemmy {v}",
        "--notes", body, *map(str, files)])
    print(f"\nDraft release v{v} is ready in {REPO} (only you can see it). Then:\n"
          f"  python3 scripts/release.py publish {v}")


def fetch(url: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "stemmy-release-check"})
    with urllib.request.urlopen(req, timeout=120) as resp:
        return resp.read()


def publish(a):
    v = a.version
    sh(["gh", "release", "edit", f"v{v}", "--repo", REPO, "--draft=false", "--latest"])
    ok = False
    try:
        live = parse_feed(fetch(FEED_URL))
        sums = fetch(f"{ASSET_PREFIX}v{v}/SHA256SUMS").decode()
        feed = json.loads(fetch(FEED_URL))
        results = []
        for platform in live["platforms"]:
            entry = parse_feed(json.dumps(feed).encode(), platform)
            data = fetch(entry["url"])
            genuine = sha256(data) == entry["sha256"]
            in_sums = sha256(data) in sums
            results.append(genuine and in_sums)
            print(f"{platform}: the download {'matches' if genuine else 'DOES NOT MATCH'} the feed's checksum, "
                  f"and {'matches' if in_sums else 'DIFFERS from'} SHA256SUMS.")
        ok = live["version"] == v and all(results)
        print(f"The update feed says version {live['version']} ({', '.join(live['platforms'])}).")
    except Exception as exc:  # noqa: BLE001 - any failure here means the feed is not what was expected
        print(f"Could not verify the live feed: {exc}")
    print("OK" if ok else "<- NOT what was expected (GitHub can serve the old feed for a minute or two: run publish again)")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("build")
    b.add_argument("version")
    b.add_argument("--notes", required=True, help="file with the release notes (markdown)")
    b.add_argument("--dry-run", action="store_true", help="build and check everything, upload nothing")
    b.add_argument("--no-windows", action="store_true", help="skip the Windows build (a Linux-only release)")
    b.set_defaults(fn=build)
    q = sub.add_parser("publish")
    q.add_argument("version")
    q.set_defaults(fn=publish)
    args = p.parse_args()
    args.fn(args)
