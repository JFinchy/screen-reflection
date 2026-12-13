import { Channel, invoke } from "@tauri-apps/api/core";
import { emit, emitTo, listen } from "@tauri-apps/api/event";
import { MirrorRequestGate } from "./mirrorRequestGate.ts";

interface MirrorRegion {
  x: number;
  y: number;
  width: number;
  height: number;
  scaleFactor: number;
}

interface MirrorStartRequest extends MirrorRegion {
  requestId: string;
}

interface MirrorStoppedEvent {
  requestId: string | null;
}

interface MirrorErrorEvent {
  requestId: string;
  message: string;
}

interface PendingFrame {
  requestId: string;
  data: ArrayBuffer;
}

const canvas = document.getElementById("frame") as HTMLCanvasElement;
const ctx = canvas.getContext("2d", { alpha: false })!;
const requests = new MirrorRequestGate();

// Frames arrive as raw JPEG bytes over an IPC channel (no JSON/base64
// wrapping — see capture.rs), and only the latest one is ever kept. Every
// channel handler, decode, paint, and acknowledgement is scoped to its explicit
// request. Native fallback reuses the same request and Channel.
let pending: PendingFrame | null = null;
let rafScheduled = false;

function logDiag(level: "INFO" | "WARN" | "ERROR", message: string) {
  void invoke("log_frontend", { level, message }).catch(() => {});
}

function scheduleDraw() {
  if (rafScheduled) return;
  rafScheduled = true;
  requestAnimationFrame(() => void drawPending());
}

async function drawPending() {
  rafScheduled = false;
  const frame = pending;
  pending = null;
  if (!frame) return;
  const { requestId, data } = frame;
  if (!requests.isCurrent(requestId)) {
    if (pending) scheduleDraw();
    return;
  }

  let bitmap: ImageBitmap | null = null;
  try {
    bitmap = await createImageBitmap(new Blob([data], { type: "image/jpeg" }));
    // A replacement may have arrived while this frame was decoding. Never let
    // the old bitmap paint over the new session's canvas.
    if (requests.isCurrent(requestId)) {
      if (canvas.width !== bitmap.width || canvas.height !== bitmap.height) {
        canvas.width = bitmap.width;
        canvas.height = bitmap.height;
      }
      ctx.drawImage(bitmap, 0, 0);
    }
  } catch (err) {
    // A partial/corrupt frame is rare and harmless — the next one covers it.
    logDiag("WARN", `mirror: drawPending decode/draw error req=${requestId}: ${errorMessage(err)}`);
  } finally {
    bitmap?.close();
    // Release only the matching Rust session's single-frame gate. An old async
    // draw must neither paint nor acknowledge its replacement.
    if (requests.isCurrent(requestId)) {
      try {
        await emit("mirror-frame-presented", { requestId });
      } catch {
        // The window may already be closing.
      }
    }
  }

  if (pending) scheduleDraw();
}

function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

async function handleStartRequest(payload: MirrorStartRequest) {
  const { requestId } = payload;
  if (!requests.isCurrent(requestId)) {
    await emitTo("main", "mirror-start-failed", {
      requestId,
      message: "Mirror start was canceled before capture began.",
    });
    return;
  }

  // The control panel can't create this channel itself: a Channel delivers
  // into whichever webview invoked the command that received it.
  const channel = new Channel<ArrayBuffer>();
  channel.onmessage = (data) => {
    if (!requests.isCurrent(requestId)) return;
    pending = { requestId, data };
    scheduleDraw();
  };

  let rustStarted = false;
  try {
    logDiag(
      "INFO",
      `mirror: invoking start_mirror req=${requestId} rect=(${payload.x},${payload.y} ${payload.width}x${payload.height} @${payload.scaleFactor}x)`,
    );
    await invoke("start_mirror", { ...payload, channel });
    rustStarted = true;
    logDiag("INFO", `mirror: start_mirror resolved req=${requestId}`);

    if (!requests.isCurrent(requestId)) {
      // A newer request or cancellation won while Rust was starting. This stop
      // is request-checked in Rust, so it cannot tear down a newer session.
      await invoke("stop_mirror", { requestId });
    }
    await emitTo("main", "mirror-started", { requestId });
  } catch (err) {
    logDiag("ERROR", `mirror: start_mirror failed req=${requestId}: ${errorMessage(err)}`);
    // If start succeeded but stale cleanup/response failed, make a second safe
    // attempt to prevent an unowned late stream. A stale ID is a no-op in Rust.
    if (rustStarted) {
      try {
        await invoke("stop_mirror", { requestId });
      } catch {
        // The original error is more useful to the control panel.
      }
    }
    if (requests.clear(requestId)) pending = null;
    await emitTo("main", "mirror-start-failed", {
      requestId,
      message: errorMessage(err),
    });
  }
}

// Tauri event delivery is not completion of the async command. Serialize the
// actual invoke calls as well as disabling the control-panel toggle, so older
// explicit starts cannot overtake newer ones.
let startQueue: Promise<void> = Promise.resolve();
listen<MirrorStartRequest>("mirror-start", ({ payload }) => {
  logDiag("INFO", `mirror: received mirror-start req=${payload.requestId}`);
  // Invalidate old channel handlers and async draws immediately on delivery,
  // before this request waits behind an older invoke in startQueue. Clearing
  // the canvas prevents an explicit replacement from briefly revealing pixels
  // painted by the previous request.
  requests.replace(payload.requestId);
  pending = null;
  canvas.width = 1;
  canvas.height = 1;
  ctx.fillStyle = "#000";
  ctx.fillRect(0, 0, 1, 1);
  startQueue = startQueue
    .then(() => handleStartRequest(payload))
    .catch((err) => console.error("Unexpected mirror start failure", err));
});

listen<MirrorStoppedEvent>("mirror-stopped", ({ payload }) => {
  logDiag("INFO", `mirror: received mirror-stopped req=${payload.requestId}`);
  if (!requests.matchesStopped(payload.requestId)) return;
  if (requests.clear(payload.requestId!)) pending = null;
});

listen<MirrorErrorEvent>("mirror-error", ({ payload }) => {
  logDiag("ERROR", `mirror: received mirror-error req=${payload.requestId}: ${payload.message}`);
  if (requests.clear(payload.requestId)) pending = null;
});

// The hidden mirror window exists at launch, but its listeners are ready only
// after this module executes. Repeat until acknowledged because the control
// panel may not have registered its own listener for the very first event. A
// later ready request restarts announcements if the control panel reloads.
let readyAnnouncement: number | null = null;

function announceMirrorReady() {
  void emitTo("main", "mirror-ready").catch((err) => {
    console.error("Failed to announce mirror readiness", err);
  });
}

function startReadyAnnouncements() {
  if (readyAnnouncement !== null) return;
  announceMirrorReady();
  readyAnnouncement = window.setInterval(announceMirrorReady, 500);
}

startReadyAnnouncements();
listen("mirror-ready-ack", () => {
  if (readyAnnouncement !== null) window.clearInterval(readyAnnouncement);
  readyAnnouncement = null;
});
listen("mirror-ready-request", startReadyAnnouncements);
