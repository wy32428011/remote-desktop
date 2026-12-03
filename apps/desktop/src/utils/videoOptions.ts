export type ResolutionMode = "native" | "2160p" | "1440p" | "1080p" | "900p" | "720p" | "540p";
export type VideoQualityLevel = "low" | "standard" | "high" | "ultra" | "crisp";

export interface ResolutionOption {
  id: ResolutionMode;
  label: string;
  width: number;
  height: number;
}

export interface QualityOption {
  id: VideoQualityLevel;
  label: string;
  base1080p60Kbps: number;
}

export const RESOLUTION_OPTIONS: ResolutionOption[] = [
  { id: "native", label: "自适应原屏 (Native)", width: 0, height: 0 },
  { id: "2160p", label: "4K (3840×2160)", width: 3840, height: 2160 },
  { id: "1440p", label: "2K (2560×1440)", width: 2560, height: 1440 },
  { id: "1080p", label: "1080p (1920×1080)", width: 1920, height: 1080 },
  { id: "900p", label: "900p (1600×900)", width: 1600, height: 900 },
  { id: "720p", label: "720p (1280×720)", width: 1280, height: 720 },
  { id: "540p", label: "540p (960×540)", width: 960, height: 540 },
];

export const QUALITY_OPTIONS: QualityOption[] = [
  { id: "crisp", label: "文本极清（细字/代码推荐）", base1080p60Kbps: 35000 },
  { id: "ultra", label: "超清画质", base1080p60Kbps: 22000 },
  { id: "high", label: "高清画质（默认）", base1080p60Kbps: 12000 },
  { id: "standard", label: "标准均衡", base1080p60Kbps: 6000 },
  { id: "low", label: "流畅省流", base1080p60Kbps: 2500 },
];

export const FPS_OPTIONS: number[] = [15, 30, 60, 90, 120, 144];

export function getResolutionDimensions(mode: string): { width: number; height: number } {
  const found = RESOLUTION_OPTIONS.find((o) => o.id === mode);
  return found ? { width: found.width, height: found.height } : { width: 0, height: 0 };
}

/**
 * Mirrors Rust `rd_core::VideoQualityLevel::bitrate_for` so UI previews and SetQuality payloads match.
 */
export function computeRecommendedBitrateKbps(
  resolutionMode: string,
  qualityLevel: string,
  fps: number,
  hostDisplayWidth?: number,
  hostDisplayHeight?: number
): number {
  const dims = getResolutionDimensions(resolutionMode);
  const w = dims.width > 0 ? dims.width : Math.min(3840, Math.max(640, hostDisplayWidth || 1920));
  const h = dims.height > 0 ? dims.height : Math.min(2160, Math.max(360, hostDisplayHeight || 1080));
  const f = Math.min(240, Math.max(15, fps || 60));
  const q = QUALITY_OPTIONS.find((o) => o.id === qualityLevel) ?? QUALITY_OPTIONS[2];

  const areaRatio = Math.min(4.5, Math.max(0.18, (w * h) / (1920 * 1080)));
  const fpsRatio = Math.min(2.5, Math.max(0.25, f / 60));
  const scale = Math.pow(areaRatio, 0.75) * Math.pow(fpsRatio, 0.55);

  return Math.min(100000, Math.max(600, Math.round(q.base1080p60Kbps * scale)));
}
