import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import { LogicalPosition, LogicalSize } from "@tauri-apps/api/dpi";
import { emit } from "@tauri-apps/api/event";

export interface FrameRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

// Thickness (in points) of each border-strip window — this is both the
// visual line's hit zone and the size of the corner resize handles.
export const BORDER = 18;

export const FRAME_CHANGED_EVENT = "guide-frame-changed";

export const GUIDE_LABELS = ["guide-top", "guide-bottom", "guide-left", "guide-right"] as const;
export type GuideLabel = (typeof GUIDE_LABELS)[number];

export function stripRects(frame: FrameRect): Record<GuideLabel, FrameRect> {
  const b = BORDER;
  return {
    "guide-top": { x: frame.x, y: frame.y, width: frame.width, height: b },
    "guide-bottom": { x: frame.x, y: frame.y + frame.height - b, width: frame.width, height: b },
    "guide-left": { x: frame.x, y: frame.y + b, width: b, height: Math.max(0, frame.height - 2 * b) },
    "guide-right": {
      x: frame.x + frame.width - b,
      y: frame.y + b,
      width: b,
      height: Math.max(0, frame.height - 2 * b),
    },
  };
}

async function getGuideWindows(): Promise<Partial<Record<GuideLabel, WebviewWindow>>> {
  const entries = await Promise.all(GUIDE_LABELS.map((label) => WebviewWindow.getByLabel(label)));
  const result: Partial<Record<GuideLabel, WebviewWindow>> = {};
  GUIDE_LABELS.forEach((label, i) => {
    const w = entries[i];
    if (w) result[label] = w;
  });
  return result;
}

export async function applyFrameRect(frame: FrameRect, broadcast = true): Promise<void> {
  const windows = await getGuideWindows();
  const rects = stripRects(frame);
  await Promise.all(
    GUIDE_LABELS.map(async (label) => {
      const w = windows[label];
      if (!w) return;
      const r = rects[label];
      await w.setSize(new LogicalSize(Math.max(1, Math.round(r.width)), Math.max(1, Math.round(r.height))));
      await w.setPosition(new LogicalPosition(Math.round(r.x), Math.round(r.y)));
    }),
  );
  if (broadcast) {
    await emit(FRAME_CHANGED_EVENT, frame);
  }
}

export async function showFrame(frame: FrameRect): Promise<void> {
  await applyFrameRect(frame);
  const windows = await getGuideWindows();
  await Promise.all(Object.values(windows).map((w) => w?.show()));
  // macOS won't deliver mouse events to a non-key window's content on the
  // first click (it just activates the window instead) — focus it now so
  // the guide is immediately draggable/resizable.
  await windows["guide-top"]?.setFocus();
}

export async function hideFrame(): Promise<void> {
  const windows = await getGuideWindows();
  await Promise.all(Object.values(windows).map((w) => w?.hide()));
}

export async function isFrameVisible(): Promise<boolean> {
  const top = await WebviewWindow.getByLabel("guide-top");
  return top ? await top.isVisible() : false;
}

export async function readFrameRect(): Promise<FrameRect | null> {
  const top = await WebviewWindow.getByLabel("guide-top");
  const bottom = await WebviewWindow.getByLabel("guide-bottom");
  if (!top || !bottom) return null;
  if (!(await top.isVisible()) || !(await bottom.isVisible())) return null;
  const scale = await top.scaleFactor();
  const topPos = await top.outerPosition();
  const topSize = await top.outerSize();
  const bottomPos = await bottom.outerPosition();
  const bottomSize = await bottom.outerSize();
  const x = topPos.x / scale;
  const y = topPos.y / scale;
  const width = topSize.width / scale;
  const height = (bottomPos.y + bottomSize.height) / scale - y;
  if (width <= BORDER * 2 || height <= BORDER * 2) return null;
  return { x, y, width, height };
}
