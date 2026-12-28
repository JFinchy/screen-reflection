# Screen Reflection

A small macOS menu bar app that lets you frame a portion of your screen and
share *just that zone* — as a real, live window — instead of your whole
display or one fixed app window. Built for Slack Huddle, which (unlike Zoom)
has no native "share a portion of the screen" option.

It gives you three things:

1. **A visual guide frame** — a red-bordered, always-on-top rectangle you
   drag and resize on your desktop. Grab anywhere on the border to move it,
   or a corner to resize (and change its aspect ratio) freely. The center is
   genuinely click-through — only the thin border strips are interactive, so
   you can still scroll and click whatever's underneath.
2. **Live mirroring** — click **Start Mirroring** and the framed zone is
   captured live into a "Screen Reflection" window. Share *that* window in
   Slack (or Zoom, Meet, anything with a "Share Window" mode) and drag any
   app you like in and out of the zone on your real screen — the shared
   window keeps reflecting whatever's inside it.
3. **Snap to Frame** — pick any running app from the dropdown and its window
   is instantly resized and moved to match the guide exactly, useful when you
   want to share that app's own window directly instead of the live mirror.

## Installing it

Screen Reflection isn't notarized or code-signed (no Apple Developer account
behind it), so macOS Gatekeeper will refuse to open it the normal way the
first time.

1. Get the `.dmg` (from a [Release](../../releases) if one's published, or
   build it yourself — see [Development](#development) below).
2. Open the `.dmg` and drag **Screen Reflection.app** into **Applications**.
3. Since the app is unsigned, macOS Gatekeeper will block it on first launch.
   - **macOS 15 (Sequoia) and later:** try to open **Screen Reflection.app**
     once, dismiss the warning, then go to **System Settings → Privacy &
     Security**, scroll down, and click **Open Anyway**.
   - **Older macOS:** **Control-click (or right-click) Screen Reflection.app
     → Open**, then confirm **Open** in the dialog.

   You only need to do this once — after that it launches normally, including
   via Spotlight.
4. The first time you use **Snap Now** or **Start Mirroring**, macOS will ask
   for Accessibility or Screen Recording permission respectively — see
   [Permissions](#permissions) below.

## Why size matters

- Screen/window capture always operates in **physical pixels**, while the
  guide's width/height fields are in **points**. On a Retina display (2x),
  a 960×540pt guide captures at exactly 1920×1080px.
- Matching a real call resolution (720p, 1080p, or 4K) avoids extra
  downscaling or upscaling blur. The size badge in the control panel tells
  you whether your current selection is too small, a good match, or oversized.
- A 16:9 guide avoids letterboxing in viewers' video tiles.

## Using it

1. Launch Screen Reflection — a small control panel window opens, and a
   status icon appears in the menu bar.
2. Pick your display, an aspect ratio (or "Free"), and a size — or click one
   of the 720p / 1080p / 4K presets.
3. Click **Show Guide** to drop the frame onto your screen. It updates live
   as you keep adjusting size/aspect/display, so you don't need to re-click
   Show Guide after the first time. You can also drag it around or resize it
   by hand directly on the border — the control panel's fields sync to match
   (switching to "Free" aspect if the drag no longer matches a locked ratio).
4. Pick one:
   - Click **Start Mirroring** to open the live "Screen Reflection" window
     and share *that* in Slack — drag whatever apps you want in and out of
     the framed zone on your real screen, and the shared window follows
     along, including as you keep dragging/resizing the guide itself.
   - Align Zoom's own portion-share handles to the guide instead.
   - Pick an app from the dropdown and click **Snap App to Guide** to resize
     its window to match the guide exactly, then share that window directly.
   - Or click **Fit Guide to App** to do the reverse — move and resize the
     guide to match wherever that app's window already is, instead of
     moving the app.
5. The menu bar icon gives you quick access to **Show Controls**, **Show
   Guide**, **Hide Guide**, and **Quit** without needing the control panel
   in front.
6. If a newer version is available, a banner with an **Update Now** button
   appears automatically — click it to download, install, and relaunch.

## Permissions

**Accessibility & Automation** — Snapping another app's window needs both
**Accessibility** and **Automation** (for **System Events**, implemented via
AppleScript window resizing rather than a hidden or invasive API). The first
time you use Snap, macOS will prompt for Automation access (manageable in
**System Settings → Privacy & Security → Automation**). If Accessibility
permission hasn't been granted yet, a banner with an **Open Settings** button
takes you straight to **System Settings → Privacy & Security →
Accessibility**. Enable Screen Reflection there and try Snap again.

**Screen Recording** — Live mirroring needs this (via Apple's
ScreenCaptureKit). The first time you click **Start Mirroring**, if
permission hasn't been granted yet, a banner takes you to **System Settings
→ Privacy & Security → Screen & System Audio Recording**. Enable Screen
Reflection there and click Start Mirroring again.

## Development

Requires Node.js, Rust, and Xcode Command Line Tools.

```bash
npm install
npm run tauri dev    # run in development
npm run tauri build  # produce Screen Reflection.app and its .dmg
```

Capture and encoding code is optimized in both development and release builds;
use the release app for representative performance testing.

For local permission testing, sign the app with a stable local code-signing
identity from your keychain (for example, via a Tauri `--config` override that
sets `bundle.macOS.signingIdentity`). Unsigned or ad-hoc rebuilds get a new
binary hash each time, so macOS treats each one as a different app for Screen
Recording permission and repeatedly prompts—or keeps an old enabled entry
that does not apply. Do not commit a personal signing identity to the repo.

The build lands in `src-tauri/target/release/bundle/macos/Screen Reflection.app`
and `src-tauri/target/release/bundle/dmg/Screen Reflection_<version>_aarch64.dmg`.

The project is seven Tauri windows (control panel + four border-strip windows
forming the guide's outline + the live mirror) sharing one Rust backend:

- `index.html` / `src/main.ts` — the control panel.
- `overlay.html` / `src/overlay.ts` — one border-strip window; which edge it
  is (top/bottom/left/right) is read from its own window label at runtime.
- `mirror.html` / `src/mirror.ts` — the live mirror window; a native
  `AVSampleBufferDisplayLayer` renderer on macOS 14+, with the compressed-frame
  canvas preserved underneath for older systems and runtime fallback. JPEG
  mode uses one-frame backpressure so rendering cannot build up a latency
  backlog.
- `src/frame.ts` — shared geometry math and the four-window positioning logic
  used by both the control panel and the border strips.
- `src-tauri/src/monitors.rs` — display detection.
- `src-tauri/src/snap.rs` — Accessibility permission check and window
  snapping via AppleScript.
- `src-tauri/src/capture.rs` — Screen Recording permission check and the
  ScreenCaptureKit capture pipeline (crops to the guide's zone, caps oversized
  captures, and either enqueues original samples for native rendering or
  JPEG-encodes frames for the acknowledged canvas fallback).
- `src-tauri/src/native_mirror.rs` — main-thread native view/layer ownership
  and the synchronized, generation-checked native renderer interface.
- `src-tauri/src/tray.rs` — the menu bar icon and its menu.

macOS 12.3+ only (ScreenCaptureKit's own minimum) — it relies on macOS-specific
window transparency, Accessibility, and screen-capture APIs throughout. Native
sample-buffer rendering is used on macOS 14+; macOS 12.3–13 and native runtime
failures use the JPEG canvas path.

### Known limitations

Although `screencapturekit` advertises macOS 12.3 support, version 8.0.1's Swift
bridge declares macOS 13 in `Package.swift`. Actual macOS 12.3 runtime support
therefore remains unverified.

Linking against `screencapturekit`'s Swift bridge with bare Xcode Command
Line Tools (no full Xcode.app) needs an explicit linker search path and a
raised deployment target — both are already set in `.cargo/config.toml` at the
repository root so root Cargo commands and Tauri builds use the same settings.

## Releasing an update

Screen Reflection checks
`https://github.com/JFinchy/screen-reflection/releases/latest/download/latest.json`
on startup. To ship a version that shows up there:

1. Bump `version` in `src-tauri/tauri.conf.json` (and `package.json`).
2. Build with the signing key available:
   ```bash
   export TAURI_SIGNING_PRIVATE_KEY=~/.tauri/screen-reflection-updater.key
   export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=$(cat ~/.tauri/screen-reflection-updater.key.password)
   npm run tauri build
   ```
   This produces `Screen Reflection.app.tar.gz` + `.sig` (for the updater)
   alongside the usual `.dmg`, under `src-tauri/target/release/bundle/`.
3. Write a `latest.json` manifest (version, notes, `pub_date`, and the
   `darwin-aarch64` platform entry with the `.tar.gz` download URL and the
   contents of the `.sig` file as `signature`).
4. Create a GitHub release for the new tag and upload the `.dmg`,
   `.app.tar.gz`, and `latest.json` as release assets.

The private key lives at `~/.tauri/screen-reflection-updater.key` (outside
the repo — never commit it). Losing it means existing installs can no
longer verify future updates.

## License

MIT — see [LICENSE](LICENSE).
