import React, { useState } from "react";
import {
  Activity,
  AlertTriangle,
  CheckCircle2,
  Cloud,
  Download,
  FolderOpen,
  KeyRound,
  Radio,
  RefreshCw,
  ShieldCheck,
  Trash2,
  XCircle,
} from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type {
  CloudflaredBinarySource,
  CloudflareTunnelProtocol,
  DedicatedChannelProbeResult,
  EmbeddedRelayAccessMode,
  EmbeddedRelaySettings,
  NetworkMode,
  TunnelRuntimePhase,
} from "../types";
import { formatBytes } from "../utils/format";

export const DEFAULT_EMBEDDED_RELAY: EmbeddedRelaySettings = {
  enabled: false,
  local_port: 3340,
  public_url: "",
  cloudflared_enabled: true,
  cloudflared_path: "",
  tunnel_protocol: "http2",
  access_mode: "trusted_and_invites",
  allowlist_endpoint_ids: [],
  auto_register_local_relay: true,
};

interface DedicatedChannelCardProps {
  networkMode: NetworkMode;
  value: EmbeddedRelaySettings;
  allowlistText: string;
  onChange: (next: EmbeddedRelaySettings) => void;
  onAllowlistTextChange: (text: string) => void;
}

function formatBinarySource(source?: CloudflaredBinarySource): string {
  switch (source) {
    case "custom_path":
      return "自定义路径";
    case "managed_dir":
      return "内置管理目录";
    case "system_path":
      return "系统 PATH";
    default:
      return "未检测到";
  }
}

function formatTunnelPhase(phase?: TunnelRuntimePhase): {
  label: string;
  tone: string;
} {
  switch (phase) {
    case "connected":
      return {
        label: "隧道已连通",
        tone: "bg-emerald-500/15 border-emerald-500/35 text-emerald-300",
      };
    case "starting":
      return {
        label: "启动连接中",
        tone: "bg-cyan-500/15 border-cyan-500/35 text-cyan-300",
      };
    case "reconnecting":
      return {
        label: "断线退避重连中",
        tone: "bg-amber-500/15 border-amber-500/35 text-amber-300",
      };
    case "waiting_binary":
      return {
        label: "待安装 cloudflared",
        tone: "bg-amber-500/15 border-amber-500/35 text-amber-300",
      };
    case "waiting_token":
      return {
        label: "待配置 Tunnel Token",
        tone: "bg-amber-500/15 border-amber-500/35 text-amber-300",
      };
    case "error":
      return {
        label: "运行异常",
        tone: "bg-rose-500/15 border-rose-500/35 text-rose-300",
      };
    default:
      return {
        label: "未运行",
        tone: "bg-slate-800 border-slate-700 text-slate-400",
      };
  }
}

export const DedicatedChannelCard: React.FC<DedicatedChannelCardProps> = ({
  networkMode,
  value,
  allowlistText,
  onChange,
  onAllowlistTextChange,
}) => {
  const status = useAppStore((s) => s.dedicatedChannel);
  const setDedicatedChannel = useAppStore((s) => s.setDedicatedChannel);
  const pushToast = useAppStore((s) => s.pushToast);

  const [tokenInput, setTokenInput] = useState("");
  const [savingToken, setSavingToken] = useState(false);
  const [clearingToken, setClearingToken] = useState(false);
  const [detecting, setDetecting] = useState(false);
  const [downloading, setDownloading] = useState(false);
  const [probing, setProbing] = useState(false);
  const [probeResult, setProbeResult] = useState<DedicatedChannelProbeResult | null>(null);

  const modeSuppressesRelay = networkMode === "lan_only" || networkMode === "direct_only";
  const dl = status?.download;
  const dlActive =
    downloading ||
    dl?.phase === "checking" ||
    dl?.phase === "downloading" ||
    dl?.phase === "verifying";

  const tunnelBadge = formatTunnelPhase(status?.tunnel.phase);
  const relayRunning = Boolean(status?.embedded_relay.running);
  const binInstalled = Boolean(status?.cloudflared_binary.installed);
  const tokenConfigured = Boolean(status?.token_configured);

  const handleDetectBinary = async () => {
    setDetecting(true);
    try {
      const next = await api.detectCloudflaredBinary();
      setDedicatedChannel(next);
      if (next.cloudflared_binary.installed) {
        pushToast(
          "success",
          `检测到 cloudflared (${next.cloudflared_binary.version ?? "已安装"})`
        );
      } else {
        pushToast("info", "暂未检测到 cloudflared，可点击「一键下载」自动安装官方校验版本");
      }
    } catch (e) {
      pushToast("error", `检测 cloudflared 失败: ${String(e)}`);
    } finally {
      setDetecting(false);
    }
  };

  const handleDownloadBinary = async () => {
    setDownloading(true);
    try {
      const next = await api.downloadCloudflaredBinary();
      setDedicatedChannel(next);
      pushToast(
        "success",
        `cloudflared 下载并通过 SHA-256 校验 (${next.cloudflared_binary.version ?? "就绪"})`
      );
    } catch (e) {
      pushToast("error", `下载 cloudflared 失败: ${String(e)}`);
    } finally {
      setDownloading(false);
    }
  };

  const handlePickBinary = async () => {
    try {
      const picked = await api.pickCloudflaredBinary();
      if (picked) {
        onChange({ ...value, cloudflared_path: picked });
        pushToast("info", "已选中自定义 cloudflared 路径，请点击右上角「保存配置」使其生效");
      }
    } catch (e) {
      pushToast("error", `选择文件失败: ${String(e)}`);
    }
  };

  const handleSaveToken = async () => {
    const trimmed = tokenInput.trim();
    if (!trimmed) {
      pushToast("warn", "请先粘贴 Cloudflare Tunnel Token（或完整 service install 命令）");
      return;
    }
    setSavingToken(true);
    try {
      const next = await api.setCloudflareTunnelToken(trimmed);
      setDedicatedChannel(next);
      setTokenInput("");
      pushToast("success", "Cloudflare Tunnel Token 已通过 DPAPI 加密保存");
    } catch (e) {
      pushToast("error", `保存 Tunnel Token 失败: ${String(e)}`);
    } finally {
      setSavingToken(false);
    }
  };

  const handleClearToken = async () => {
    setClearingToken(true);
    try {
      const next = await api.clearCloudflareTunnelToken();
      setDedicatedChannel(next);
      setTokenInput("");
      pushToast("info", "已清除本地加密保存的 Cloudflare Tunnel Token 并停止隧道");
    } catch (e) {
      pushToast("error", `清除 Tunnel Token 失败: ${String(e)}`);
    } finally {
      setClearingToken(false);
    }
  };

  const handleProbe = async () => {
    setProbing(true);
    try {
      const res = await api.testDedicatedChannel(value.public_url);
      setProbeResult(res);
      if (res.local_relay_ok && res.public_ws_ok) {
        pushToast(
          "success",
          `专用通道全链路连通正常（WebSocket 101 · ${res.public_rtt_ms ?? "-"} ms）`
        );
      } else if (res.local_relay_ok && !value.public_url.trim()) {
        pushToast("info", "本地内嵌 Relay 健康检查通过，请填写公网域名后继续验证公网握手");
      } else {
        pushToast("warn", "专用通道探测存在未通过项，请查看下方检测明细");
      }
    } catch (e) {
      pushToast("error", `连通性检测失败: ${String(e)}`);
    } finally {
      setProbing(false);
    }
  };

  return (
    <div className="console-card rounded-xl p-5 space-y-4 lg:col-span-2 border border-cyan-500/20">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
            <Radio className="w-4 h-4 text-cyan-400" />
            <span>内置专用通道（内嵌 iroh-relay + Cloudflare Tunnel）</span>
          </h2>
          <p className="text-[11px] text-slate-400 mt-0.5">
            无需云服务器与公网 IP：被控端内置回环中继 + 托管出站隧道，借助你的 Cloudflare 免费域名提供专属中继与打洞信令通道
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <span
            className={`px-2.5 py-1 rounded-md border text-[11px] font-mono ${
              modeSuppressesRelay && value.enabled
                ? "bg-amber-500/15 border-amber-500/35 text-amber-300"
                : status?.enabled && relayRunning
                  ? "bg-emerald-500/15 border-emerald-500/35 text-emerald-300"
                  : value.enabled
                    ? "bg-cyan-500/15 border-cyan-500/35 text-cyan-300"
                    : "bg-slate-800 border-slate-700 text-slate-400"
            }`}
          >
            {modeSuppressesRelay && value.enabled
              ? "已被当前网络模式禁用"
              : status?.enabled && relayRunning
                ? "专用通道运行中"
                : value.enabled
                  ? "待保存生效"
                  : "已关闭（默认）"}
          </span>

          <button
            type="button"
            disabled={probing}
            onClick={() => void handleProbe()}
            className="px-3 py-1.5 rounded-lg bg-cyan-500/15 hover:bg-cyan-500/25 border border-cyan-500/40 text-xs font-medium text-cyan-200 flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
          >
            <Activity className={`w-3.5 h-3.5 ${probing ? "animate-pulse" : ""}`} />
            <span>{probing ? "检测中..." : "检测专用通道连通性"}</span>
          </button>
        </div>
      </div>

      {/* Live 3-Column Runtime Status Cards */}
      <div className="grid grid-cols-1 md:grid-cols-3 gap-3 text-xs">
        {/* 1. Embedded Relay Status */}
        <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-3.5 space-y-2">
          <div className="flex items-center justify-between gap-2">
            <span className="text-slate-300 font-medium flex items-center gap-1.5">
              <ShieldCheck className="w-3.5 h-3.5 text-emerald-400" />
              <span>内嵌 iroh-relay (回环)</span>
            </span>
            <span
              className={`px-1.5 py-0.5 rounded border text-[10px] font-mono ${
                relayRunning
                  ? "bg-emerald-500/15 border-emerald-500/35 text-emerald-300"
                  : "bg-slate-800 border-slate-700 text-slate-400"
              }`}
            >
              {relayRunning ? "RUNNING" : "STOPPED"}
            </span>
          </div>
          <div className="font-mono text-[11px] text-cyan-300 truncate">
            {status?.embedded_relay.listen_addr ?? `127.0.0.1:${value.local_port || 3340}`}
          </div>
          <div className="text-[11px] text-slate-400 flex flex-wrap gap-x-3 gap-y-0.5 font-mono">
            <span>活跃: {status?.embedded_relay.active_clients ?? 0}</span>
            <span className="text-emerald-400/90">
              放行: {status?.embedded_relay.allowed_connects ?? 0}
            </span>
            <span className="text-amber-400/90">
              拦截: {status?.embedded_relay.denied_connects ?? 0}
            </span>
          </div>
        </div>

        {/* 2. cloudflared Binary Status & On-demand Download */}
        <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-3.5 space-y-2">
          <div className="flex items-center justify-between gap-2">
            <span className="text-slate-300 font-medium flex items-center gap-1.5">
              <Cloud className="w-3.5 h-3.5 text-cyan-400" />
              <span>cloudflared 客户端</span>
            </span>
            <span
              className={`px-1.5 py-0.5 rounded border text-[10px] font-mono ${
                binInstalled
                  ? "bg-emerald-500/15 border-emerald-500/35 text-emerald-300"
                  : "bg-amber-500/15 border-amber-500/35 text-amber-300"
              }`}
            >
              {binInstalled ? "已安装" : "未安装"}
            </span>
          </div>
          <div
            className="text-[11px] text-slate-400 truncate font-mono"
            title={status?.cloudflared_binary.path ?? ""}
          >
            {binInstalled
              ? `${formatBinarySource(status?.cloudflared_binary.source)} · ${
                  status?.cloudflared_binary.version ?? "版本未知"
                }`
              : "支持按需检测或官方 GitHub SHA-256 校验一键下载"}
          </div>

          {dlActive && dl && (
            <div className="space-y-1">
              <div className="flex items-center justify-between text-[10px] font-mono text-cyan-300">
                <span>
                  {dl.phase === "checking"
                    ? "查询官方 Release..."
                    : dl.phase === "verifying"
                      ? "校验 SHA-256 与可执行头..."
                      : `下载中 ${Math.round(dl.progress_percent)}%`}
                </span>
                {dl.total_bytes ? (
                  <span>
                    {formatBytes(dl.downloaded_bytes)} / {formatBytes(dl.total_bytes)}
                  </span>
                ) : null}
              </div>
              <div className="h-1.5 rounded-full bg-slate-800 overflow-hidden">
                <div
                  className="h-full bg-cyan-400 transition-all duration-150"
                  style={{
                    width: `${Math.min(100, Math.max(5, Math.round(dl.progress_percent || 8)))}%`,
                  }}
                />
              </div>
            </div>
          )}

          <div className="flex flex-wrap items-center gap-1.5 pt-0.5">
            <button
              type="button"
              disabled={detecting || dlActive}
              onClick={() => void handleDetectBinary()}
              className="px-2 py-1 rounded bg-slate-800 hover:bg-slate-700 border border-slate-700 text-[11px] text-slate-200 flex items-center gap-1 cursor-pointer disabled:opacity-50"
            >
              <RefreshCw className={`w-3 h-3 ${detecting ? "animate-spin" : ""}`} />
              <span>重新检测</span>
            </button>
            <button
              type="button"
              disabled={dlActive}
              onClick={() => void handleDownloadBinary()}
              className="px-2 py-1 rounded bg-cyan-500/20 hover:bg-cyan-500/30 border border-cyan-500/40 text-[11px] font-medium text-cyan-200 flex items-center gap-1 cursor-pointer disabled:opacity-50"
            >
              <Download className="w-3 h-3" />
              <span>{dlActive ? "安装中..." : binInstalled ? "更新下载" : "一键下载"}</span>
            </button>
            <button
              type="button"
              disabled={dlActive}
              onClick={() => void handlePickBinary()}
              className="px-2 py-1 rounded bg-slate-800 hover:bg-slate-700 border border-slate-700 text-[11px] text-slate-300 flex items-center gap-1 cursor-pointer disabled:opacity-50"
            >
              <FolderOpen className="w-3 h-3" />
              <span>手动选择</span>
            </button>
          </div>
        </div>

        {/* 3. Cloudflare Tunnel Runtime Status */}
        <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-3.5 space-y-2">
          <div className="flex items-center justify-between gap-2">
            <span className="text-slate-300 font-medium">Cloudflare Tunnel 隧道</span>
            <span className={`px-1.5 py-0.5 rounded border text-[10px] font-mono ${tunnelBadge.tone}`}>
              {tunnelBadge.label}
            </span>
          </div>
          <div className="text-[11px] text-slate-300 font-mono flex items-center justify-between">
            <span>边缘注册通道: {status?.tunnel.registered_connections ?? 0} 条</span>
            {(status?.tunnel.restart_count ?? 0) > 0 && (
              <span className="text-amber-300">重启: {status?.tunnel.restart_count}</span>
            )}
          </div>
          <div
            className="text-[11px] text-slate-500 truncate"
            title={status?.tunnel.last_error ?? status?.tunnel.last_log_hint ?? ""}
          >
            {status?.tunnel.last_error ? (
              <span className="text-rose-300">{status.tunnel.last_error}</span>
            ) : status?.tunnel.last_log_hint ? (
              status.tunnel.last_log_hint
            ) : (
              "仅出站 443 连接，关闭客户端时自动回收子进程"
            )}
          </div>
        </div>
      </div>

      {/* Mode Suppression or Runtime Error Warning */}
      {modeSuppressesRelay && value.enabled && (
        <div className="rounded-lg bg-amber-500/10 border border-amber-500/30 px-3 py-2 text-[11px] text-amber-200 flex items-start gap-2">
          <AlertTriangle className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" />
          <span>
            当前网络模式为 <code className="font-mono">{networkMode}</code>，安全策略已强制禁用内置
            Relay 与外网隧道。请先在上方将网络模式切回 <code className="font-mono">auto</code> 或{" "}
            <code className="font-mono">private</code> 并保存配置。
          </span>
        </div>
      )}

      {(status?.last_error || dl?.error) && (
        <div className="rounded-lg bg-rose-500/10 border border-rose-500/30 px-3 py-2 text-[11px] text-rose-200 break-words">
          {status?.last_error ?? dl?.error}
        </div>
      )}

      {/* Main Switches & Parameters */}
      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4 text-xs">
        <div className="space-y-3">
          <div className="space-y-2">
            <label className="flex items-center justify-between px-3 py-2.5 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
              <div>
                <div className="text-slate-200 font-medium">启用内置专用通道（内嵌 iroh-relay）</div>
                <div className="text-[11px] text-slate-500">
                  仅监听本机回环 127.0.0.1，不会暴露到局域网或公网端口（默认关闭）
                </div>
              </div>
              <input
                type="checkbox"
                checked={value.enabled}
                onChange={(e) => onChange({ ...value, enabled: e.target.checked })}
                className="accent-cyan-400 shrink-0 ml-3"
              />
            </label>

            <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <div>
                  <div className="text-slate-200">托管运行 cloudflared</div>
                  <div className="text-[10px] text-slate-500">随客户端自动启停隧道</div>
                </div>
                <input
                  type="checkbox"
                  checked={value.cloudflared_enabled}
                  onChange={(e) =>
                    onChange({ ...value, cloudflared_enabled: e.target.checked })
                  }
                  className="accent-cyan-400 shrink-0 ml-2"
                />
              </label>

              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <div>
                  <div className="text-slate-200">自动注册为私有 Relay</div>
                  <div className="text-[10px] text-slate-500">自动注入本机 Iroh 节点</div>
                </div>
                <input
                  type="checkbox"
                  checked={value.auto_register_local_relay}
                  onChange={(e) =>
                    onChange({ ...value, auto_register_local_relay: e.target.checked })
                  }
                  className="accent-cyan-400 shrink-0 ml-2"
                />
              </label>
            </div>
          </div>

          <div className="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
            <div className="sm:col-span-2">
              <label className="block text-slate-400 mb-1">
                公网专用通道域名 (HTTPS URL)
              </label>
              <input
                value={value.public_url}
                onChange={(e) => onChange({ ...value, public_url: e.target.value })}
                placeholder="https://relay.yourdomain.com"
                className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-[11px] text-cyan-300 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
              />
            </div>

            <div>
              <label className="block text-slate-400 mb-1">回环端口 (≥1024)</label>
              <input
                type="number"
                min={1024}
                max={65535}
                value={value.local_port}
                onChange={(e) =>
                  onChange({
                    ...value,
                    local_port: Math.min(
                      65535,
                      Math.max(1024, Math.round(Number(e.target.value) || 3340))
                    ),
                  })
                }
                className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
              />
            </div>
          </div>

          <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
            <div>
              <label className="block text-slate-400 mb-1">隧道传输协议</label>
              <select
                value={value.tunnel_protocol}
                onChange={(e) =>
                  onChange({
                    ...value,
                    tunnel_protocol: e.target.value as CloudflareTunnelProtocol,
                  })
                }
                className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
              >
                <option value="http2">http2 (推荐，抗国内 UDP 限速)</option>
                <option value="auto">auto (自动选择)</option>
                <option value="quic">quic (UDP 优先)</option>
              </select>
            </div>

            <div>
              <label className="block text-slate-400 mb-1">中继接入白名单策略</label>
              <select
                value={value.access_mode}
                onChange={(e) =>
                  onChange({
                    ...value,
                    access_mode: e.target.value as EmbeddedRelayAccessMode,
                  })
                }
                className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
              >
                <option value="trusted_and_invites">
                  仅本机/已信任设备/有效邀请 (推荐)
                </option>
                <option value="allowlist_only">仅限已信任设备与白名单 ID</option>
                <option value="everyone">允许任意 EndpointId (不推荐)</option>
              </select>
            </div>
          </div>

          <div>
            <label className="block text-slate-400 mb-1">
              自定义 cloudflared 路径（留空则优先使用内置下载或系统 PATH）
            </label>
            <div className="flex items-center gap-2">
              <input
                value={value.cloudflared_path}
                onChange={(e) => onChange({ ...value, cloudflared_path: e.target.value })}
                placeholder="自动检测（推荐留空）"
                className="flex-1 px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-[11px] text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
              />
              <button
                type="button"
                onClick={() => void handlePickBinary()}
                className="px-2.5 py-2 rounded-lg bg-slate-800 hover:bg-slate-700 border border-slate-700 text-slate-200 flex items-center gap-1 cursor-pointer shrink-0"
              >
                <FolderOpen className="w-3.5 h-3.5" />
                <span>浏览</span>
              </button>
            </div>
          </div>
        </div>

        {/* Right Column: DPAPI Token + Allowlist + 3-Step Setup Guide */}
        <div className="space-y-3">
          {/* DPAPI Token Box */}
          <div className="rounded-lg bg-slate-950/80 border border-slate-800 p-3.5 space-y-2.5">
            <div className="flex items-center justify-between gap-2">
              <span className="text-slate-200 font-medium flex items-center gap-1.5">
                <KeyRound className="w-3.5 h-3.5 text-amber-400" />
                <span>Cloudflare Tunnel Token（DPAPI 加密存储）</span>
              </span>
              <span
                className={`px-2 py-0.5 rounded border text-[10px] font-mono ${
                  tokenConfigured
                    ? "bg-emerald-500/15 border-emerald-500/35 text-emerald-300"
                    : "bg-amber-500/15 border-amber-500/35 text-amber-300"
                }`}
              >
                {tokenConfigured ? "已加密保存 (DPAPI)" : "未配置"}
              </span>
            </div>

            <div className="flex items-center gap-2">
              <input
                type="password"
                autoComplete="off"
                value={tokenInput}
                onChange={(e) => setTokenInput(e.target.value)}
                placeholder={
                  tokenConfigured
                    ? "已保存；粘贴新 Token 可覆盖（支持直接粘贴 service install 命令）"
                    : "粘贴 Cloudflare Tunnel Token 或 cloudflared service install <TOKEN>"
                }
                className="flex-1 px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-[11px] text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
              />
              <button
                type="button"
                disabled={savingToken || !tokenInput.trim()}
                onClick={() => void handleSaveToken()}
                className="px-3 py-2 rounded-lg bg-emerald-500/20 hover:bg-emerald-500/30 border border-emerald-500/40 text-emerald-200 font-medium cursor-pointer disabled:opacity-50 shrink-0"
              >
                {savingToken ? "保存中..." : "保存 Token"}
              </button>
              {tokenConfigured && (
                <button
                  type="button"
                  disabled={clearingToken}
                  onClick={() => void handleClearToken()}
                  title="清除本地加密 Token"
                  className="p-2 rounded-lg bg-rose-500/15 hover:bg-rose-500/25 border border-rose-500/35 text-rose-300 cursor-pointer disabled:opacity-50 shrink-0"
                >
                  <Trash2 className="w-3.5 h-3.5" />
                </button>
              )}
            </div>

            <div className="text-[11px] text-slate-500 leading-relaxed">
              Token 仅通过 Windows DPAPI 加密写入本地独立凭据文件，运行时仅以环境变量{" "}
              <code className="font-mono text-slate-400">TUNNEL_TOKEN</code> 传给子进程，绝不写入{" "}
              <code className="font-mono text-slate-400">config.toml</code>、命令行参数、日志或脱敏诊断报告。
            </div>
          </div>

          {/* Allowlist EndpointIds */}
          <div>
            <label className="block text-slate-400 mb-1">
              额外允许接入的 EndpointId 白名单（每行一个 64 位十六进制 ID，可选；已信任设备自动放行）
            </label>
            <textarea
              rows={2}
              value={allowlistText}
              onChange={(e) => onAllowlistTextChange(e.target.value)}
              placeholder="每行粘贴一个控制端设备的 64 位 EndpointId（留空则按上方接入策略自动控制）"
              className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-[11px] text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
            />
          </div>

          {/* Compact 3-Step Cloudflare Zero Trust Guide */}
          <div className="rounded-lg bg-slate-950/60 border border-slate-800/90 p-3 space-y-1 text-[11px] text-slate-400 leading-relaxed">
            <div className="text-slate-200 font-medium">Cloudflare Zero Trust 快速配置 3 步：</div>
            <div>
              1. 在 Cloudflare Zero Trust → Networks → Tunnels 创建 Cloudflared 隧道，复制 Token 粘贴到上方并点击「保存 Token」。
            </div>
            <div>
              2. 在该隧道的 Public Hostname 中绑定你的免费子域名（如{" "}
              <code className="font-mono text-cyan-300">relay.你的域名</code>），Type 选{" "}
              <code className="font-mono text-slate-300">HTTP</code>，URL 填{" "}
              <code className="font-mono text-cyan-300">
                127.0.0.1:{value.local_port || 3340}
              </code>
              。
            </div>
            <div>
              3. 在左侧填入 <code className="font-mono text-cyan-300">https://relay.你的域名</code>
              、勾选「启用内置专用通道」并点击右上角「保存配置」；控制端在上方「私有 Relay URL 列表」填入相同域名即可优先走专用通道。
            </div>
          </div>
        </div>
      </div>

      {/* Probe Result Banner */}
      {probeResult && (
        <div className="rounded-lg bg-slate-950/85 border border-slate-800 p-3 grid grid-cols-1 md:grid-cols-2 gap-2.5 text-[11px]">
          <div className="flex items-start gap-2">
            {probeResult.local_relay_ok ? (
              <CheckCircle2 className="w-4 h-4 text-emerald-400 shrink-0 mt-0.5" />
            ) : (
              <XCircle className="w-4 h-4 text-rose-400 shrink-0 mt-0.5" />
            )}
            <div>
              <div className="text-slate-200 font-medium">本地回环 Relay (/healthz)</div>
              <div className="text-slate-400 mt-0.5">{probeResult.local_relay_message}</div>
            </div>
          </div>

          <div className="flex items-start gap-2">
            {probeResult.public_ws_ok ? (
              <CheckCircle2 className="w-4 h-4 text-emerald-400 shrink-0 mt-0.5" />
            ) : (
              <XCircle className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" />
            )}
            <div>
              <div className="text-slate-200 font-medium flex items-center gap-2">
                <span>公网通道握手 (/relay WebSocket 101)</span>
                {probeResult.public_rtt_ms != null && (
                  <span className="font-mono text-cyan-300">{probeResult.public_rtt_ms} ms</span>
                )}
              </div>
              <div className="text-slate-400 mt-0.5">{probeResult.public_message}</div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
