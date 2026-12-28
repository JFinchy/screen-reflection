import assert from "node:assert/strict";
import test from "node:test";
import {
  AsyncDragController,
  FrameApplyQueue,
  clampAspectLockedGuideSize,
  clampGuideSize,
  computeFrameRectFromPhysical,
  isValidGuideSize,
  mirrorRegionRetryDelayMs,
  shouldRescheduleMirrorRegionInFinally,
  type FrameRect,
} from "../src/guideMath.ts";

test("computeFrameRectFromPhysical uses each strip's own scale factor", () => {
  // 2x top (y=900pt -> 1800px) + 1x bottom (y=1300pt, h=18pt)
  assert.deepEqual(
    computeFrameRectFromPhysical({
      topX: 200,
      topY: 1800,
      topWidth: 1600,
      topScale: 2,
      bottomY: 1300,
      bottomHeight: 18,
      bottomScale: 1,
    }),
    { x: 100, y: 900, width: 800, height: 418 },
  );

  // 1x top (y=-100pt) + 2x bottom (y=382pt, h=18pt -> 764px, 36px)
  assert.deepEqual(
    computeFrameRectFromPhysical({
      topX: 100,
      topY: -100,
      topWidth: 800,
      topScale: 1,
      bottomY: 764,
      bottomHeight: 36,
      bottomScale: 2,
    }),
    { x: 100, y: -100, width: 800, height: 500 },
  );

  // Collapsed or invalid scales return null.
  assert.equal(
    computeFrameRectFromPhysical({
      topX: 0,
      topY: 0,
      topWidth: 200,
      topScale: 1,
      bottomY: 18,
      bottomHeight: 18,
      bottomScale: 1,
    }),
    null,
  );
  assert.equal(
    computeFrameRectFromPhysical({
      topX: 0,
      topY: 0,
      topWidth: 400,
      topScale: 0,
      bottomY: 300,
      bottomHeight: 18,
      bottomScale: 1,
    }),
    null,
  );
});

test("guide size validation and clamping prevent collapsing below minimum", () => {
  assert.equal(isValidGuideSize(0, 540), false);
  assert.equal(isValidGuideSize(Number.NaN, 540), false);
  assert.equal(isValidGuideSize(8, 540), false);
  assert.equal(isValidGuideSize(36, 540), false);
  assert.equal(isValidGuideSize(80, 80), true);
  assert.equal(isValidGuideSize(960, 540), true);

  assert.deepEqual(clampGuideSize(0, Number.NaN), { width: 80, height: 80 });
  assert.deepEqual(clampGuideSize(8, 36), { width: 80, height: 80 });
  assert.deepEqual(clampGuideSize(960.4, 540.6), { width: 960, height: 541 });

  // 16:9 width=100 would derive height=56 (<80); clamp both axes while preserving ratio.
  const hForW = (w: number) => Math.round((w * 9) / 16);
  const wForH = (h: number) => Math.round((h * 16) / 9);
  assert.deepEqual(clampAspectLockedGuideSize("width", 100, 540, hForW, wForH), {
    width: 142,
    height: 80,
  });
  assert.deepEqual(clampAspectLockedGuideSize("height", 960, 80, hForW, wForH), {
    width: 142,
    height: 80,
  });
  assert.deepEqual(clampAspectLockedGuideSize("width", 960, 540, hForW, wForH), {
    width: 960,
    height: 540,
  });
});

test("FrameApplyQueue serializes applies, coalesces intermediates, and recovers from errors", async () => {
  const scheduled: Array<() => void> = [];
  const applied: FrameRect[] = [];
  let inFlight = 0;
  let maxInFlight = 0;
  let releaseFirst!: () => void;
  let failOnce = true;

  const queue = new FrameApplyQueue(
    async (frame) => {
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      applied.push(frame);
      if (applied.length === 1) {
        await new Promise<void>((resolve) => {
          releaseFirst = resolve;
        });
      }
      inFlight -= 1;
      if (failOnce) {
        failOnce = false;
        throw new Error("transient IPC failure");
      }
    },
    (cb) => {
      scheduled.push(cb);
    },
  );

  const f1: FrameRect = { x: 1, y: 1, width: 100, height: 100 };
  const f2: FrameRect = { x: 2, y: 2, width: 200, height: 200 };
  const f3: FrameRect = { x: 3, y: 3, width: 300, height: 300 };

  queue.enqueue(f1);
  assert.equal(scheduled.length, 1);
  scheduled.shift()!();

  // Enqueue two more while f1 is in flight — must coalesce and not overlap.
  queue.enqueue(f2);
  queue.enqueue(f3);
  assert.equal(scheduled.length, 0);
  assert.equal(applied.length, 1);

  releaseFirst();
  await new Promise((r) => setImmediate(r));

  assert.equal(scheduled.length, 1);
  scheduled.shift()!();
  await new Promise((r) => setImmediate(r));

  assert.equal(maxInFlight, 1);
  assert.deepEqual(applied, [f1, f3]);
});

function createFakeWindow() {
  const listeners = new Map<string, Set<(e: any) => void>>();
  return {
    add(type: string, fn: (e: any) => void) {
      let set = listeners.get(type);
      if (!set) {
        set = new Set();
        listeners.set(type, set);
      }
      set.add(fn);
    },
    remove(type: string, fn: (e: any) => void) {
      listeners.get(type)?.delete(fn);
    },
    emit(type: string, event: any = {}) {
      for (const fn of [...(listeners.get(type) ?? [])]) {
        fn(event);
      }
    },
    count() {
      let total = 0;
      for (const set of listeners.values()) total += set.size;
      return total;
    },
  };
}

test("AsyncDragController cancels on quick mouseup/blur before readStartFrame resolves", async () => {
  const win = createFakeWindow();
  const controller = new AsyncDragController<FrameRect, { buttons?: number }>();
  let resolveFrame!: (frame: FrameRect) => void;
  let started = false;

  const p = controller.start({
    readStartFrame: () => new Promise((r) => (resolveFrame = r)),
    onStart: () => {
      started = true;
    },
    onMove: () => {},
    addWindowListener: (t, fn) => win.add(t, fn),
    removeWindowListener: (t, fn) => win.remove(t, fn),
  });

  // Quick click release before readStartFrame resolves.
  win.emit("mouseup");
  resolveFrame({ x: 0, y: 0, width: 200, height: 200 });
  await p;

  assert.equal(started, false);
  assert.equal(controller.isDragging, false);
  assert.equal(win.count(), 0);
});

test("AsyncDragController ends active drag on blur or mousemove without button held", async () => {
  const win = createFakeWindow();
  const controller = new AsyncDragController<FrameRect, { buttons?: number }>();
  let moves = 0;

  await controller.start({
    readStartFrame: async () => ({ x: 10, y: 10, width: 200, height: 200 }),
    onMove: () => {
      moves += 1;
    },
    addWindowListener: (t, fn) => win.add(t, fn),
    removeWindowListener: (t, fn) => win.remove(t, fn),
  });

  assert.equal(controller.isDragging, true);
  win.emit("mousemove", { buttons: 1 });
  assert.equal(moves, 1);

  // Released outside window: next mousemove has buttons === 0.
  win.emit("mousemove", { buttons: 0 });
  assert.equal(moves, 1);
  assert.equal(controller.isDragging, false);
  assert.equal(win.count(), 0);

  // Active drag also ends cleanly on blur.
  await controller.start({
    readStartFrame: async () => ({ x: 10, y: 10, width: 200, height: 200 }),
    onMove: () => {
      moves += 1;
    },
    addWindowListener: (t, fn) => win.add(t, fn),
    removeWindowListener: (t, fn) => win.remove(t, fn),
  });
  win.emit("blur");
  assert.equal(controller.isDragging, false);
  assert.equal(win.count(), 0);
});

test("mirror region retry backoff is preserved instead of overwritten in finally", () => {
  assert.equal(mirrorRegionRetryDelayMs(1), 250);
  assert.equal(mirrorRegionRetryDelayMs(2), 500);
  assert.equal(mirrorRegionRetryDelayMs(3), 1000);

  // Backoff timer already scheduled in catch -> do not overwrite in finally.
  assert.equal(shouldRescheduleMirrorRegionInFinally(true, true), false);
  // Mid-flight timer fired or no timer exists yet -> reschedule normally.
  assert.equal(shouldRescheduleMirrorRegionInFinally(true, false), true);
  // Nothing queued -> do not schedule.
  assert.equal(shouldRescheduleMirrorRegionInFinally(false, false), false);
});
