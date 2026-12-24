# AGENTS.md

Guidelines for AI agents and contributors working in this repository.

## Project overview

Simple RTSP Viewer is a Windows desktop app that shows multiple RTSP cameras in a grid.

- Language: Rust (edition 2021).
- UI: `egui` / `eframe`.
- Video: FFmpeg 7.x via `ffmpeg-next` (connection, decoding, scaling).
- Async runtime: `tokio`.
- Credentials: Windows Credential Manager via `keyring`. Never store them in files.

### Layout

- `src/main.rs`: app entry point and wiring.
- `src/ui.rs`, `src/dialogs.rs`, `src/theme.rs`, `src/grid.rs`, `src/layout.rs`: interface.
- `src/keys.rs`: keyboard helpers. Use `keys::pressed_once` for shortcuts, so holding a key does not repeat them.
- `src/logging.rs`: `tracing` setup, console plus a size-limited log file.
- `src/streaming/`: stream manager, state and frame scaling. `streaming/input.rs` opens every RTSP source (streams, scan, connection test) with FFmpeg allow lists for protocols, formats and codecs: open sources only through it.
- `src/discovery.rs`, `src/onvif.rs`, `src/brands.rs`: LAN camera discovery by RTSP port and by ONVIF (WS-Discovery only: no login is sent and the addresses inside an answer are not used), and the video paths of each brand. Add a brand only with a source from its maker.
- `src/snapshot.rs`, `src/ui/tasks.rs`: pictures of a camera (file and clipboard), and the work the interface starts outside its thread and reports back as a message.
- `src/startup.rs`: command line and the "Start with Windows" registry value. The installers remove that value by its name: change it in the three places together.
- `src/window_mode.rs`, `src/miniplayer.rs`, `src/resize.rs`, `src/shell.rs`: window modes (full app, miniplayer, background), the miniplayer's title strip and its resizing by the border (it has no Windows frame), and the Windows integration (single instance, notification area icon, hiding and placing the window). eframe runs no frame while its window is hidden, so the shell thread shows it again (cloaked) before the app can act on a request.
- `src/credentials.rs`, `src/store.rs`, `src/import.rs`, `src/model.rs`, `src/rtsp_url.rs`: data, persistence and URLs.
- `setup.ps1`: Windows environment setup and release build.
- `installer/`: the WiX MSI (`Package.wxs`), the script that builds it (`build-installer.ps1`) and `installer/setup`, the Windows 11 style installer for the current user. `installer/setup` is a crate of its own (not a workspace member): run `cargo fmt`, `cargo clippy -- -D warnings` and `cargo test` there too when you change it.

## Language

All content must be written in English: code, identifiers, comments, doc comments, log and error messages, UI text, commit messages, documentation and scripts.

## Build and verify

Requires FFmpeg 7.x shared libraries and LLVM 19 `libclang` (see `README.md` and `setup.ps1`).

```powershell
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Run formatting, clippy and tests before every commit. Fix warnings instead of silencing them.

## Coding conventions

- Follow idiomatic Rust and the existing module structure. Keep modules small and single-purpose.
- No `unwrap()` / `expect()` in non-test code unless the invariant is documented in a comment.
- Never block the UI thread. Do network and decoding work on tokio tasks or worker threads.
- Never log credentials or URLs that contain them. Use the helpers in `rtsp_url.rs` to redact.
- Use `tracing` for logging, not `println!`.
- Add tests for new logic. Use `proptest` for parsing and validation code.
- Do not add dependencies without a clear need. Prefer disabling default features.
- Keep changes scoped. No unrelated refactors in a feature or fix commit.

## Commits

Make atomic commits: each commit contains one logical change, builds, and passes tests on its own.

- Do not mix features, fixes, refactors, formatting and docs in one commit. Split them.
- Commit only the files that belong to the change. Stage deliberately (`git add -p`), not with `git add -A`.
- Use Conventional Commits: `type(scope): summary`.
  - Types: `feat`, `fix`, `refactor`, `perf`, `test`, `docs`, `build`, `chore`, `style`.
  - Summary in imperative mood, lowercase, no trailing period, 72 characters or fewer.
  - Add a body when the reason for the change is not obvious.
- Do not commit build output (`target/`) or local user data (`cameras.json`, `layout.json`).
- Do not rewrite history that has been pushed. Do not force push.

## Security

- Credentials live only in the Windows Credential Manager.
- Treat camera addresses, usernames and passwords as sensitive in logs, errors and test fixtures.
- Network discovery must stay limited to the local subnets of the machine's own interfaces.
- The network scan never sends a login on its own: credentials go only to devices the user chose to test.
