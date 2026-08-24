# Turbot

A small macOS menu bar app that helps you frame the exact right portion of your
screen before sharing it in Zoom or a Slack Huddle, so viewers get the crispest
possible view.

Turbot doesn't capture your screen itself — no app can make a window's
transparent areas show through to a screen-share capture, since capture only
ever sees a window's own pixels. Instead it gives you two things:

1. **A visual guide frame** — a borderless, click-through, always-on-top
   rectangle you size and position on your desktop. Use it as a ruler: drag
   Zoom's own **Share Screen → Advanced → Portion of Screen** handles to match
   it, or eyeball-align another window against it.
2. **Snap to Frame** — pick any running app from the dropdown and its window
   is instantly resized and moved to match the guide exactly, so you can then
   use Zoom's or Huddle's **Share Window** mode on a window that's already
   perfectly sized.

## Installing it

Turbot isn't notarized or code-signed (no Apple Developer account behind it),
so macOS Gatekeeper will refuse to open it the normal way the first time.

1. Get `Turbot.dmg` (from a [Release](../../releases) if one's published, or
   build it yourself — see [Development](#development) below).
2. Open the `.dmg` and drag **Turbot.app** into **Applications**.
3. Since the app is unsigned, a normal double-click will say it "can't be
   opened" or "is damaged." Instead, **Control-click (or right-click)
   Turbot.app → Open**, then confirm **Open** in the dialog. You only need to
   do this once — after that it launches normally, including via Spotlight.
4. On first use of **Snap Now**, macOS will ask for Accessibility permission
   — see [Accessibility permission](#accessibility-permission) below.

## Why size matters

- Screen/window capture always operates in **physical pixels**, while the
  guide's width/height fields are in **points**. On a Retina display (2x),
  a 960×540pt guide captures at exactly 1920×1080px.
- Matching a real call resolution (720p, 1080p, or 4K) avoids extra
  downscaling or upscaling blur. The size badge in the control panel tells
  you whether your current selection is too small, a good match, or oversized.
- A 16:9 guide avoids letterboxing in viewers' video tiles.

## Using it

1. Launch Turbot — a small control panel window opens, and a status icon
   appears in the menu bar.
2. Pick your display, an aspect ratio (or "Free"), and a size — or click one
   of the 720p / 1080p / 4K presets.
3. Click **Show Guide** to drop the frame onto your screen. It updates live
   as you keep adjusting size/aspect/display, so you don't need to re-click
   Show Guide after the first time.
4. Either:
   - Align Zoom's own portion-share handles to the guide, or
   - Pick the app you want to share from the dropdown and click **Snap Now**
     to resize its window to match instantly, then share that window.
5. The menu bar icon gives you quick access to **Show Turbot**, **Show
   Guide**, **Hide Guide**, and **Quit** without needing the control panel
   in front.

## Accessibility permission

Snapping another app's window requires macOS Accessibility permission (it's
implemented via AppleScript/System Events window resizing, not a hidden or
invasive API). The first time you use Snap, if permission hasn't been granted
yet, Turbot shows a banner with an **Open Settings** button that takes you
straight to **System Settings → Privacy & Security → Accessibility**. Enable
Turbot there and try Snap again.

## Development

Requires Node.js, Rust, and Xcode Command Line Tools.

```bash
npm install
npm run tauri dev    # run in development
npm run tauri build  # produce Turbot.app and Turbot.dmg
```

The build lands in `src-tauri/target/release/bundle/macos/Turbot.app` and
`src-tauri/target/release/bundle/dmg/Turbot_<version>_aarch64.dmg`.

The project is two Tauri windows sharing one Rust backend:

- `index.html` / `src/main.ts` — the control panel.
- `overlay.html` / `src/overlay.ts` — the click-through guide frame.
- `src-tauri/src/monitors.rs` — display detection.
- `src-tauri/src/snap.rs` — Accessibility permission check and window
  snapping via AppleScript.
- `src-tauri/src/tray.rs` — the menu bar icon and its menu.

macOS only — it relies on macOS-specific window transparency and Accessibility
APIs throughout.
