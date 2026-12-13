# Handoff: Screen Reflection — native mirror work

**Audience:** a fresh reviewer/implementer agent (originally prepared for a Gemini agent).
**Repo:** `JFinchy/screen-reflection`, branch `turbot` (synced with `origin/turbot`).
**Machine context:** macOS 26.2, Apple Silicon, Command Line Tools only (no full Xcode), 3600×2338 @2x primary display.

---

## 1. The goal

Screen Reflection is a small macOS menu-bar app that lets the user share **just a framed zone of their screen** in Slack Huddle (which, unlike Zoom, has no native "share a portion of the screen" mode), and in any other app with a "Share Window" mode.

Core features:

1. **Guide frame** — a red-bordered, always-on-top rectangle the user drags/resizes on the desktop. Only the thin border strips are interactive; the center is click-through.
2. **Live mirror** — clicking *Start Mirroring* captures the framed zone live into a window titled "Screen Reflection", which the user shares in Slack. Dragging apps in/out of the zone on the real screen updates the shared window.
3. **Snap to Frame / Fit Guide to App** — resize a target app's window to match the guide, or vice versa (Accessibility/AppleScript based).

**The user's quality bar:** the mirrored share must feel *seamless* — smooth motion, low latency, no stutter, no freeze, no black frames. The original implementation (below) stuttered badly ("the screen would stutter out of control"), which is what kicked off this entire body of work.

### Ultimate goal: emulate Zoom's "share a portion of your screen" — inside Slack

Zoom's portion-share captures the region internally and encodes it straight into the call's video track. There is no intermediate window. The end goal here is the same user experience *inside Slack*, which exposes no region-share API — so any implementation is emulating that architecture from the outside.

The current implementation emulates it with a **mirror window**: capture the region, display it in a window, and let Slack's normal window-share capture that window. That works today with no special entitlements, but it is structurally different from Zoom's approach, with known costs:

- **Self-capture recursion** — if the mirror window overlaps the guide, it captures itself, producing nested/multiple renderings of the replay (user-reported; see §6.1).
- **Occlusion fragility** — frame presentation can stall when the mirror window is covered by other windows (observed during testing, entangled with the bugs in §5).
- **Double encode** — we capture, then Slack captures our window and encodes again: stacked latency/CPU.
- **Window-management UX** — the user must place/keep visible a window whose only job is to be captured.

The leading alternative to evaluate is a **virtual camera** (macOS Camera Extension, the modern successor to DAL plug-ins, as used by OBS Virtual Camera): the app registers a virtual webcam fed by ScreenCaptureKit frames, and the user selects it in Slack Huddle's camera picker. That eliminates recursion, occlusion, and double-encode in one stroke and is the closest analogue to Zoom's internal pipeline. Costs: system-extension deployment, entitlements, signing/notarization, and a user approval step in System Settings. A **virtual display** (DeskPad-style, private `CGVirtualDisplay` APIs; Slack would share it as a screen) is a third option to weigh.

**Open architectural question for the reviewer (§7):** is the mirror window the right long-term emulation of Zoom portion-share for Slack, or should this move to a virtual camera (or virtual display)? The current mirror approach is the pragmatic v1; the virtual-camera route is the candidate end-state. A concrete recommendation with tradeoffs — not a rubber stamp — is explicitly requested.

---

## 2. Current architecture (as of `b44dd36`)

Tauri 2 app: Rust backend (`src-tauri/`), TypeScript webviews (`src/`), 7 windows (control panel, 4 guide border strips, mirror, + tray).

Capture pipeline, two modes selected per session:

- **Native mode (macOS 14+):** ScreenCaptureKit (`screencapturekit` crate 8.0.1) captures a display `sourceRect` → BGRA IOSurface-backed `CMSampleBuffer`s → retimed to host clock + `DisplayImmediately` attachment → enqueued **directly** into an `AVSampleBufferDisplayLayer`'s `AVSampleBufferVideoRenderer`. The layer is the backing layer of a native `NSView` host added as a sibling **above** the mirror window's WKWebView. No CPU pixel work, no IPC in the frame path.
- **JPEG fallback (macOS 12.3–13, or native runtime failure):** BGRA→RGB conversion → JPEG encode → raw bytes over a Tauri `Channel` → `createImageBitmap` → canvas, with a **one-frame paint acknowledgement** end-to-end backpressure gate. The canvas lives *underneath* the native host; detaching the host reveals it.

Other key pieces:

- Capture is **15 fps, queueDepth 8** in both modes (see §5 for why).
- Sessions are **generation + request-ID scoped** end-to-end (Rust state, frontend gate in `src/mirrorRequestGate.ts`, tests in `tests/mirrorRequestGate.test.ts`). Stale completions/errors/ACKs from superseded sessions are ignored.
- Region changes **restart the capture session** instead of calling `update_configuration` (see §5.4). Near-identical regions (≤2pt jitter) skip work entirely. Failed restarts now invalidate, hide the mirror window, and emit `mirror-error` rather than leaving a black window open; restarts also avoid stealing keyboard focus (`focus_mirror = false`), and `find_display` matches by guide center with largest-overlap fallback.
- `PreparedCapture::new` excludes Screen Reflection's own process via `with_excluding_applications` matched by `std::process::id()` (with an own-PID `with_excluding_windows` fallback) so the mirror window, guide strips, and control panel are excluded from capture, and rejects degenerate `<32pt` regions.
- Clicking **Start Mirroring** when the guide is hidden auto-shows the guide first; `readFrameRect()` returns `null` when the guide is hidden or collapsed (`<= BORDER * 2`).
- `src-tauri/src/native_mirror.rs` attaches the backing layer before `setWantsLayer(true)` per Apple's layer-hosting contract.
- `src-tauri/src/snap.rs` checks Accessibility via `AXIsProcessTrusted()`, queries `SCShareableContent` first for `list_target_windows` and `get_window_bounds` (eliminating the 6.7s `osascript` startup stall and letting **Fit Guide to App** work without Accessibility), and falls back to `System Events` when needed.
- Persistent diagnostics log to `~/Library/Logs/Screen Reflection/screen-reflection.log` (`src-tauri/src/diag.rs`, plus `log_frontend` Tauri command) as well as `stderr`.
- **UI & icons:** Redesigned control panel (`index.html`, `src/styles.css`, `src/main.ts`, `372×580` in `tauri.conf.json`) as a Compact Studio HUD (adaptive dark/light, hero Start/Stop CTA with timer, header Guide toggle + Ready/Live pill, Capture Zone card with live pixel telemetry, Match App card with Fit Guide / Snap App), upgraded guide overlay (`overlay.html`, `src/overlay.css`, `src/overlay.ts`: contrast halo, corner L-caps, frosted dimension pill, coral→emerald live state), and updated macOS squircle `icon.icns` / PNGs / `tray-icon.png` / `src/assets/app-icon.png`. Closing Controls hides `"main"` instead of destroying it, and macOS `RunEvent::Reopen` (Dock icon click) always unminimizes, shows, and focuses Controls.
- A first-frame **watchdog** (in-callback check + a timer thread) restarts a session on the JPEG path if the native renderer produces no frame within ~2.5s of stream start.
- Native UI objects (`NSView`, display layer, renderer) are **main-thread-only**, owned in a `thread_local!` in `src-tauri/src/native_mirror.rs`. The SCK callback thread touches only a mutex-guarded raw renderer pointer (`RendererAccess`, narrowly `unsafe Send` justified by Apple's documented background-enqueue contract for `sampleBufferRenderer`).
- Guide geometry sync uses a 200ms trailing debounce in `src/main.ts` (one in flight, bounded retries with backoff) so dragging the guide border waits for drag-settle before restarting SCK.

Key files: `src-tauri/src/capture.rs` (sessions/lifecycle), `src-tauri/src/native_mirror.rs` (native rendering), `src/mirror.ts` (canvas fallback + request handling), `src/main.ts` (control panel), `src/mirrorRequestGate.ts`, `src/frame.ts`, `src-tauri/tauri.conf.json`.

---

## 3. What was changed, commit by commit

Base: `dafadf0` (Kimi's app, JPEG mirror via base64 events at full Retina resolution, no backpressure — this stuttered badly).

| Commit | What | Why |
|---|---|---|
| `4bd52c4` | **WIP checkpoint where Kimi left off.** Native `AVSampleBufferDisplayLayer` implementation (new `native_mirror.rs`), generation-owned sessions, fresh-JPEG-session fallback, pinned `objc2` 0.6.4 / framework crates 0.3.2, Cargo config moved to repo root, `bundle.macOS.minimumSystemVersion = 12.3`. The implementing agent hit an OpenCode Go usage limit mid-task; this checkpoint preserved its partial work before the orchestrator took over. | User-approved pivot from JPEG pipeline to native rendering (GPUI was considered and rejected — see §6). |
| `0d54e3b` | Lifecycle race fixes from independent review: request-ID-scoped start/stop completions and errors, awaiting real Rust start before showing "Mirroring", toggle disabling during transitions, request-scoped JPEG channel/ACKs, terminal SCK error delegate cleanup, bounded region-update retries, tests. | Review found start/stop races where UI could report "Mirroring" while nothing ran, and stale errors could reset newer sessions. |
| `e124cd0` | README: stable local signing note for Screen Recording permission testing. | See §5.1. |
| `313fd9b` | **Black-mirror fix:** retime samples to `CACurrentMediaTime()`, accept image-bearing frames regardless of `frame_status` (see §5.2), `make_data_ready()` attempt, layer autoresizing + frame sync. | Native mirror was permanently black. |
| `1abf74a` | Watchdog/locking hardening: watchdog anchored at `start_capture`, timer-based watchdog for callback-less streams, `requiresFlush` handled before `Failed` status, validation moved outside renderer mutex, retime failures counted (fatal at 5), `sync_layer_frame` clones retained handles before AppKit calls. | Independent review of `313fd9b`. |
| `750ac77` | `queueDepth(1)` → `8` (Apple's default). | Depth 1 starved delivery (only 1 callback ever arrived in live testing). |
| `b44dd36` | **Restart-on-region-change:** skip near-identical regions; real changes tear down and restart the session with a fresh filter/config instead of `update_configuration`. Native samples marked `DisplayImmediately`. | `update_configuration` stalled the stream after a few frames (see §5.4) — the post-start reconcile alone was enough to freeze every session. |

Process note: most implementation was delegated to sub-agents with independent review sub-agents between stages; the orchestrator took over direct implementation for the debugging rounds in §5.

---

## 4. Current verified state

- `cargo test`: 9 passed (3 existing + 3 self-capture exclusion tests + 1 center/overlap display selection test + 2 `snap` target window frame selection tests). `npm test`: 4 passed. TypeScript/Vite build: clean.
- Signed app bundle builds via `npm run install:local`, `codesign --verify` passes, and `/Applications/Screen Reflection.app` is reinstalled with the same local signing identity (preserving the Screen Recording TCC grant) — including the new app/tray icons, Studio HUD control panel, upgraded guide overlay, SCK-first `Fit Guide` & app list, 200ms drag-restart debounce, and persistent logging (`~/Library/Logs/Screen Reflection/screen-reflection.log`).
- **Live-verified on this machine (as of `b44dd36` + earlier log run):** native mirror (`370/370` frames, `0` drops), auto-show guide, and self-capture exclusion (`Applications(1) [Screen Reflection]`) all ran cleanly; new UI, icons, SCK `Fit Guide`, 200ms drag debounce, and Dock-icon Reopen Controls behavior are installed to `/Applications/Screen Reflection.app` for live verification.
- Not yet verified by the user in an actual Slack share for smoothness/latency feel. Still 15 fps.

---

## 5. Root causes found (hard-won; don't re-derive)

### 5.1 Screen Recording permission kept re-prompting — stale TCC identity
The app is unsigned/ad-hoc locally. macOS TCC keys grants to bundle ID + code requirement; for ad-hoc "linker-signed" binaries that requirement is the **exact CDHash of that binary**, and the identifier is a random per-build `screen_reflection-<hash>`. Every rebuild silently invalidated the grant while Settings still showed the old entry enabled (and `+` refused a "duplicate"). Fix used here: build with the machine's existing local signing identity via a Tauri `--config` override (`bundle.macOS.signingIdentity`), giving a stable requirement `identifier "com.jacobfinch.screen-reflection" and certificate leaf = H"…"`, install to `/Applications`, reset the stale TCC record once (`tccutil reset ScreenCapture com.jacobfinch.screen-reflection`). **The identity name is personal to this machine — do not commit it.** Unsigned rebuilds (`--no-sign`) will break the grant again; README now warns about this.

### 5.2 Black native mirror — two stacked causes
1. `screencapturekit` 8.0.1's `frame_status()` returns `None` for real samples on macOS 26 (attachment parsing mismatch). The first native implementation required `Started|Complete`, so **every frame was silently dropped**. Fix: only drop `Blank/Suspended/Stopped` (and `Idle` after the first frame); treat `None` as candidate if it has an image buffer.
2. Timestamp handling: samples are retimed to `CACurrentMediaTime()` before enqueue (µs timescale). Also discovered `apple-cf`'s `CMTime::is_indefinite()` tests flag bit `0x2`, which is actually `HasBeenRounded` — the validator now checks raw CoreMedia flag bits (Valid `0x1`, implied mask `0x1c`) directly. `CMTime::from_seconds(..., 1_000_000_000)` also misbehaved; µs timescale is used.

### 5.3 Stream stalls after a few frames — `queueDepth(1)`
With depth 1, SCK delivered exactly one callback then nothing, regardless of motion. Depth 8 (Apple default) restored delivery. Consumers drop frames rather than backlog (renderer-not-ready drop; JPEG ACK gate), so steady-state latency is unaffected.

### 5.4 Post-start freeze — `update_configuration` stalls the stream
The post-start reconcile in `main.ts` called `update_mirror_region`, which called `SCStream.update_configuration()`. Live logging showed callbacks stop immediately after that call (even with identical config). Disabling region updates made callbacks flow continuously. **Root cause inside SCK/crate is unresolved** — workaround in `b44dd36`: near-identical regions skip reconfiguration; real changes restart the session (new filter+config). Open question whether the stall also occurs for later (non-startup) updates — the restart approach sidesteps it entirely.

### 5.5 Lifecycle races (fixed in `0d54e3b`)
Start/stop completion was reported on event *delivery*, not actual Rust start; stop could overtake start; stale errors reset newer UI; JPEG ACKs/channel frames weren't session-scoped; terminal SCK errors froze the UI. All fixed with request-ID scoping + a frontend gate + tests.

### 5.6 Build/target pitfalls
- Cargo config discovery is from the working directory: `src-tauri/.cargo/config.toml` was silently ignored when running Cargo from repo root (missing Swift rpath → test binary abort; also wrong deployment target). Moved to repo-root `.cargo/config.toml`.
- Tauri defaulted `LSMinimumSystemVersion` to 10.13; now explicitly 12.3. Note `screencapturekit` 8.0.1's Swift bridge itself declares macOS 13 despite the crate advertising 12.3 — **actual 12.3 runtime support is unverified**.

---

## 6. Open issues / next steps

1. **Multiple/recursive renderings of the mirror in itself + hidden-guide/black-screen fixes (implemented in working tree and installed to `/Applications/Screen Reflection.app`, pending live verification).** `PreparedCapture::new` excludes Screen Reflection's own `SCRunningApplication` by `std::process::id()`; `readFrameRect()` checks visibility/minimum bounds and `startMirroring()` auto-shows the guide if hidden; failed `update_mirror_region` restarts hide the mirror and emit `mirror-error`; `native_mirror::attach` calls `setLayer` before `setWantsLayer(true)`. Live-test overlap, auto-show, and snap app discovery, and inspect `~/Library/Logs/Screen Reflection/screen-reflection.log` if anything misbehaves.
2. **Smoothness in a real Slack share is unproven.** Still 15 fps by design (one variable at a time). Next experiment: 30 fps native path, measuring CPU, WindowServer cost, latency. 60 fps unlikely to help Slack.
3. **Region-change restart friction (200ms trailing drag-debounce implemented, pending live feel check).** `src/main.ts` now debounces `update_mirror_region` to 200ms of drag-settle instead of firing every 50ms mid-drag. Revisit `update_configuration` root cause with a minimal repro against macOS 26 only if drag-settle restarts still feel intrusive.
4. **Judge the architecture (see §7)** — this is the main thing the next agent is being asked to challenge.
5. Cross-display guide moves: restart path recreates the filter for the display under the guide, so this should now work; needs a live two-display test.
6. macOS 12.3–13: JPEG fallback only; `update_configuration` unavailable there (crate gates it to 14+), but region changes now restart, which should cover it. Untested on old OS versions; also see the `screencapturekit` 12.3-vs-13 discrepancy in §5.6.
7. Distribution: local builds use `createUpdaterArtifacts:false` + local signing identity override. The updater/notarization story for real releases is unchanged from README (signing key outside repo).

---

## 7. The prompt for the reviewing agent

Paste-ready prompt used for the handoff:

> You are reviewing the Screen Reflection macOS app in this repo (branch `turbot`, see `HANDOFF.md` for full context). The goal is a live mirror of a framed screen region that feels seamless when shared in Slack — smooth, low-latency, never frozen/black.
>
> The current approach: ScreenCaptureKit (Rust crate 8.0.1) → BGRA IOSurface samples → retime + `DisplayImmediately` → `AVSampleBufferVideoRenderer` on a layer hosted above the Tauri WKWebView, 15 fps, queueDepth 8, JPEG/canvas fallback, session restart on region change. This was reached empirically after the original JPEG/base64 pipeline stuttered, through several live-debugged failures documented in `HANDOFF.md` §5.
>
> **Your job is not to rubber-stamp this. Critically evaluate whether we are taking the absolute best approach**, for example:
> - **End-state architecture:** the ultimate goal is emulating Zoom's "share a portion of your screen" inside Slack (see `HANDOFF.md` §1). Is the mirror-window emulation the right long-term design, or should this become a **virtual camera** (macOS Camera Extension feeding Slack's camera picker, OBS-style) or a **virtual display**? Weigh recursion/self-capture, occlusion stalls, double-encode latency/CPU, window-management UX, entitlements/signing/notarization friction, and distribution to a non-technical user. Give a clear recommendation: keep mirror window, move to virtual camera, virtual display, or hybrid — and the first concrete prototype step.
> - Is `AVSampleBufferDisplayLayer`/`AVSampleBufferVideoRenderer` the right display path, versus `CAMetalLayer` drawing IOSurfaces directly, versus letting ScreenCaptureKit present via a window-scoped filter, or another mechanism entirely?
> - Is `SCStream` with display + `sourceRect` the right capture shape, versus window-filter capture, a virtual display, or a different capture API?
> - Is Tauri/WKWebView hosting a native layer the right shell, versus a fully native AppKit/SwiftUI app or GPUI (considered and rejected earlier — challenge that rejection)?
> - Are the workarounds (retiming, `DisplayImmediately`, restart-instead-of-`update_configuration`, queueDepth 8, 15 fps, watchdog-to-JPEG) the best tradeoffs, or are they masking a cleaner root-cause fix?
> - How should the mirror-capturing-itself recursion (multiple nested renderings) be solved — filter exclusion, window placement, or something structural?
> - What would you change first, what would you explicitly keep, and what experiment would you run to measure smoothness/latency in a real Slack share?
>
> Read the code (`src-tauri/src/capture.rs`, `src-tauri/src/native_mirror.rs` especially), check the commit history for rationale, and be concrete: file/line references, alternatives with tradeoffs, and a prioritized plan. Flag anything in `HANDOFF.md` you think is wrong or under-justified.

---

## 8. Build / test cheat sheet

```bash
# Tests (from repo root — .cargo/config.toml at root is load-bearing, see §5.6)
cargo test --manifest-path src-tauri/Cargo.toml
npm test
npm run build

# Unsigned/plain bundle (breaks the Screen Recording grant identity — see §5.1)
npm run tauri build -- --bundles app --no-sign

# Local signed build + install to /Applications that PRESERVES the grant on
# this machine (uses MACOS_SIGNING_IDENTITY or auto-detects a single local
# Keychain identity — never commit a personal identity):
npm run install:local
# Add -- --reset-tcc once if replacing an older ad-hoc build's stale TCC row:
npm run install:local -- --reset-tcc

# Equivalent manual signed build + verify:
npm run tauri build -- --bundles app --config '{"bundle":{"createUpdaterArtifacts":false,"macOS":{"signingIdentity":"<Local Signing Identity>"}}}'
codesign --verify --deep --strict "src-tauri/target/release/bundle/macos/Screen Reflection.app"
```

Notes: `scripts/find-identity` equivalent is `security find-identity -v -p codesigning`. After any unsigned rebuild, the grant must be reset (`tccutil reset ScreenCapture com.jacobfinch.screen-reflection`) and re-added for the exact binary launched. Launch the `/Applications` copy, not bare `target/` binaries, when testing permissions. Persistent logs (Rust + frontend) are written to `~/Library/Logs/Screen Reflection/screen-reflection.log` (and rotated to `screen-reflection.prev.log` at 2 MiB), as well as echoed to `stderr`.

---

## Appendix: external review (Gemini, 2026-12-13)

Obtained via Gemini CLI (read-only/plan mode) against this handoff + `capture.rs`/`native_mirror.rs`. Key points:

- **End-state recommendation: keep the mirror window, fix its flaws.** Rationale: Slack treats camera feeds differently from screen shares — webcam tracks are compressed harder, resolution-capped, and tuned for faces, which would likely make shared code/text blurry in a Huddle. The mirror window rides Slack's screen-share path, preserving text clarity, with public APIs and no system-extension distribution friction. Virtual display would match screen-share semantics without double-encode but leans on private `CGVirtualDisplay` APIs (fragility). *Verify the webcam-compression claim empirically before relying on it.*
- **Recursive renderings — root cause & fix:** `PreparedCapture::new` builds the filter with `.with_excluding_windows(&[])`. Fix: fetch own-PID windows from `SCShareableContent` (`std::process::id()`) and pass them to `with_excluding_windows`, making the mirror/guide transparent to capture. Highest-ROI next fix.
- **`update_configuration` stall revisited:** Gemini hypothesizes the stall is the renderer holding sample buffers/IOSurfaces, starving SCK's pool — and suggests testing `flush()` on the renderer immediately before `update_configuration` to force release, instead of (or before) the restart workaround. Worth an experiment; note our DisplayImmediately change already targets surface release, yet the stall reproduced around update calls.
- **Occlusion stalls:** if the mirror window is fully occluded, CoreAnimation may pause the display layer's presentation loop (frozen for Slack viewers). Suggested investigation: whether a pure `CAMetalLayer` presenting IOSurfaces directly bypasses occlusion suspension.

---

## 9. Pitfalls encountered — do not repeat these

Hard-won lessons from the debugging rounds (§5). Each of these burned significant time:

1. **Unsigned rebuilds silently invalidate Screen Recording permission.** Ad-hoc/linker-signed binaries get a new CDHash (and random `screen_reflection-<hash>` identifier) per build; macOS TCC then ignores the existing enabled Settings row, re-prompts every time, and the `+` picker refuses to add a "duplicate" same-bundle-ID app. Fix: stable local signing identity + canonical install path (`/Applications`) + one-time `tccutil reset`. Never test permissions with bare `target/` binaries.
2. **Never launch the app while the Mac is locked/asleep.** The instance starts but its webviews are suspended: UI stuck on "Starting…" forever, windows land on an unreadable Space. Relaunch fresh after unlock instead of debugging the zombie.
3. **`frame_status()` lies by omission.** `screencapturekit` 8.0.1 returns `None` for frame status on macOS 26 samples. Gating enqueue on `Started|Complete` silently drops *every* frame (black mirror, no error, no fallback). Only drop `Blank/Suspended/Stopped` (and `Idle` after first frame).
4. **`apple-cf`'s `CMTime::is_indefinite()` tests the wrong flag bit** (`0x2` = HasBeenRounded; real Indefinite is `0x10`). It rejects ordinary rounded timestamps. Validate raw CMTime flags (Valid `0x1`, implied-value mask `0x1c`) and use a µs timescale for host-time conversion.
5. **`queueDepth(1)` starves the stream.** Exactly one callback ever arrives. Use depth 8 (Apple default); consumers must drop frames when busy instead of relying on a tiny queue for latency.
6. **`update_configuration` stalls delivery.** Called right after start (our post-start reconcile), callbacks stopped after ~3 frames every session; with it disabled, callbacks flowed continuously. Workaround in place: tolerance-based skip + session restart. Also beware exact-float region equality as a skip condition — guide reads round differently (y=314 vs 315) and silently defeat the skip; compare with tolerance.
7. **Cargo config discovery is cwd-based.** `src-tauri/.cargo/config.toml` is ignored when running Cargo from the repo root (Swift rpath missing → test binary aborts with `libswift_Concurrency` not loaded; wrong deployment target). The config now lives at the repo root — don't move it back. Related trap: a "passing" `cargo test` whose lib tests pass while the bin test target aborts during dyld load. Check exit status and that *all* targets ran.
8. **Tauri silently targets macOS 10.13** unless `bundle.macOS.minimumSystemVersion` is set (now 12.3). Separately, `screencapturekit` 8.0.1's Swift bridge declares macOS 13 despite the crate advertising 12.3 — don't claim 12.3 support from a successful build.
9. **Occlusion invalidates tests.** ScreenCaptureKit only delivers frames on visible pixel changes. Wiggling a window that is behind a fullscreen app, or behind the mirror window itself, changes nothing and looks exactly like a frozen stream. For valid tests: bring the moving window frontmost, inside the guide, and move the mirror window out of the guide. Likewise, a mirror window overlapping the guide captures itself (recursion + endless change-driven frames).
10. **The native layer's opaque black background makes "no video" indistinguishable from "black video."** Always instrument (callback counts, enqueue counts, drop reasons) when diagnosing a black/frozen mirror; don't guess from appearance.
11. **`objc2` AppKit/AVFoundation types are `!Send + !Sync`.** Never store `Retained<NSView>`/layer/renderer in Tauri managed state or capture them in the SCK callback. Ownership model: main-thread `thread_local!` owner + mutex-guarded raw pointer for the callback (~`RendererAccess`). Also: `AppHandle::run_on_main_thread` *queues* work — synchronously waiting on it from the main thread deadlocks. Current Tauri commands already run on the main thread; rely on that explicitly.
12. **Tauri `Channel` delivers into the invoking webview's context**, and payloads >1KiB take a fetch round-trip (not zero-copy). The mirror window must invoke `start_mirror` itself. For the JPEG path, an end-to-end paint ACK gate is essential — without it the webview IPC queue grows unboundedly and latency runs away (the original stutter bug).
13. **Finder-launched apps lose `eprintln!`.** For diagnostics, launch the bundled executable from a terminal with stderr redirected to a file. GUI-launched stderr goes nowhere.
14. **Automation quirks (if you drive the UI):** the first accessibility read after launch often times out — retry once before concluding anything; element indexes go stale after any UI change; synthetic drags on native titlebars are often no-ops (use AppleScript `set position` to move windows in tests); windows on other Spaces are unreadable until shown there.
15. **Checkpoint commits before long multi-agent runs.** Two sub-agents were killed mid-task by OpenCode Go usage limits (5-hour and weekly). The `4bd52c4` checkpoint is what saved that work. Commit early, commit often, keep the tree clean between stages.
16. **Sample timestamps are not where you think, in either direction.** SCK output PTS turned out to be host-time-valued (1e9 timescale), yet frames still needed `DisplayImmediately` to release surfaces promptly. Don't assume epoch mismatch *or* correctness — log `original_pts` vs `CACurrentMediaTime()` in the same breath.
