export interface MonitorInfo {
  name: string | null;
  x: number;
  y: number;
  width: number;
  height: number;
  scaleFactor: number;
  isPrimary: boolean;
}

export type Aspect = "16:9" | "4:3" | "1:1" | "free";

const RATIOS: Record<Exclude<Aspect, "free">, number> = {
  "16:9": 16 / 9,
  "4:3": 4 / 3,
  "1:1": 1,
};

export function heightForWidth(width: number, aspect: Aspect): number {
  return aspect === "free" ? width : Math.round(width / RATIOS[aspect]);
}

export function widthForHeight(height: number, aspect: Aspect): number {
  return aspect === "free" ? height : Math.round(height * RATIOS[aspect]);
}

export type ResolutionTarget = "720p" | "1080p" | "4k";

const TARGET_PX: Record<ResolutionTarget, [number, number]> = {
  "720p": [1280, 720],
  "1080p": [1920, 1080],
  "4k": [3840, 2160],
};

// Recommended guide size IN POINTS for a target physical-pixel resolution.
export function recommendedPointSize(
  scaleFactor: number,
  target: ResolutionTarget,
): { width: number; height: number } {
  const [pw, ph] = TARGET_PX[target];
  return {
    width: Math.round(pw / scaleFactor),
    height: Math.round(ph / scaleFactor),
  };
}

export function classifySize(
  physicalW: number,
  physicalH: number,
): { label: string; detail: string } {
  if (physicalW < 640 || physicalH < 360) {
    return {
      label: "Too small",
      detail: "Below 640×360px — viewer tiles will look soft or hard to read.",
    };
  }
  if (physicalW <= 3840 && physicalH <= 2160) {
    return {
      label: "Good",
      detail: "Within common call encode resolutions (720p–4K).",
    };
  }
  return {
    label: "Oversized",
    detail:
      "Above 4K — Zoom/Slack will downscale it anyway, so you're not gaining sharpness.",
  };
}
