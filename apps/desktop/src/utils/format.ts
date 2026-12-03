export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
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
