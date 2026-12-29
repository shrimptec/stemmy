# Stemmy

Split a song into its instruments on your own computer. No account, no upload.

- 4 stems (vocals, drums, bass, other) or 6 (adds guitar and piano; the piano track is weak).
- Mute, solo and volume per stem; export the stems, or save what you hear.
- **Best** splits into 6 stems with BS-RoFormer: better separation (especially bass), a few minutes per
  song, a 340 MB download the first time.
- MP3, WAV, FLAC, OGG, M4A/AAC, AIFF. Uses the graphics card (NVIDIA, AMD or Intel) through WebGPU,
  or the processor.
- Linux AppImage and Windows zip, both self-updating. The model is downloaded on first use.

- Split a song again the other way from the buttons under its title; both stay in one entry, and each
  remembers its mix. Adding the same file again opens the song instead of making a second one.
- Keys: Space play/pause, Left/Right 5 seconds, Home to the start, 1-6 mute a stem, Shift+1-6 solo it.
- Artist, album, year and cover art are read from the file. Settings picks how songs are named (list and
  exported files); your original files are never changed.
- **Duplicate with** (right-click) makes a second entry split with the model you choose, with its own mix.
- Right-click a song to rename it, open its folder or move it to the Trash.

## Build

    cargo build --release          # then target/release/stemmy
    cargo test                     # add `-- --ignored` to also test the sound device

Terminal: `stemmy split <file> [--six|--best] [--cpu]`, `stemmy self-update [--check]`.

## Credits and licences

Stemmy is GPL-3.0-or-later. The separation engine in `engine/` is from
[demucs-onnx](https://github.com/HRSadeghi/demucs-onnx) (MIT). The models are
[Demucs](https://github.com/facebookresearch/demucs) by Meta AI (MIT), exported to ONNX.
The **Best** model is BS-RoFormer SW, ONNX export by
[elicwhite](https://huggingface.co/elicwhite/bs-roformer-sw-6stem-onnx). Its weights were published without a
stated licence, so Stemmy does not include or redistribute them: your copy downloads them from that page.
`third_party/winit` is winit (Apache-2.0) with a file-drop patch for Wayland.
