export interface FrameRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

// Thickness (in points) of each border-strip window — this is both the
// visual line's hit zone and the size of the corner resize handles.
export const BORDER = 18;
export const MIN_GUIDE_SIZE = 80;

export interface PhysicalGuideBounds {
  topX: number;
  topY: number;
  topWidth: number;
  topScale: number;
  bottomY: number;
  bottomHeight: number;
  bottomScale: number;
}

export function computeFrameRectFromPhysical(bounds: PhysicalGuideBounds): FrameRect | null {
  const { topX, topY, topWidth, topScale, bottomY, bottomHeight, bottomScale } = bounds;
  if (
    !Number.isFinite(topScale) ||
    topScale <= 0 ||
    !Number.isFinite(bottomScale) ||
    bottomScale <= 0
  ) {
    return null;
  }
  const x = topX / topScale;
  const y = topY / topScale;
  const width = topWidth / topScale;
  const height = (bottomY + bottomHeight) / bottomScale - y;
  if (!Number.isFinite(x) || !Number.isFinite(y) || width <= BORDER * 2 || height <= BORDER * 2) {
    return null;
  }
  return { x, y, width, height };
}

export function isValidGuideSize(width: number, height: number): boolean {
  return (
    Number.isFinite(width) &&
    Number.isFinite(height) &&
    width >= MIN_GUIDE_SIZE &&
    height >= MIN_GUIDE_SIZE
  );
}

export function clampGuideSize(width: number, height: number): { width: number; height: number } {
  const safeWidth = Number.isFinite(width) ? Math.max(MIN_GUIDE_SIZE, Math.round(width)) : MIN_GUIDE_SIZE;
  const safeHeight = Number.isFinite(height)
    ? Math.max(MIN_GUIDE_SIZE, Math.round(height))
    : MIN_GUIDE_SIZE;
  return { width: safeWidth, height: safeHeight };
}

export function clampAspectLockedGuideSize(
  editedAxis: "width" | "height",
  width: number,
  height: number,
  heightForWidthFn: (w: number) => number,
  widthForHeightFn: (h: number) => number,
): { width: number; height: number } {
  const clamped = clampGuideSize(width, height);
  if (editedAxis === "width") {
    const derivedHeight = heightForWidthFn(clamped.width);
    if (derivedHeight < MIN_GUIDE_SIZE) {
      return {
        width: Math.max(MIN_GUIDE_SIZE, Math.round(widthForHeightFn(MIN_GUIDE_SIZE))),
        height: MIN_GUIDE_SIZE,
      };
    }
    return { width: clamped.width, height: Math.round(derivedHeight) };
  }
  const derivedWidth = widthForHeightFn(clamped.height);
  if (derivedWidth < MIN_GUIDE_SIZE) {
    return {
      width: MIN_GUIDE_SIZE,
      height: Math.max(MIN_GUIDE_SIZE, Math.round(heightForWidthFn(MIN_GUIDE_SIZE))),
    };
  }
  return { width: Math.round(derivedWidth), height: clamped.height };
}

/**
 * Serializes async frame applies so dragging never launches overlapping
 * multi-window IPC sequences that can interleave or emit stale geometry.
 */
export class FrameApplyQueue {
  private readonly apply: (frame: FrameRect) => Promise<void>;
  private readonly schedule: (cb: () => void) => void;
  private readonly onError?: (err: unknown) => void;
  private pending: FrameRect | null = null;
  private scheduled = false;
  private inFlight = false;

  constructor(
    apply: (frame: FrameRect) => Promise<void>,
    schedule: (cb: () => void) => void,
    onError?: (err: unknown) => void,
  ) {
    this.apply = apply;
    this.schedule = schedule;
    this.onError = onError;
  }

  enqueue(frame: FrameRect): void {
    this.pending = frame;
    if (this.scheduled || this.inFlight) return;
    this.scheduled = true;
    this.schedule(() => {
      void this.flush();
    });
  }

  private async flush(): Promise<void> {
    this.scheduled = false;
    if (this.inFlight || !this.pending) return;

    const frame = this.pending;
    this.pending = null;
    this.inFlight = true;
    try {
      await this.apply(frame);
    } catch (err) {
      this.onError?.(err);
    } finally {
      this.inFlight = false;
      if (this.pending && !this.scheduled) {
        this.scheduled = true;
        this.schedule(() => {
          void this.flush();
        });
      }
    }
  }
}

export interface AsyncDragOptions<TFrame, TEvent extends { buttons?: number }> {
  readStartFrame: () => Promise<TFrame | null>;
  onStart?: (frame: TFrame) => void;
  onMove: (event: TEvent, startFrame: TFrame) => void;
  onEnd?: () => void;
  addWindowListener: (type: "mousemove" | "mouseup" | "blur", listener: (e: any) => void) => void;
  removeWindowListener: (type: "mousemove" | "mouseup" | "blur", listener: (e: any) => void) => void;
}

export class AsyncDragController<TFrame, TEvent extends { buttons?: number } = MouseEvent> {
  private pending = false;
  private active = false;
  private cleanupActive: (() => void) | null = null;

  get isDragging(): boolean {
    return this.active;
  }

  get isPending(): boolean {
    return this.pending;
  }

  async start(options: AsyncDragOptions<TFrame, TEvent>): Promise<void> {
    if (this.active || this.pending) return;
    this.pending = true;

    let cancelled = false;
    const cancelBeforeStart = () => {
      cancelled = true;
    };
    options.addWindowListener("mouseup", cancelBeforeStart);
    options.addWindowListener("blur", cancelBeforeStart);

    let startFrame: TFrame | null = null;
    try {
      startFrame = await options.readStartFrame();
    } finally {
      options.removeWindowListener("mouseup", cancelBeforeStart);
      options.removeWindowListener("blur", cancelBeforeStart);
      this.pending = false;
    }

    if (cancelled || !startFrame) return;

    this.active = true;
    options.onStart?.(startFrame);

    const endDrag = () => {
      if (!this.active) return;
      this.active = false;
      options.removeWindowListener("mousemove", handleMove);
      options.removeWindowListener("mouseup", endDrag);
      options.removeWindowListener("blur", endDrag);
      this.cleanupActive = null;
      options.onEnd?.();
    };

    const handleMove = (event: TEvent) => {
      if (typeof event.buttons === "number" && (event.buttons & 1) === 0) {
        endDrag();
        return;
      }
      options.onMove(event, startFrame);
    };

    this.cleanupActive = endDrag;
    options.addWindowListener("mousemove", handleMove);
    options.addWindowListener("mouseup", endDrag);
    options.addWindowListener("blur", endDrag);
  }

  cancel(): void {
    this.cleanupActive?.();
  }
}

export function mirrorRegionRetryDelayMs(retryCount: number): number {
  const exponent = Math.max(0, retryCount - 1);
  return 250 * 2 ** exponent;
}

export function shouldRescheduleMirrorRegionInFinally(
  hasQueued: boolean,
  hasPendingTimer: boolean,
): boolean {
  return hasQueued && !hasPendingTimer;
}
