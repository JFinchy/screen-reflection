import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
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

let monitorList: MonitorInfo[] = [];
let aspect: Aspect = "16:9";

const displaySelect = document.getElementById("display") as HTMLSelectElement;
const widthInput = document.getElementById("width") as HTMLInputElement;
const heightInput = document.getElementById("height") as HTMLInputElement;
const sizeBadge = document.getElementById("sizeBadge") as HTMLDivElement;
const aspectGroup = document.getElementById("aspect") as HTMLDivElement;
const targetAppSelect = document.getElementById("targetApp") as HTMLSelectElement;
const snapStatusEl = document.getElementById("snapStatus") as HTMLDivElement;
const a11yBanner = document.getElementById("a11yBanner") as HTMLDivElement;
const updateBanner = document.getElementById("updateBanner") as HTMLDivElement;
const updateText = document.getElementById("updateText") as HTMLParagraphElement;
const updateNowBtn = document.getElementById("updateNow") as HTMLButtonElement;
const mirrorToggleBtn = document.getElementById("mirrorToggle") as HTMLButtonElement;
const mirrorStatusEl = document.getElementById("mirrorStatus") as HTMLDivElement;
const screenRecordingBanner = document.getElementById("screenRecordingBanner") as HTMLDivElement;

let pendingUpdate: Update | null = null;
let isMirroring = false;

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

function updateBadge() {
  const d = currentDisplay();
  if (!d) return;
  const w = Number(widthInput.value);
  const h = Number(heightInput.value);
  const badge = classifySize(w * d.scaleFactor, h * d.scaleFactor);
  sizeBadge.textContent = `${badge.label} — ${badge.detail}`;
  sizeBadge.className = `badge ${badge.label.toLowerCase().replace(" ", "-")}`;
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
  const width = Number(widthInput.value);
  const height = Number(heightInput.value);
  const dPointsW = d.width / d.scaleFactor;
  const dPointsH = d.height / d.scaleFactor;
  const x = d.x / d.scaleFactor + (dPointsW - width) / 2;
  const y = d.y / d.scaleFactor + (dPointsH - height) / 2;
  return { width, height, x: Math.round(x), y: Math.round(y) };
}

async function showGuide() {
  const frame = centeredFrameRect();
  if (!frame) return;
  await showFrame(frame);
}

async function hideGuide() {
  await hideFrame();
}

// Once the guide is on screen, keep it in sync as size/aspect/display change
// in the control panel — resizing around its current center rather than
// snapping back to the display's center, so a manually-dragged guide stays put.
async function updateGuideLive() {
  if (!(await isFrameVisible())) return;

  const width = Number(widthInput.value);
  const height = Number(heightInput.value);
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
      const scaleFactor = scaleFactorForPoint(payload.x + payload.width / 2, payload.y + payload.height / 2);
      invoke("update_mirror_region", { ...payload, scaleFactor });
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
}

async function checkScreenRecording(): Promise<boolean> {
  const ok = await invoke<boolean>("check_screen_recording_permission");
  screenRecordingBanner.hidden = ok;
  return ok;
}

async function startMirroring() {
  const frame = await readFrameRect();
  if (!frame) {
    mirrorStatusEl.textContent = "Show the guide first.";
    return;
  }
  if (!(await checkScreenRecording())) return;

  const scaleFactor = scaleFactorForPoint(frame.x + frame.width / 2, frame.y + frame.height / 2);
  try {
    await invoke("start_mirror", { ...frame, scaleFactor });
    isMirroring = true;
    mirrorToggleBtn.textContent = "Stop Mirroring";
    mirrorStatusEl.textContent = 'Mirroring — share "Screen Reflection" in Slack.';
  } catch (err) {
    mirrorStatusEl.textContent = err instanceof Error ? err.message : String(err);
  }
}

function resetMirrorUI() {
  isMirroring = false;
  mirrorToggleBtn.textContent = "Start Mirroring";
  mirrorStatusEl.textContent = "";
}

async function stopMirroring() {
  await invoke("stop_mirror");
  resetMirrorUI();
}

async function toggleMirroring() {
  if (isMirroring) await stopMirroring();
  else await startMirroring();
}

// The mirror window can also stop on its own (e.g. closed via its titlebar
// button) — this keeps the control panel from showing a stale "Mirroring"
// state when that happens.
function setupMirrorSync() {
  listen("mirror-stopped", resetMirrorUI);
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
  const names = await invoke<string[]>("list_target_windows");
  targetAppSelect.innerHTML = "";
  names.forEach((name) => {
    const opt = document.createElement("option");
    opt.value = name;
    opt.textContent = name;
    targetAppSelect.appendChild(opt);
  });
  if (names.includes(previous)) targetAppSelect.value = previous;
}

function reportSnapError(err: unknown, noTargetMessage: string) {
  const e = err as { kind: string; message: string };
  if (e.kind === "accessibility_permission") {
    a11yBanner.hidden = false;
    snapStatusEl.textContent = "";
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

heightInput.addEventListener("input", () => {
  if (aspect !== "free") {
    widthInput.value = String(widthForHeight(Number(heightInput.value), aspect));
  }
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
document.getElementById("showGuide")!.addEventListener("click", showGuide);
document.getElementById("hideGuide")!.addEventListener("click", hideGuide);
document.getElementById("snap")!.addEventListener("click", snap);
document.getElementById("fitGuide")!.addEventListener("click", fitGuideToApp);
document.getElementById("refreshApps")!.addEventListener("click", loadTargetApps);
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
