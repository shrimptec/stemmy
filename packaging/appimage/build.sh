#!/bin/sh
# Builds dist/stemmy-<version>-x86_64.AppImage. Run through scripts/release.py (it remaps build paths).
set -e
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
version=${1:-$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)}
cargo build --release -p stemmy
app=dist/AppDir
rm -rf "$app"
mkdir -p "$app/usr/bin" dist/tools
cp target/release/stemmy "$app/usr/bin/"
cp -L target/release/libwebgpu_dawn.so "$app/usr/bin/"
cp assets/icon/stemmy-256.png "$app/stemmy.png"
cp assets/icon/stemmy-256.png "$app/.DirIcon"
cat > "$app/stemmy.desktop" <<DESK
[Desktop Entry]
Type=Application
Name=Stemmy
Comment=Split songs into their instruments
Exec=stemmy %F
Icon=stemmy
Terminal=false
Categories=AudioVideo;Audio;
MimeType=audio/mpeg;audio/flac;audio/x-wav;audio/ogg;audio/mp4;
StartupWMClass=stemmy
DESK
cat > "$app/AppRun" <<'RUN'
#!/bin/sh
HERE=$(dirname "$(readlink -f "$0")")
exec "$HERE/usr/bin/stemmy" "$@"
RUN
chmod +x "$app/AppRun"
tool=$(command -v appimagetool || true)
if [ -z "$tool" ]; then
  tool=dist/tools/appimagetool
  [ -x "$tool" ] || {
    curl -fsSL -o "$tool" https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
    chmod +x "$tool"
  }
fi
out="dist/stemmy-$version-x86_64.AppImage"
ARCH=x86_64 "$tool" --appimage-extract-and-run "$app" "$out"
echo "built: $out"
