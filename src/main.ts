import { invoke } from "@tauri-apps/api/core";
import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import { LogicalPosition, LogicalSize } from "@tauri-apps/api/dpi";
import {
  heightForWidth,
  widthForHeight,
  recommendedPointSize,
  classifySize,
  type MonitorInfo,
  type Aspect,
  type ResolutionTarget,
} from "./monitors";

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

function currentDisplay(): MonitorInfo {
  return monitorList[Number(displaySelect.value)];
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

function setAspect(next: Aspect) {
  aspect = next;
  [...aspectGroup.children].forEach((el) => {
    el.classList.toggle("active", (el as HTMLElement).dataset.aspect === next);
  });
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

function guideGeometry() {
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

async function applyGuideGeometry() {
  const geo = guideGeometry();
  if (!geo) return;
  const guide = await WebviewWindow.getByLabel("guide");
  if (!guide) return;
  await guide.setSize(new LogicalSize(geo.width, geo.height));
  await guide.setPosition(new LogicalPosition(geo.x, geo.y));
}

async function showGuide() {
  await applyGuideGeometry();
  const guide = await WebviewWindow.getByLabel("guide");
  await guide?.show();
}

async function hideGuide() {
  const guide = await WebviewWindow.getByLabel("guide");
  await guide?.hide();
}

// Once the guide is on screen, keep it in sync live as size/aspect/display change.
async function updateGuideLive() {
  const guide = await WebviewWindow.getByLabel("guide");
  if (guide && (await guide.isVisible())) {
    await applyGuideGeometry();
  }
}

async function checkA11y() {
  const ok = await invoke<boolean>("check_accessibility_permission");
  a11yBanner.hidden = ok;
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

async function snap() {
  const processName = targetAppSelect.value;
  if (!processName) return;
  snapStatusEl.textContent = "";
  try {
    const name = await invoke<string>("snap_target_window", { processName });
    snapStatusEl.textContent = `Snapped "${name}" to the guide frame.`;
  } catch (err) {
    const e = err as { kind: string; message: string };
    if (e.kind === "accessibility_permission") {
      a11yBanner.hidden = false;
      snapStatusEl.textContent = "";
    } else if (e.kind === "no_target") {
      snapStatusEl.textContent = "That app has no window to snap.";
    } else {
      snapStatusEl.textContent = e.message ?? "Snap failed.";
    }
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
document.getElementById("refreshApps")!.addEventListener("click", loadTargetApps);
document.getElementById("openSettings")!.addEventListener("click", () => invoke("open_accessibility_settings"));

loadMonitors();
loadTargetApps();
checkA11y();
