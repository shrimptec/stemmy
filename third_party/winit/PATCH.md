# Patched winit 0.30.13

This is the `winit` 0.30.13 crates.io release with one change: the open upstream pull request
https://github.com/rust-windowing/winit/pull/4269 ("Add support for file window events on
Wayland"), applied to `src/platform_impl/linux/wayland/` (its `Cargo.toml` change, a `url`
dependency, was added by hand; the changelog entry was left out).

Why: winit 0.30 cannot receive files dropped on a window on Wayland.

Remove this directory and the `[patch.crates-io]` entry in the root `Cargo.toml` once winit/eframe
ship Wayland file drops. Licence: Apache-2.0 (see `LICENSE`).
