import { invoke } from "@tauri-apps/api/core";
import { emit, emitTo, listen } from "@tauri-apps/api/event";
import { check as checkForUpdate, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";
import {
  heightForWidth,
  widthForHeight,
  recommendedPointSize,
  classifySize,
  type MonitorInfo,
  type Aspect,
  type ResolutionTarget,
} from "./monitors";
import {
  FRAME_CHANGED_EVENT,
  applyFrameRect,
  hideFrame,
  isFrameVisible,
  readFrameRect,
  showFrame,
  type FrameRect,
} from "./frame";
import {
  clampAspectLockedGuideSize,
  clampGuideSize,
  isValidGuideSize,
  mirrorRegionRetryDelayMs,
  shouldRescheduleMirrorRegionInFinally,
} from "./guideMath.ts";
import { MirrorRequestGate } from "./mirrorRequestGate.ts";

let monitorList: MonitorInfo[] = [];
let aspect: Aspect = "16:9";

const displaySelect = document.getElementById("display") as HTMLSelectElement;
const widthInput = document.getElementById("width") as HTMLInputElement;
const heightInput = document.getElementById("height") as HTMLInputElement;
const sizeBadge = document.getElementById("sizeBadge") as HTMLDivElement;
const telemetryPx = document.getElementById("telemetryPx") as HTMLSpanElement;
const telemetryBadge = document.getElementById("telemetryBadge") as HTMLSpanElement;
const telemetryLabel = document.getElementById("telemetryLabel") as HTMLSpanElement;
const preset720Btn = document.getElementById("preset720") as HTMLButtonElement;
const preset1080Btn = document.getElementById("preset1080") as HTMLButtonElement;
const preset4kBtn = document.getElementById("preset4k") as HTMLButtonElement;
const aspectGroup = document.getElementById("aspect") as HTMLDivElement;
const guideToggleBtn = document.getElementById("guideToggle") as HTMLButtonElement;
const statusPill = document.getElementById("statusPill") as HTMLSpanElement;
const statusText = document.getElementById("statusText") as HTMLSpanElement;
const targetAppSelect = document.getElementById("targetApp") as HTMLSelectElement;
const refreshAppsBtn = document.getElementById("refreshApps") as HTMLButtonElement;
const snapLock = document.getElementById("snapLock") as HTMLSpanElement;
const snapStatusEl = document.getElementById("snapStatus") as HTMLParagraphElement;
const a11yBanner = document.getElementById("a11yBanner") as HTMLDivElement;
const updateBanner = document.getElementById("updateBanner") as HTMLDivElement;
const updateText = document.getElementById("updateText") as HTMLParagraphElement;
const updateNowBtn = document.getElementById("updateNow") as HTMLButtonElement;
const mirrorToggleBtn = document.getElementById("mirrorToggle") as HTMLButtonElement;
const mirrorIcon = document.getElementById("mirrorIcon") as unknown as SVGElement;
const mirrorLabel = document.getElementById("mirrorLabel") as HTMLSpanElement;
const mirrorTimer = document.getElementById("mirrorTimer") as HTMLSpanElement;
const mirrorStatusEl = document.getElementById("mirrorStatus") as HTMLParagraphElement;
const screenRecordingBanner = document.getElementById("screenRecordingBanner") as HTMLDivElement;

const IDLE_MIRROR_STATUS = 'Captures framed zone into "Screen Reflection"';
const MIRROR_PLAY_ICON =
  '<rect x="2" y="3" width="12" height="10" rx="2" stroke="currentColor" stroke-width="1.6" /><path d="M6.75 6.25 10.25 8l-3.5 1.75V6.25Z" fill="currentColor" />';
const MIRROR_STOP_ICON =
  '<rect x="3.5" y="3.5" width="9" height="9" rx="1.8" fill="currentColor" />';

let pendingUpdate: Update | null = null;
let isMirroring = false;
let mirrorOperationInFlight = false;
let mirrorRequestCounter = 0;
let mirrorTimerInterval: number | null = null;
let mirrorElapsedSecs = 0;
const mirrorRequests = new MirrorRequestGate();
let pendingMirrorStart: {
  requestId: string;
  resolve: () => void;
  reject: (error: Error) => void;
  timeout: number;
} | null = null;
let mirrorReady = false;
let mirrorReadyWaiters: Array<() => void> = [];

interface MirrorRequestEvent {
  requestId: string;
}

interface MirrorStoppedEvent {
  requestId: string | null;
}

interface MirrorErrorEvent extends MirrorRequestEvent {
  message: string;
}

// Capture reconfiguration is expensive and asynchronous. Wait for drag
// settle (200ms trailing debounce) and allow one request in flight instead
// of restarting SCK repeatedly mid-drag.
const MIRROR_REGION_UPDATE_MS = 200;
const MIRROR_REGION_MAX_RETRIES = 3;
const MIRROR_START_TIMEOUT_MS = 10_000;
const MIRROR_READY_TIMEOUT_MS = 3_000;
type MirrorRegion = FrameRect & { scaleFactor: number; requestId: string };
let queuedMirrorRegion: MirrorRegion | null = null;
let mirrorRegionTimer: number | null = null;
let mirrorRegionUpdateRunning = false;
let mirrorRegionRetryCount = 0;

function currentDisplay(): MonitorInfo {
  return monitorList[Number(displaySelect.value)];
}

// The guide may have been dragged onto a different display than the one
// selected in the dropdown, so look up the display actually under a point
// (in logical/point coordinates) rather than trusting the dropdown.
function scaleFactorForPoint(x: number, y: number): number {
  for (const m of monitorList) {
    const mx = m.x / m.scaleFactor;
    const my = m.y / m.scaleFactor;
    const mw = m.width / m.scaleFactor;
    const mh = m.height / m.scaleFactor;
    if (x >= mx && x < mx + mw && y >= my && y < my + mh) return m.scaleFactor;
  }
  return currentDisplay()?.scaleFactor ?? 1;
}

function badgeStatusLabel(physicalW: number, physicalH: number, fallbackLabel: string): { cls: string; text: string } {
  const cls = fallbackLabel.toLowerCase().replace(" ", "-");
  if (cls === "too-small") return { cls, text: "Too small" };
  if (cls === "oversized") return { cls, text: "Oversized" };
  if (Math.abs(physicalW - 1280) <= 24 && Math.abs(physicalH - 720) <= 24) {
    return { cls, text: "720p match" };
  }
  if (Math.abs(physicalW - 1920) <= 24 && Math.abs(physicalH - 1080) <= 24) {
    return { cls, text: "1080p match" };
  }
  if (Math.abs(physicalW - 3840) <= 24 && Math.abs(physicalH - 2160) <= 24) {
    return { cls, text: "4K match" };
  }
  return { cls, text: "Sharp" };
}

function updateBadge() {
  const d = currentDisplay();
  if (!d) return;
  const w = Number(widthInput.value);
  const h = Number(heightInput.value);
  const pxW = Math.round(w * d.scaleFactor);
  const pxH = Math.round(h * d.scaleFactor);
  const badge = classifySize(pxW, pxH);
  const status = badgeStatusLabel(pxW, pxH, badge.label);

  telemetryPx.textContent = `${pxW} × ${pxH} px`;
  telemetryBadge.className = `telemetry-badge ${status.cls}`;
  telemetryLabel.textContent = status.text;
  sizeBadge.title = `${badge.label} — ${badge.detail}`;

  preset720Btn.classList.toggle("active", Math.abs(pxW - 1280) <= 8 && Math.abs(pxH - 720) <= 8);
  preset1080Btn.classList.toggle("active", Math.abs(pxW - 1920) <= 8 && Math.abs(pxH - 1080) <= 8);
  preset4kBtn.classList.toggle("active", Math.abs(pxW - 3840) <= 8 && Math.abs(pxH - 2160) <= 8);
}

async function loadMonitors() {
  monitorList = await invoke<MonitorInfo[]>("list_monitors");
  displaySelect.innerHTML = "";
  monitorList.forEach((m, i) => {
    const opt = document.createElement("option");
    opt.value = String(i);
    opt.textContent = `${m.name ?? `Display ${i + 1}`} — ${m.width}×${m.height}px @${m.scaleFactor}x${m.isPrimary ? " (primary)" : ""}`;
    displaySelect.appendChild(opt);
  });
  const primaryIndex = monitorList.findIndex((m) => m.isPrimary);
  displaySelect.value = String(primaryIndex >= 0 ? primaryIndex : 0);
  updateBadge();
}

function setAspectUI(next: Aspect) {
  aspect = next;
  [...aspectGroup.children].forEach((el) => {
    el.classList.toggle("active", (el as HTMLElement).dataset.aspect === next);
  });
}

function setAspect(next: Aspect) {
  setAspectUI(next);
  if (aspect !== "free") {
    heightInput.value = String(heightForWidth(Number(widthInput.value), aspect));
  }
  updateBadge();
  updateGuideLive();
}

function applyPreset(target: ResolutionTarget) {
  const d = currentDisplay();
  if (!d) return;
  const { width, height } = recommendedPointSize(d.scaleFactor, target);
  widthInput.value = String(width);
  heightInput.value = String(height);
  updateBadge();
  updateGuideLive();
}

function centeredFrameRect(): FrameRect | null {
  const d = currentDisplay();
  if (!d) return null;
  const { width, height } = clampGuideSize(Number(widthInput.value), Number(heightInput.value));
  const dPointsW = d.width / d.scaleFactor;
  const dPointsH = d.height / d.scaleFactor;
  const x = d.x / d.scaleFactor + (dPointsW - width) / 2;
  const y = d.y / d.scaleFactor + (dPointsH - height) / 2;
  return { width, height, x: Math.round(x), y: Math.round(y) };
}

function setGuideToggleUI(shown: boolean) {
  guideToggleBtn.setAttribute("aria-pressed", String(shown));
}

async function showGuide() {
  const frame = centeredFrameRect();
  if (!frame) return;
  await showFrame(frame);
  setGuideToggleUI(true);
}

async function hideGuide() {
  await hideFrame();
  setGuideToggleUI(false);
}

async function toggleGuide() {
  if (await isFrameVisible()) await hideGuide();
  else await showGuide();
}

// Once the guide is on screen, keep it in sync as size/aspect/display change
// in the control panel — resizing around its current center rather than
// snapping back to the display's center, so a manually-dragged guide stays put.
async function updateGuideLive() {
  if (!(await isFrameVisible())) return;

  const width = Number(widthInput.value);
  const height = Number(heightInput.value);
  if (!isValidGuideSize(width, height)) return;
  const current = await readFrameRect();
  if (!current) return;
  const centerX = current.x + current.width / 2;
  const centerY = current.y + current.height / 2;

  await applyFrameRect({
    x: Math.round(centerX - width / 2),
    y: Math.round(centerY - height / 2),
    width,
    height,
  });
}

function scheduleMirrorRegionFlush(delay = MIRROR_REGION_UPDATE_MS) {
  if (mirrorRegionTimer !== null) {
    window.clearTimeout(mirrorRegionTimer);
  }
  mirrorRegionTimer = window.setTimeout(() => {
    mirrorRegionTimer = null;
    void flushMirrorRegionUpdate();
  }, delay);
}

function logDiag(level: "INFO" | "WARN" | "ERROR", message: string) {
  void invoke("log_frontend", { level, message }).catch(() => {});
}

async function flushMirrorRegionUpdate() {
  if (mirrorRegionUpdateRunning || !queuedMirrorRegion) return;

  const region = queuedMirrorRegion;
  queuedMirrorRegion = null;
  mirrorRegionUpdateRunning = true;
  try {
    await invoke("update_mirror_region", { ...region });
    if (mirrorRequests.isCurrent(region.requestId)) {
      mirrorRegionRetryCount = 0;
      mirrorStatusEl.textContent = 'Mirroring — share "Screen Reflection" in Slack.';
    }
  } catch (err) {
    console.error("Failed to update mirror region", err);
    logDiag("WARN", `main: update_mirror_region failed req=${region.requestId}: ${errorMessage(err)}`);
    if (!mirrorRequests.isCurrent(region.requestId)) return;

    // A newer coalesced region supersedes this failure and gets its own bounded
    // retry budget. Otherwise retry the newest failed geometry with backoff.
    if (queuedMirrorRegion === null && mirrorRegionRetryCount < MIRROR_REGION_MAX_RETRIES) {
      mirrorRegionRetryCount += 1;
      queuedMirrorRegion = region;
      scheduleMirrorRegionFlush(mirrorRegionRetryDelayMs(mirrorRegionRetryCount));
    } else if (queuedMirrorRegion === null) {
      // Capture is still healthy at the last applied geometry. Surface a clear
      // terminal reconciliation action instead of silently abandoning this one.
      mirrorStatusEl.textContent =
        "Mirror region update failed after 3 retries. Move or resize the guide to retry.";
    }
  } finally {
    mirrorRegionUpdateRunning = false;
    if (shouldRescheduleMirrorRegionInFinally(queuedMirrorRegion !== null, mirrorRegionTimer !== null)) {
      scheduleMirrorRegionFlush();
    }
  }
}

function queueMirrorRegionUpdate(frame: FrameRect) {
  const requestId = mirrorRequests.current();
  if (!requestId) return;
  const scaleFactor = scaleFactorForPoint(frame.x + frame.width / 2, frame.y + frame.height / 2);
  queuedMirrorRegion = { ...frame, scaleFactor, requestId };
  mirrorRegionRetryCount = 0;
  scheduleMirrorRegionFlush();
}

function clearQueuedMirrorRegionUpdates() {
  queuedMirrorRegion = null;
  mirrorRegionRetryCount = 0;
  if (mirrorRegionTimer !== null) {
    window.clearTimeout(mirrorRegionTimer);
    mirrorRegionTimer = null;
  }
}

// Reflects manual border drags (which bypass the aspect lock) back into the
// control panel, so its fields never show stale values. Also keeps an
// in-progress mirror's capture region following the guide.
function setupGuideSync() {
  listen<FrameRect>(FRAME_CHANGED_EVENT, ({ payload }) => {
    const w = Math.round(payload.width);
    const h = Math.round(payload.height);
    widthInput.value = String(w);
    heightInput.value = String(h);
    if (aspect !== "free" && Math.abs(heightForWidth(w, aspect) - h) > 1) {
      setAspectUI("free");
    }
    updateBadge();

    if (isMirroring) {
      queueMirrorRegionUpdate(payload);
    }
  });
}

function setupTraySync() {
  listen("tray-show-guide", () => showGuide());
  listen("tray-hide-guide", () => hideGuide());
}

async function checkA11y() {
  const ok = await invoke<boolean>("check_accessibility_permission");
  a11yBanner.hidden = ok;
  snapLock.hidden = ok;
}

async function checkScreenRecording(): Promise<boolean> {
  const ok = await invoke<boolean>("check_screen_recording_permission");
  screenRecordingBanner.hidden = ok;
  return ok;
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

function formatTimer(secs: number): string {
  const m = String(Math.floor(secs / 60)).padStart(2, "0");
  const s = String(secs % 60).padStart(2, "0");
  return `${m}:${s}`;
}

function syncMirrorUI(live: boolean) {
  statusPill.classList.toggle("live", live);
  statusText.textContent = live ? "Live" : "Ready";
  mirrorToggleBtn.classList.toggle("live", live);
  if (!mirrorOperationInFlight) {
    mirrorLabel.textContent = live ? "Stop Mirroring" : "Start Mirroring";
  }
  mirrorIcon.innerHTML = live ? MIRROR_STOP_ICON : MIRROR_PLAY_ICON;
  mirrorTimer.hidden = !live;

  if (mirrorTimerInterval !== null) {
    window.clearInterval(mirrorTimerInterval);
    mirrorTimerInterval = null;
  }
  mirrorElapsedSecs = 0;
  mirrorTimer.textContent = "00:00";
  if (live) {
    mirrorTimerInterval = window.setInterval(() => {
      mirrorElapsedSecs += 1;
      mirrorTimer.textContent = formatTimer(mirrorElapsedSecs);
    }, 1000);
  }
  void emit("mirror-state-changed", { mirroring: live }).catch(() => {});
}

function setMirrorOperationInFlight(inFlight: boolean, label?: string) {
  mirrorOperationInFlight = inFlight;
  mirrorToggleBtn.disabled = inFlight;
  mirrorLabel.textContent = label ?? (isMirroring ? "Stop Mirroring" : "Start Mirroring");
}

function settlePendingMirrorStart(requestId: string, error?: Error) {
  if (pendingMirrorStart?.requestId !== requestId) return;
  const pending = pendingMirrorStart;
  pendingMirrorStart = null;
  window.clearTimeout(pending.timeout);
  if (error) pending.reject(error);
  else pending.resolve();
}

function waitForMirrorStart(requestId: string): Promise<void> {
  return new Promise((resolve, reject) => {
    const timeout = window.setTimeout(() => {
      if (pendingMirrorStart?.requestId !== requestId) return;
      pendingMirrorStart = null;
      // A late Rust start may still publish a session. Stop only this request;
      // Rust treats an ID that is no longer current as a no-op.
      void invoke("stop_mirror", { requestId }).catch((err) => {
        console.error("Failed to clean up a timed-out mirror start", err);
      });
      reject(new Error("Timed out waiting for the mirror to start."));
    }, MIRROR_START_TIMEOUT_MS);
    pendingMirrorStart = { requestId, resolve, reject, timeout };
  });
}

async function waitForMirrorReady(): Promise<void> {
  if (mirrorReady) return;
  // The mirror stops announcing after its first acknowledgement. Ask again in
  // case this control panel reloaded after that acknowledgement was consumed.
  void emitTo("mirror", "mirror-ready-request").catch((err) => {
    console.error("Failed to request mirror readiness", err);
  });
  await new Promise<void>((resolve, reject) => {
    const onReady = () => {
      window.clearTimeout(timeout);
      resolve();
    };
    const timeout = window.setTimeout(() => {
      mirrorReadyWaiters = mirrorReadyWaiters.filter((waiter) => waiter !== onReady);
      reject(new Error("The mirror window did not become ready."));
    }, MIRROR_READY_TIMEOUT_MS);
    mirrorReadyWaiters.push(onReady);
  });
}

function rejectPendingMirrorStart(requestId: string, message: string) {
  settlePendingMirrorStart(requestId, new Error(message));
}

function resetMirrorUI() {
  isMirroring = false;
  clearQueuedMirrorRegionUpdates();
  syncMirrorUI(false);
  mirrorStatusEl.textContent = IDLE_MIRROR_STATUS;
}

async function startMirroring() {
  if (mirrorOperationInFlight || isMirroring) return;
  setMirrorOperationInFlight(true, "Starting…");
  mirrorRequestCounter += 1;
  const requestId = `mirror-${Date.now()}-${mirrorRequestCounter}`;
  mirrorRequests.replace(requestId);

  try {
    if (!(await isFrameVisible()) || !(await readFrameRect())) {
      logDiag("INFO", `main: guide not visible on startMirroring req=${requestId}; auto-showing guide`);
      await showGuide();
    }
    const frame = await readFrameRect();
    if (!frame) throw new Error("Show the guide first.");
    if (!(await checkScreenRecording())) {
      logDiag("WARN", `main: Screen Recording permission missing req=${requestId}`);
      if (mirrorRequests.clear(requestId)) resetMirrorUI();
      return;
    }
    if (!mirrorRequests.isCurrent(requestId)) return;
    await waitForMirrorReady();
    if (!mirrorRequests.isCurrent(requestId)) return;
    const latestFrame = await readFrameRect();
    if (!latestFrame || !mirrorRequests.isCurrent(requestId)) return;

    const scaleFactor = scaleFactorForPoint(
      latestFrame.x + latestFrame.width / 2,
      latestFrame.y + latestFrame.height / 2,
    );
    logDiag(
      "INFO",
      `main: startMirroring req=${requestId} rect=(${latestFrame.x},${latestFrame.y} ${latestFrame.width}x${latestFrame.height} @${scaleFactor}x)`,
    );
    const started = waitForMirrorStart(requestId);
    try {
      // The mirror window invokes Rust so its request-scoped Channel delivers
      // into its own context. emitTo delivery alone is not a successful start.
      await emitTo("mirror", "mirror-start", { ...latestFrame, scaleFactor, requestId });
      await started;
    } catch (err) {
      settlePendingMirrorStart(requestId);
      throw err;
    }

    if (!mirrorRequests.isCurrent(requestId)) return;
    isMirroring = true;
    syncMirrorUI(true);
    mirrorStatusEl.textContent = 'Mirroring — share "Screen Reflection" in Slack.';
    logDiag("INFO", `main: startMirroring active req=${requestId}`);

    // The user may have dragged or resized the guide while permission checks
    // and Rust startup were in flight. Reconcile capture to the latest rect
    // rather than leaving it at the geometry captured before those awaits. A
    // failure here must not orphan the now-live capture: region retries and
    // later guide changes can still reconcile it.
    try {
      const reconciledFrame = await readFrameRect();
      if (reconciledFrame && mirrorRequests.isCurrent(requestId)) {
        logDiag(
          "INFO",
          `main: post-start reconcile req=${requestId} rect=(${reconciledFrame.x},${reconciledFrame.y} ${reconciledFrame.width}x${reconciledFrame.height})`,
        );
        queueMirrorRegionUpdate(reconciledFrame);
      }
    } catch (err) {
      console.error("Failed to reconcile mirror region after startup", err);
      logDiag("WARN", `main: post-start reconcile failed req=${requestId}: ${errorMessage(err)}`);
    }
  } catch (err) {
    logDiag("ERROR", `main: startMirroring failed req=${requestId}: ${errorMessage(err)}`);
    // A failure from an older request must not reset a newer active session.
    if (mirrorRequests.clear(requestId)) {
      resetMirrorUI();
      mirrorStatusEl.textContent = errorMessage(err);
    }
  } finally {
    setMirrorOperationInFlight(false);
  }
}

async function stopMirroring() {
  if (mirrorOperationInFlight) return;
  const requestId = mirrorRequests.current();
  if (!requestId) {
    resetMirrorUI();
    return;
  }

  setMirrorOperationInFlight(true, "Stopping…");
  let stopError: string | null = null;
  try {
    await invoke("stop_mirror", { requestId });
  } catch (err) {
    stopError = errorMessage(err);
  } finally {
    // Rust disables and detaches the session even when SCK stop returns an
    // error, so the actual terminal state is stopped rather than "Mirroring".
    mirrorRequests.clear(requestId);
    resetMirrorUI();
    if (stopError) mirrorStatusEl.textContent = stopError;
    setMirrorOperationInFlight(false);
  }
}

async function toggleMirroring() {
  if (mirrorOperationInFlight) return;
  if (isMirroring) await stopMirroring();
  else await startMirroring();
}

// The mirror window can also stop on its own (e.g. closed via its titlebar
// button). Request identity prevents an old stopped/error event from resetting
// a newer active or starting session.
function setupMirrorSync() {
  listen("mirror-ready", () => {
    mirrorReady = true;
    void emitTo("mirror", "mirror-ready-ack").catch((err) => {
      console.error("Failed to acknowledge mirror readiness", err);
    });
    const waiters = mirrorReadyWaiters;
    mirrorReadyWaiters = [];
    for (const waiter of waiters) waiter();
  });
  // If this panel reloaded after the mirror's initial acknowledgement, ask it
  // to announce readiness again. The mirror also announces on module load.
  void emitTo("mirror", "mirror-ready-request").catch((err) => {
    console.error("Failed to request mirror readiness", err);
  });

  listen<MirrorRequestEvent>("mirror-started", ({ payload }) => {
    settlePendingMirrorStart(payload.requestId);
    if (!mirrorRequests.isCurrent(payload.requestId)) {
      // Defense in depth for a start which completed after cancellation. Rust
      // request-checks this stop, so a newer capture cannot be affected.
      void invoke("stop_mirror", { requestId: payload.requestId }).catch((err) => {
        console.error("Failed to clean up a stale mirror start", err);
      });
    }
  });

  listen<MirrorErrorEvent>("mirror-start-failed", ({ payload }) => {
    logDiag("ERROR", `main: mirror-start-failed req=${payload.requestId}: ${payload.message}`);
    rejectPendingMirrorStart(payload.requestId, payload.message);
  });

  listen<MirrorStoppedEvent>("mirror-stopped", ({ payload }) => {
    logDiag("INFO", `main: mirror-stopped req=${payload.requestId}`);
    if (!mirrorRequests.matchesStopped(payload.requestId)) return;
    const requestId = payload.requestId!;
    mirrorRequests.clear(requestId);
    rejectPendingMirrorStart(requestId, "Mirror stopped before the start completed.");
    resetMirrorUI();
  });

  listen<MirrorErrorEvent>("mirror-error", ({ payload }) => {
    logDiag("ERROR", `main: mirror-error req=${payload.requestId}: ${payload.message}`);
    if (!mirrorRequests.clear(payload.requestId)) return;
    rejectPendingMirrorStart(payload.requestId, payload.message);
    resetMirrorUI();
    mirrorStatusEl.textContent = payload.message;
  });
}

async function checkForUpdates() {
  try {
    const update = await checkForUpdate();
    if (update) {
      pendingUpdate = update;
      updateText.textContent = `Version ${update.version} is available (you have ${update.currentVersion}).`;
      updateBanner.hidden = false;
    }
  } catch {
    // Silent — a network hiccup or unreachable GitHub shouldn't interrupt normal use.
  }
}

async function installUpdate() {
  if (!pendingUpdate) return;
  updateNowBtn.disabled = true;
  updateNowBtn.textContent = "Downloading…";
  try {
    await pendingUpdate.downloadAndInstall();
    await relaunch();
  } catch (err) {
    updateNowBtn.disabled = false;
    updateNowBtn.textContent = "Update Now";
    updateText.textContent = `Update failed: ${err instanceof Error ? err.message : String(err)}`;
  }
}

async function loadTargetApps() {
  const previous = targetAppSelect.value;
  try {
    const names = await invoke<string[]>("list_target_windows");
    logDiag("INFO", `main: loadTargetApps count=${names.length}`);
    targetAppSelect.innerHTML = "";
    if (names.length === 0) {
      const emptyOpt = document.createElement("option");
      emptyOpt.value = "";
      emptyOpt.textContent = "No apps found (check permissions)";
      emptyOpt.disabled = true;
      emptyOpt.selected = true;
      targetAppSelect.appendChild(emptyOpt);
      return;
    }
    names.forEach((name) => {
      const opt = document.createElement("option");
      opt.value = name;
      opt.textContent = name;
      targetAppSelect.appendChild(opt);
    });
    if (names.includes(previous)) targetAppSelect.value = previous;
  } catch (err) {
    const msg = errorMessage(err);
    logDiag("ERROR", `main: loadTargetApps failed: ${msg}`);
    targetAppSelect.innerHTML = "";
    const errOpt = document.createElement("option");
    errOpt.value = "";
    errOpt.textContent = "No apps found (check permissions)";
    errOpt.disabled = true;
    errOpt.selected = true;
    targetAppSelect.appendChild(errOpt);
    snapStatusEl.textContent = msg;
    void checkA11y();
  }
}

function reportSnapError(err: unknown, noTargetMessage: string) {
  const e = err as { kind: string; message: string };
  if (e.kind === "accessibility_permission") {
    a11yBanner.hidden = false;
    snapStatusEl.textContent = "";
  } else if (e.kind === "automation_permission") {
    snapStatusEl.textContent =
      "Allow Automation for System Events in System Settings → Privacy & Security → Automation.";
  } else if (e.kind === "no_target") {
    snapStatusEl.textContent = noTargetMessage;
  } else {
    snapStatusEl.textContent = e.message ?? "Failed.";
  }
}

async function snap() {
  const processName = targetAppSelect.value;
  if (!processName) return;
  snapStatusEl.textContent = "";
  if (!(await isFrameVisible()) || !(await readFrameRect())) {
    snapStatusEl.textContent = "Show the guide first.";
    return;
  }
  try {
    const name = await invoke<string>("snap_target_window", { processName });
    snapStatusEl.textContent = `Snapped "${name}" to the guide frame.`;
  } catch (err) {
    reportSnapError(err, "That app has no window to snap.");
  }
}

interface WindowBounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

async function fitGuideToApp() {
  const processName = targetAppSelect.value;
  if (!processName) return;
  snapStatusEl.textContent = "";
  try {
    const bounds = await invoke<WindowBounds>("get_window_bounds", { processName });
    await showFrame(bounds);
    setGuideToggleUI(true);
    snapStatusEl.textContent = `Fit the guide to "${processName}".`;
  } catch (err) {
    reportSnapError(err, "That app has no window to fit the guide to.");
  }
}

aspectGroup.addEventListener("click", (e) => {
  const btn = (e.target as HTMLElement).closest("button");
  if (btn?.dataset.aspect) setAspect(btn.dataset.aspect as Aspect);
});

widthInput.addEventListener("input", () => {
  if (aspect !== "free") {
    heightInput.value = String(heightForWidth(Number(widthInput.value), aspect));
  }
  updateBadge();
  updateGuideLive();
});

widthInput.addEventListener("change", () => {
  const next =
    aspect === "free"
      ? clampGuideSize(Number(widthInput.value), Number(heightInput.value))
      : clampAspectLockedGuideSize(
          "width",
          Number(widthInput.value),
          Number(heightInput.value),
          (w) => heightForWidth(w, aspect),
          (h) => widthForHeight(h, aspect),
        );
  widthInput.value = String(next.width);
  heightInput.value = String(next.height);
  updateBadge();
  updateGuideLive();
});

heightInput.addEventListener("input", () => {
  if (aspect !== "free") {
    widthInput.value = String(widthForHeight(Number(heightInput.value), aspect));
  }
  updateBadge();
  updateGuideLive();
});

heightInput.addEventListener("change", () => {
  const next =
    aspect === "free"
      ? clampGuideSize(Number(widthInput.value), Number(heightInput.value))
      : clampAspectLockedGuideSize(
          "height",
          Number(widthInput.value),
          Number(heightInput.value),
          (w) => heightForWidth(w, aspect),
          (h) => widthForHeight(h, aspect),
        );
  widthInput.value = String(next.width);
  heightInput.value = String(next.height);
  updateBadge();
  updateGuideLive();
});

displaySelect.addEventListener("change", () => {
  updateBadge();
  updateGuideLive();
});
document.getElementById("preset720")!.addEventListener("click", () => applyPreset("720p"));
document.getElementById("preset1080")!.addEventListener("click", () => applyPreset("1080p"));
document.getElementById("preset4k")!.addEventListener("click", () => applyPreset("4k"));
guideToggleBtn.addEventListener("click", () => void toggleGuide());
document.getElementById("snap")!.addEventListener("click", snap);
document.getElementById("fitGuide")!.addEventListener("click", fitGuideToApp);
refreshAppsBtn.addEventListener("click", () => {
  refreshAppsBtn.classList.remove("spinning");
  void refreshAppsBtn.offsetWidth;
  refreshAppsBtn.classList.add("spinning");
  void loadTargetApps();
  void checkA11y();
});
document.getElementById("openSettings")!.addEventListener("click", () => invoke("open_accessibility_settings"));
updateNowBtn.addEventListener("click", installUpdate);
mirrorToggleBtn.addEventListener("click", toggleMirroring);
document
  .getElementById("openScreenRecordingSettings")!
  .addEventListener("click", () => invoke("open_screen_recording_settings"));

loadMonitors();
loadTargetApps();
checkA11y();
checkScreenRecording();
checkForUpdates();
setupGuideSync();
setupTraySync();
setupMirrorSync();
void isFrameVisible().then(setGuideToggleUI).catch(() => {});
