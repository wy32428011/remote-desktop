export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
}

export function formatBitrateKbps(kbps: number, mbpsDecimals = 2): string {
  if (!Number.isFinite(kbps) || kbps <= 0) return "0 kbps";
  if (kbps < 1000) {
    return `${Math.round(kbps)} kbps`;
  }
  return `${(kbps / 1000).toFixed(mbpsDecimals)} Mbps`;
}

export function formatTransferRate(bytesPerSec: number): string {
  if (!Number.isFinite(bytesPerSec) || bytesPerSec <= 0) return "0 B/s";
  return `${formatBytes(bytesPerSec)}/s`;
}

export function formatBundleKind(kind: string): string {
  switch (kind) {
    case "nsis":
      return "NSIS 安装版 (.exe)";
    case "msi":
      return "MSI 安装版 (.msi)";
    default:
      return "开发 / 便携运行";
  }
}

export function formatTimestampMs(unixMs?: number | null): string {
  if (!unixMs) return "尚未检查";
  try {
    return new Date(unixMs).toLocaleString("zh-CN", { hour12: false });
  } catch {
    return String(unixMs);
  }
}

export function formatIsoDate(iso?: string | null): string {
  if (!iso) return "未知日期";
  try {
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return iso;
    return d.toLocaleString("zh-CN", { hour12: false });
  } catch {
    return iso;
  }
}
