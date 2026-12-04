import type { AppConfig, DegradationPolicy, SessionSnapshot, TelemetrySnapshot } from "../types";

export const MIN_VIDEO_BITRATE_KBPS = 80;
export const MAX_VIDEO_BITRATE_KBPS = 100_000;
export const MIN_VIDEO_FPS = 5;
export const MAX_VIDEO_FPS = 240;

export type ResolutionMode =
  | "native"
  | "2160p"
  | "1440p"
  | "1080p"
  | "900p"
  | "720p"
  | "540p"
  | "480p"
  | "360p";

export type VideoQualityLevel =
  | "control_first"
  | "low"
  | "standard"
  | "high"
  | "ultra"
  | "crisp";

export type QuickPresetId =
  | "control_first"
  | "low_bandwidth"
  | "smooth"
  | "balanced"
  | "clarity";

export interface ResolutionOption {
  id: ResolutionMode;
  label: string;
  width: number;
  height: number;
}

export interface QualityOption {
  id: VideoQualityLevel;
  label: string;
  baseInit1080p60Kbps: number;
  base1080p60Kbps: number;
}

export interface DegradationPolicyOption {
  id: DegradationPolicy;
  label: string;
  shortLabel: string;
  description: string;
}

export interface QuickPresetOption {
  id: QuickPresetId;
  label: string;
  badge: string;
  summary: string;
  resolutionMode: ResolutionMode;
  qualityLevel: VideoQualityLevel;
  fps: number;
  targetBitrateKbps: number;
  degradationPolicy: DegradationPolicy;
  lowBandwidth?: boolean;
}

export interface BitrateCapOption {
  value: number; // 0 = auto recommended
  label: string;
  lowBandwidth?: boolean;
}

export const RESOLUTION_OPTIONS: ResolutionOption[] = [
  { id: "native", label: "自适应原屏 (Native)", width: 0, height: 0 },
  { id: "2160p", label: "4K (3840×2160)", width: 3840, height: 2160 },
  { id: "1440p", label: "2K (2560×1440)", width: 2560, height: 1440 },
  { id: "1080p", label: "1080p (1920×1080)", width: 1920, height: 1080 },
  { id: "900p", label: "900p (1600×900)", width: 1600, height: 900 },
  { id: "720p", label: "720p (1280×720)", width: 1280, height: 720 },
  { id: "540p", label: "540p (960×540)", width: 960, height: 540 },
  { id: "480p", label: "480p (854×480 · 弱网省流)", width: 854, height: 480 },
  { id: "360p", label: "360p (640×360 · 极低带宽)", width: 640, height: 360 },
];

export const QUALITY_OPTIONS: QualityOption[] = [
  {
    id: "crisp",
    label: "文本极清（细字/代码推荐）",
    baseInit1080p60Kbps: 20000,
    base1080p60Kbps: 35000,
  },
  {
    id: "ultra",
    label: "超清画质",
    baseInit1080p60Kbps: 14000,
    base1080p60Kbps: 22000,
  },
  {
    id: "high",
    label: "高清画质（默认）",
    baseInit1080p60Kbps: 8000,
    base1080p60Kbps: 12000,
  },
  {
    id: "standard",
    label: "标准均衡",
    baseInit1080p60Kbps: 4500,
    base1080p60Kbps: 6000,
  },
  {
    id: "low",
    label: "流畅省流",
    baseInit1080p60Kbps: 1500,
    base1080p60Kbps: 2500,
  },
  {
    id: "control_first",
    label: "操控优先（极低码率保键鼠）",
    baseInit1080p60Kbps: 1000,
    base1080p60Kbps: 1600,
  },
];

export const FPS_OPTIONS: number[] = [5, 8, 10, 12, 15, 30, 60, 90, 120, 144];

export const BITRATE_CAP_OPTIONS: BitrateCapOption[] = [
  { value: 0, label: "自动推荐（按分辨率/画质/帧频）" },
  { value: 80, label: "80 kbps（极限保活底线）", lowBandwidth: true },
  { value: 150, label: "150 kbps（极窄带宽 / 操控优先）", lowBandwidth: true },
  { value: 200, label: "200 kbps（极低带宽）", lowBandwidth: true },
  { value: 250, label: "250 kbps（低带宽 Relay）", lowBandwidth: true },
  { value: 300, label: "300 kbps（弱网省流）", lowBandwidth: true },
  { value: 400, label: "400 kbps（窄带均衡）", lowBandwidth: true },
  { value: 600, label: "600 kbps（轻量流畅）", lowBandwidth: true },
  { value: 1000, label: "1.0 Mbps" },
  { value: 2000, label: "2.0 Mbps" },
  { value: 4000, label: "4.0 Mbps" },
  { value: 8000, label: "8.0 Mbps" },
  { value: 15000, label: "15.0 Mbps" },
  { value: 35000, label: "35.0 Mbps" },
];

export const DEGRADATION_POLICY_OPTIONS: DegradationPolicyOption[] = [
  {
    id: "balanced",
    label: "均衡自适应 (balanced)",
    shortLabel: "均衡自适应",
    description: "在画质、帧率与键鼠延迟之间保持动态平衡",
  },
  {
    id: "control_first",
    label: "操控优先 / 极低带宽 (control_first)",
    shortLabel: "操控优先",
    description: "弱网时优先压缩画面、暂停音频与文件传输，力保鼠标键盘跟手",
  },
  {
    id: "low_bandwidth",
    label: "低带宽省流 (low_bandwidth)",
    shortLabel: "低带宽省流",
    description: "激进压低带宽占用，适配 100–500 kbps 窄带与 Relay 场景",
  },
  {
    id: "clarity",
    label: "清晰度优先 (clarity)",
    shortLabel: "清晰度优先",
    description: "优先保持较高分辨率与文字清晰度，拥塞时先降低帧率",
  },
];

export const QUICK_PRESET_OPTIONS: QuickPresetOption[] = [
  {
    id: "control_first",
    label: "操控优先 / 极低带宽",
    badge: "360p · 8fps · ≤220kbps",
    summary: "极弱网/高丢包优先保障键鼠操控，自动让路音频与文件传输",
    resolutionMode: "360p",
    qualityLevel: "control_first",
    fps: 8,
    targetBitrateKbps: 220,
    degradationPolicy: "control_first",
    lowBandwidth: true,
  },
  {
    id: "low_bandwidth",
    label: "低带宽省流",
    badge: "480p · 12fps · ≤450kbps",
    summary: "适配公网窄带与 Relay 中继，兼顾可辨识画面与稳定操作",
    resolutionMode: "480p",
    qualityLevel: "low",
    fps: 12,
    targetBitrateKbps: 450,
    degradationPolicy: "low_bandwidth",
    lowBandwidth: true,
  },
  {
    id: "smooth",
    label: "流畅模式",
    badge: "720p · 30fps · ≤3Mbps",
    summary: "常规外网办公与流畅操作",
    resolutionMode: "720p",
    qualityLevel: "low",
    fps: 30,
    targetBitrateKbps: 3000,
    degradationPolicy: "balanced",
  },
  {
    id: "balanced",
    label: "均衡高清",
    badge: "1080p · 30fps · ≤6Mbps",
    summary: "清晰度与带宽消耗均衡",
    resolutionMode: "1080p",
    qualityLevel: "standard",
    fps: 30,
    targetBitrateKbps: 6000,
    degradationPolicy: "balanced",
  },
  {
    id: "clarity",
    label: "清晰优先",
    badge: "高清晰 · 文本锐利",
    summary: "优先维持分辨率与细字清晰度，适合代码/文档阅读",
    resolutionMode: "native",
    qualityLevel: "crisp",
    fps: 60,
    targetBitrateKbps: 20000,
    degradationPolicy: "clarity",
  },
];

export function normalizeResolutionMode(mode?: string | null): ResolutionMode {
  const key = (mode ?? "").trim().toLowerCase();
  const found = RESOLUTION_OPTIONS.find((o) => o.id === key);
  return found ? found.id : "native";
}

export function normalizeQualityLevel(level?: string | null): VideoQualityLevel {
  const key = (level ?? "").trim().toLowerCase();
  if (key === "control_first" || key === "low_bandwidth" || key === "survival") {
    return "control_first";
  }
  const found = QUALITY_OPTIONS.find((o) => o.id === key);
  return found ? found.id : "high";
}

export function normalizeDegradationPolicy(policy?: string | null): DegradationPolicy {
  const key = (policy ?? "").trim().toLowerCase();
  if (key === "control_first" || key === "control" || key === "survival") {
    return "control_first";
  }
  if (key === "low_bandwidth" || key === "low_bw" || key === "narrow") {
    return "low_bandwidth";
  }
  if (key === "clarity" || key === "crisp" || key === "sharp") {
    return "clarity";
  }
  return "balanced";
}

export function getDegradationPolicyLabel(policy?: string | null): string {
  const normalized = normalizeDegradationPolicy(policy);
  return (
    DEGRADATION_POLICY_OPTIONS.find((p) => p.id === normalized)?.shortLabel ?? "均衡自适应"
  );
}

export function getResolutionDimensions(mode: string): { width: number; height: number } {
  const found = RESOLUTION_OPTIONS.find((o) => o.id === mode);
  return found ? { width: found.width, height: found.height } : { width: 0, height: 0 };
}

/**
 * Mirrors Rust `rd_core::VideoQualityLevel::bitrate_for` so UI previews and SetQuality payloads match
 * down to ultra-low-bandwidth floors (80 kbps / 5 fps).
 */
export function computeRecommendedBitrateKbps(
  resolutionMode: string,
  qualityLevel: string,
  fps: number,
  hostDisplayWidth?: number,
  hostDisplayHeight?: number
): number {
  const dims = getResolutionDimensions(resolutionMode);
  const w =
    dims.width > 0 ? dims.width : Math.min(3840, Math.max(320, hostDisplayWidth || 1920));
  const h =
    dims.height > 0 ? dims.height : Math.min(2160, Math.max(240, hostDisplayHeight || 1080));
  const f = Math.min(MAX_VIDEO_FPS, Math.max(MIN_VIDEO_FPS, fps || 60));
  const q =
    QUALITY_OPTIONS.find((o) => o.id === normalizeQualityLevel(qualityLevel)) ??
    QUALITY_OPTIONS[2];

  const areaRatio = Math.min(4.5, Math.max(0.08, (w * h) / (1920 * 1080)));
  const fpsRatio = Math.min(2.5, Math.max(0.08, f / 60));
  const scale = Math.pow(areaRatio, 0.75) * Math.pow(fpsRatio, 0.55);

  const init = Math.min(
    80_000,
    Math.max(MIN_VIDEO_BITRATE_KBPS, Math.round(q.baseInit1080p60Kbps * scale))
  );
  return Math.min(
    MAX_VIDEO_BITRATE_KBPS,
    Math.max(Math.max(init, 120), Math.round(q.base1080p60Kbps * scale))
  );
}

export interface DefaultVideoOptions {
  resolutionMode: ResolutionMode;
  qualityLevel: VideoQualityLevel;
  targetFps: number;
  targetWidth: number;
  targetHeight: number;
  targetBitrateKbps: number;
  adaptiveBitrate: boolean;
  degradationPolicy: DegradationPolicy;
  qualityPreset: string;
}

export function resolveDefaultVideoOptions(config: AppConfig | null): DefaultVideoOptions {
  const resolutionMode = normalizeResolutionMode(config?.video.resolution_mode);
  const qualityLevel = normalizeQualityLevel(config?.video.quality_level);
  const targetFps = Math.min(
    MAX_VIDEO_FPS,
    Math.max(MIN_VIDEO_FPS, config?.video.fps || 60)
  );
  const adaptiveBitrate = config?.video.adaptive_bitrate ?? true;
  const degradationPolicy = normalizeDegradationPolicy(config?.video.degradation_policy);
  const dims = getResolutionDimensions(resolutionMode);
  const recommended = computeRecommendedBitrateKbps(resolutionMode, qualityLevel, targetFps);
  const configuredMax = config?.video.max_bitrate_kbps;
  const targetBitrateKbps =
    configuredMax && configuredMax >= MIN_VIDEO_BITRATE_KBPS
      ? Math.min(recommended, configuredMax)
      : recommended;

  return {
    resolutionMode,
    qualityLevel,
    targetFps,
    targetWidth: dims.width,
    targetHeight: dims.height,
    targetBitrateKbps: Math.max(MIN_VIDEO_BITRATE_KBPS, targetBitrateKbps),
    adaptiveBitrate,
    degradationPolicy,
    qualityPreset: `${resolutionMode}:${qualityLevel}:${targetFps}fps`,
  };
}

/**
 * Resolves live QoS file-transfer budget without misinterpreting an uninitialized
 * `SessionSnapshot.file_transfer_budget_kbps == 0` default on healthy sessions as a QoS pause.
 */
export function resolveFileBudgetKbps(
  telemetry?: TelemetrySnapshot | null,
  session?: SessionSnapshot | null
): number | null {
  if (telemetry?.file_transfer_budget_kbps != null) {
    return telemetry.file_transfer_budget_kbps;
  }
  if (session?.file_transfer_budget_kbps != null && session.file_transfer_budget_kbps > 0) {
    return session.file_transfer_budget_kbps;
  }
  if (
    session?.file_transfer_budget_kbps === 0 &&
    (session.degraded || session.low_bandwidth_mode || session.state === "degraded")
  ) {
    return 0;
  }
  return null;
}
