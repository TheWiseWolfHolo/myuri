# Myuri

Windows desktop AI assistant: hold the right mouse button, or press a hotkey,
to capture the selection and pick an assistant from a panel at the cursor.

## Layout

- `crates/myuri-core`: pure logic, no Win32 and no UI (`gesture.rs`, `config.rs`,
  `hotkey.rs`, `matching.rs`, `llm.rs`, `image.rs`, `speech.rs`, `catalog.rs`,
  `history.rs`, `backup.rs`, `mcp.rs`, `edit.rs`, `brand.rs`).
- `crates/myuri`: the application (`hook.rs`, `capture.rs` with `uia.rs`/
  `shell.rs`/`keys.rs`/`clipboard.rs`, GPUI `panel.rs`/`theme.rs`/`window.rs`/
  `settings.rs`/`traymenu.rs`, `tray.rs`, `watch.rs`, `app.rs`, `cli.rs`,
  `applog.rs`, `autostart.rs`, `win.rs`), plus built-in catalogs under
  `crates/myuri/assets/` (`models.json`, `lobehub.json`).

## Commands

```sh
cargo test -p myuri-core    # seconds; no GPUI build
cargo test --workspace      # everything
cargo check --workspace     # compile-check the workspace
cargo build                 # target/debug/myuri.exe
cargo build --release       # target/release/myuri.exe
myuri help                  # full CLI list (check, preview, key, ask, image, models, mcp, settings, autostart, quit)
```

`myuri preview [text|image|files]` shows the panel with stand-in content and
reads nothing, so it is safe for checking layout. The real gesture and capture
paths need a person at the mouse; say so instead of claiming they were verified.

## Rules

- The hook callback never blocks: run the state machine, inject input, post
  messages. Windows silently removes a slow low-level hook.
- Never send Ctrl+C to a terminal, and never call UI Automation on Chromium or
  Firefox windows. Both rules live in `capture.rs` with their reasons.
- The clipboard is restored exactly or not touched at all. A copy shortcut
  answered only after its wait is undone for another 1.5 s (`LATE_COPY_MS`).
  A clipboard that cannot be set aside is left alone, and the log names the
  format that could not be read.
- A picture copied within the last 5 s (`FRESH_IMAGE_MS`) is offered without
  sending a copy shortcut, ahead of a selection only a shortcut could read.
  UI Automation text and Explorer selections still come first.
- Logs never contain captured content, only kinds and sizes.
- Configuration in `%APPDATA%\Myuri` includes `config.toml` and
  `assistants.toml`. Unknown keys and out-of-range values are errors. Files
  reload on save. Update the corresponding `DEFAULT_*` template when changing
  its schema and keep the default-equality tests passing. Settings edits go
  through `myuri-core/src/edit.rs` (`toml_edit` preserves comments; reordering
  must reset table positions).
- Each channel type has its own file and Windows credential target prefix.

  | Type | File | Credential target |
  | --- | --- | --- |
  | Chat | `providers.toml` | `Myuri/provider/<id>` |
  | Image | `image_providers.toml` | `Myuri/image/<id>` |
  | Speech | `speech_providers.toml` | `Myuri/speech/<id>` |

  The files can use the same IDs. Startup fills missing image and speech files
  from the legacy `providers.toml` and copies each corresponding chat secret
  when its target is empty. Verify migration with synthetic data in a temporary
  directory. Use fixture credentials and avoid reading or editing the real
  configuration during development.
- Log: `%LOCALAPPDATA%\Myuri\logs\myuri.log`. `[log] debug = true` adds timings.
- GPUI comes through `gpui-kit 0.10.0`, which pins `gpui-pre =0.3.12`; the
  `windows` crate stays at 0.58 to match it. Dev builds use `opt-level = 1`
  because GPUI is unusable unoptimized.

## Operational constraints

- The repository is public at `github.com/TheWiseWolfHolo/myuri`. Nothing
  personal goes into commits: no provider names, keys, paths or screenshots of
  the user's own setup. CI runs on every push; the manual Release workflow runs
  tests and uploads the Windows ZIP; a matching version tag publishes a release.
  The branch `local-history` holds pre-publication history and is never pushed.
- Only Chat Completions has been exercised against a real endpoint; Responses,
  Anthropic, and Gemini have unit tests only.
- The user runs an installed release binary outside the repository (not
  `dist/myuri.exe`). Rebuild into `target/` freely; replace the installed
  binary only after `myuri quit`, then restart it.
- To exercise UI without touching user data, run the debug build with `APPDATA`
  pointing at a scratch folder (quit the running instance first) and localhost
  fake servers for providers, MCP, and WebDAV.
- `tools/ui-probe.ps1` posts keys and clicks to Myuri's own windows and saves
  screenshots to `target/` (`-Drag x1,y1,x2,y2` in physical pixels). It pops
  windows on the user's screen: say so before using it, and close what it opened.
- Shell commands or heredocs longer than ~8 KB can be truncated on this machine:
  use the file tool or save a temporary patch script under `target/` and delete
  it after use.

## GPUI notes (gpui-kit 0.10.0)

- `gpui_kit::*` is GPUI itself; components are `gpui_kit::component::*`.
  Call `gpui_kit::init(cx)` once before using any component, and open windows
  that contain components with `gpui_kit::open_window`, which wraps the view
  in the `Root` the components need. The panel uses plain `cx.open_window`
  because it has no components. Settings pages with their own views (history,
  sync, tools) are entities held by `SettingsView` (`Tab::own_page`), and
  windows reach the main loop via `events::post`.
- Streaming Markdown: `cx.new(|cx| TextViewState::markdown("", cx))`, then
  `state.update(cx, |s, cx| s.push_str(chunk, cx))`; render with
  `TextView::new(&state)` from `component::text`. Math is parsed but not
  rendered; code highlighting is opt-in.
- Multi-line input: `TextareaState::new(window, cx).auto_grow(min, max)` with
  `Textarea::new(&state)`; single line is `InputState` / `Input`. Both emit
  `InputEvent::{Change, PressEnter { secondary, shift }, Focus, Blur}`; read
  the text with `.value()`.
- Theme: `component::theme::Theme::global_mut(cx)` has `colors`,
  `font_family`, `mono_font_family`, `font_size`, `radius`;
  `Theme::change(mode, None, cx)` switches light and dark.
- `WindowKind::PopUp` is topmost and stays off the taskbar. Raw `HWND` comes
  from `raw_window_handle::HasWindowHandle` on `Window`.
- Font families on this machine: `Anthropic Sans Text`, `Anthropic Serif Text`,
  `Anthropic Mono Web`, `Noto Sans SC`, `Noto Serif SC`.
