import { getCurrentWindow } from "@tauri-apps/api/window";
import { listen } from "@tauri-apps/api/event";
import { BORDER, FRAME_CHANGED_EVENT, MIN_GUIDE_SIZE, applyFrameRect, readFrameRect, type FrameRect } from "./frame";
import { AsyncDragController, FrameApplyQueue } from "./guideMath.ts";

type Corner = "NW" | "NE" | "SW" | "SE";
type Mode = { kind: "move" } | { kind: "resize"; corner: Corner };

const CURSOR_FOR_CORNER: Record<Corner, string> = {
  NW: "nwse-resize",
  SE: "nwse-resize",
  NE: "nesw-resize",
  SW: "nesw-resize",
};

const currentWindow = getCurrentWindow();
const role = currentWindow.label.replace("guide-", "") as "top" | "bottom" | "left" | "right";
document.body.classList.add(`role-${role}`);

// macOS only delivers mouse events to a non-key window's content on a
// *second* click (the first just activates it). Focus proactively on
// hover so dragging/resizing works on the very first real click, even
// after focus moved to the main control panel in between.
const dragController = new AsyncDragController<FrameRect, MouseEvent>();
document.body.addEventListener("mouseenter", () => {
  if (!dragController.isDragging) currentWindow.setFocus();
});

const MIN_SIZE = MIN_GUIDE_SIZE;

function cornerFor(edge: "left" | "right"): Corner {
  if (role === "top") return edge === "left" ? "NW" : "NE";
  return edge === "left" ? "SW" : "SE"; // role === "bottom"
}

function computeMode(clientX: number): Mode {
  if (role === "top" || role === "bottom") {
    const w = window.innerWidth;
    if (clientX < BORDER) return { kind: "resize", corner: cornerFor("left") };
    if (clientX > w - BORDER) return { kind: "resize", corner: cornerFor("right") };
  }
  return { kind: "move" };
}

function applyDelta(start: FrameRect, mode: Mode, dx: number, dy: number): FrameRect {
  if (mode.kind === "move") {
    return { x: start.x + dx, y: start.y + dy, width: start.width, height: start.height };
  }

  const rightEdge = start.x + start.width;
  const bottomEdge = start.y + start.height;
  const touchesLeft = mode.corner === "NW" || mode.corner === "SW";
  const touchesTop = mode.corner === "NW" || mode.corner === "NE";

  let x = start.x;
  let y = start.y;
  let width = touchesLeft ? start.width - dx : start.width + dx;
  let height = touchesTop ? start.height - dy : start.height + dy;
  if (touchesLeft) x = start.x + dx;
  if (touchesTop) y = start.y + dy;

  if (width < MIN_SIZE) {
    width = MIN_SIZE;
    x = touchesLeft ? rightEdge - MIN_SIZE : start.x;
  }
  if (height < MIN_SIZE) {
    height = MIN_SIZE;
    y = touchesTop ? bottomEdge - MIN_SIZE : start.y;
  }

  return { x, y, width, height };
}

const frameQueue = new FrameApplyQueue(
  applyFrameRect,
  (cb) => requestAnimationFrame(cb),
  (err) => console.error("Failed to apply guide frame", err),
);

function scheduleApply(frame: FrameRect) {
  frameQueue.enqueue(frame);
}

document.body.addEventListener("mousedown", (e) => {
  if (e.button !== 0) return;
  e.preventDefault();
  const mode = computeMode(e.clientX);
  const startScreenX = e.screenX;
  const startScreenY = e.screenY;
  void dragController.start({
    readStartFrame: readFrameRect,
    onMove: (moveEvent, startFrame) => {
      const dx = moveEvent.screenX - startScreenX;
      const dy = moveEvent.screenY - startScreenY;
      scheduleApply(applyDelta(startFrame, mode, dx, dy));
    },
    addWindowListener: (type, listener) => window.addEventListener(type, listener),
    removeWindowListener: (type, listener) => window.removeEventListener(type, listener),
  });
});

if (role === "top" || role === "bottom") {
  document.body.addEventListener("mousemove", (e) => {
    const mode = computeMode(e.clientX);
    document.body.style.cursor = mode.kind === "resize" ? CURSOR_FOR_CORNER[mode.corner] : "move";
  });
}

listen<{ mirroring: boolean }>("mirror-state-changed", (event) => {
  document.body.classList.toggle("is-live", event.payload.mirroring);
});

if (role === "top") {
  const labelEl = document.getElementById("label")!;
  const labelTextEl = document.getElementById("labelText")!;
  labelEl.hidden = false;

  const updateLabel = (frame: FrameRect) => {
    const dpr = window.devicePixelRatio;
    const w = Math.round(frame.width);
    const h = Math.round(frame.height);
    labelTextEl.textContent = `${w}×${h}pt · ${Math.round(w * dpr)}×${Math.round(h * dpr)}px`;
  };

  listen<FrameRect>(FRAME_CHANGED_EVENT, (event) => updateLabel(event.payload));
  readFrameRect().then((f) => f && updateLabel(f));
}
