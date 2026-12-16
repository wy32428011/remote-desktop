import React, { useEffect, useState } from "react";
import {
  ArrowUpCircle,
  Cpu,
  ExternalLink,
  FolderSync,
  Lock,
  Network,
  RefreshCw,
  RotateCcw,
  Save,
  Settings,
  Sliders,
  Volume2,
} from "lucide-react";
import { DedicatedChannelCard, DEFAULT_EMBEDDED_RELAY } from "../components/DedicatedChannelCard";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type {
  AppConfig,
  DegradationPolicy,
  EmbeddedRelaySettings,
  NetworkMode,
  ProxyMode,
  VideoCodec,
} from "../types";
import { formatBundleKind, formatBytes, formatTimestampMs } from "../utils/format";
import {
  DEGRADATION_POLICY_OPTIONS,
  FPS_OPTIONS,
  getResolutionDimensions,
  MAX_VIDEO_BITRATE_KBPS,
  MAX_VIDEO_FPS,
  MIN_VIDEO_BITRATE_KBPS,
  MIN_VIDEO_FPS,
  normalizeDegradationPolicy,
  QUALITY_OPTIONS,
  RESOLUTION_OPTIONS,
} from "../utils/videoOptions";

function normalizeEmbeddedRelay(cfg?: EmbeddedRelaySettings): EmbeddedRelaySettings {
  return {
    ...DEFAULT_EMBEDDED_RELAY,
    ...(cfg ?? {}),
    allowlist_endpoint_ids: cfg?.allowlist_endpoint_ids ?? [],
  };
}

export const SettingsPage: React.FC = () => {
  const storeConfig = useAppStore((s) => s.config);
  const hasHostPassword = useAppStore((s) => s.hasHostPassword);
  const autostart = useAppStore((s) => s.autostart);
  const powerAwake = useAppStore((s) => s.powerAwake);
  const loadBootstrap = useAppStore((s) => s.loadBootstrap);
  const setTab = useAppStore((s) => s.setTab);
  const updateState = useAppStore((s) => s.updateState);
  const checkForUpdates = useAppStore((s) => s.checkForUpdates);
  const setUpdateModalOpen = useAppStore((s) => s.setUpdateModalOpen);
  const skipUpdateVersion = useAppStore((s) => s.skipUpdateVersion);
  const pushToast = useAppStore((s) => s.pushToast);

  const [draft, setDraft] = useState<AppConfig | null>(null);
  const [relayUrlsText, setRelayUrlsText] = useState("");
  const [allowlistText, setAllowlistText] = useState("");
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (storeConfig) {
      const cloned: AppConfig = JSON.parse(JSON.stringify(storeConfig));
      const emb = normalizeEmbeddedRelay(cloned.network.embedded_relay);
      cloned.network.embedded_relay = emb;
      setDraft(cloned);
      setRelayUrlsText(cloned.network.relay.custom_urls.join("\n"));
      setAllowlistText(emb.allowlist_endpoint_ids.join("\n"));
    } else {
      void api.getConfig().then((cfg) => {
        const emb = normalizeEmbeddedRelay(cfg.network.embedded_relay);
        cfg.network.embedded_relay = emb;
        setDraft(cfg);
        setRelayUrlsText(cfg.network.relay.custom_urls.join("\n"));
        setAllowlistText(emb.allowlist_endpoint_ids.join("\n"));
      });
    }
  }, [storeConfig]);

  if (!draft) {
    return (
      <div className="max-w-5xl mx-auto py-16 text-center text-xs text-slate-500">
        正在加载系统配置...
      </div>
    );
  }

  const embeddedRelay = normalizeEmbeddedRelay(draft.network.embedded_relay);

  const handleReset = () => {
    if (!storeConfig) return;
    const cloned: AppConfig = JSON.parse(JSON.stringify(storeConfig));
    const emb = normalizeEmbeddedRelay(cloned.network.embedded_relay);
    cloned.network.embedded_relay = emb;
    setDraft(cloned);
    setRelayUrlsText(cloned.network.relay.custom_urls.join("\n"));
    setAllowlistText(emb.allowlist_endpoint_ids.join("\n"));
    pushToast("info", "已放弃未保存的设置更改");
  };

  const handleSave = async () => {
    setSaving(true);
    try {
      const urls = relayUrlsText
        .split(/\r?\n/)
        .map((u) => u.trim())
        .filter(Boolean);
      const allowlistIds = allowlistText
        .split(/\r?\n/)
        .map((id) => id.trim())
        .filter(Boolean);
      const clampedInitBitrate = Math.min(
        MAX_VIDEO_BITRATE_KBPS,
        Math.max(MIN_VIDEO_BITRATE_KBPS, Math.round(draft.video.initial_bitrate_kbps || 80))
      );
      const clampedMaxBitrate = Math.min(
        MAX_VIDEO_BITRATE_KBPS,
        Math.max(clampedInitBitrate, Math.round(draft.video.max_bitrate_kbps || clampedInitBitrate))
      );
      const clampedFps = Math.min(
        MAX_VIDEO_FPS,
        Math.max(MIN_VIDEO_FPS, Math.round(draft.video.fps || 30))
      );
      const relay = draft.video.relay_profile ?? {
        initial_width: 1280,
        initial_height: 720,
        initial_bitrate_kbps: 1500,
        max_bitrate_kbps: 5000,
        initial_fps: 30,
      };
      const clampedRelayInitBr = Math.min(
        MAX_VIDEO_BITRATE_KBPS,
        Math.max(MIN_VIDEO_BITRATE_KBPS, Math.round(relay.initial_bitrate_kbps || 80))
      );
      const clampedRelayMaxBr = Math.min(
        MAX_VIDEO_BITRATE_KBPS,
        Math.max(clampedRelayInitBr, Math.round(relay.max_bitrate_kbps || clampedRelayInitBr))
      );
      const nextCfg: AppConfig = {
        ...draft,
        network: {
          ...draft.network,
          relay: {
            ...draft.network.relay,
            custom_urls: urls,
          },
          embedded_relay: {
            ...embeddedRelay,
            local_port: Math.min(65535, Math.max(1024, Math.round(embeddedRelay.local_port || 3340))),
            public_url: embeddedRelay.public_url.trim(),
            cloudflared_path: embeddedRelay.cloudflared_path.trim(),
            allowlist_endpoint_ids: allowlistIds,
          },
        },
        video: {
          ...draft.video,
          fps: clampedFps,
          initial_bitrate_kbps: clampedInitBitrate,
          max_bitrate_kbps: clampedMaxBitrate,
          degradation_policy: normalizeDegradationPolicy(draft.video.degradation_policy),
          relay_profile: {
            initial_width: Math.min(3840, Math.max(320, Math.round(relay.initial_width || 640))),
            initial_height: Math.min(2160, Math.max(240, Math.round(relay.initial_height || 360))),
            initial_fps: Math.min(
              MAX_VIDEO_FPS,
              Math.max(MIN_VIDEO_FPS, Math.round(relay.initial_fps || 15))
            ),
            initial_bitrate_kbps: clampedRelayInitBr,
            max_bitrate_kbps: clampedRelayMaxBr,
          },
        },
        security: {
          ...draft.security,
        },
      };
      const applied = await api.updateConfig(nextCfg);
      const appliedEmb = normalizeEmbeddedRelay(applied.network.embedded_relay);
      applied.network.embedded_relay = appliedEmb;
      setDraft(applied);
      setRelayUrlsText(applied.network.relay.custom_urls.join("\n"));
      setAllowlistText(appliedEmb.allowlist_endpoint_ids.join("\n"));
      await loadBootstrap();
      pushToast("success", "系统配置已保存并持久化");
    } catch (e) {
      pushToast("error", `保存配置失败（请检查策略约束）: ${String(e)}`);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="space-y-5 max-w-6xl mx-auto">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div>
          <h1 className="text-xl font-semibold text-slate-100 flex items-center gap-2.5">
            <Settings className="w-5 h-5 text-cyan-400" />
            <span>系统参数与网络策略配置</span>
          </h1>
          <p className="text-xs text-slate-400 mt-1">
            调整设备名称、Iroh 网络发现与中继模式、GPU 视频码率档位及剪贴板/文件安全选项
          </p>
        </div>

        <div className="flex items-center gap-2.5">
          <button
            onClick={handleReset}
            className="px-3.5 py-2 rounded-lg bg-slate-800/80 hover:bg-slate-800 border border-slate-700 text-xs font-medium text-slate-300 flex items-center gap-1.5 cursor-pointer"
          >
            <RotateCcw className="w-3.5 h-3.5" />
            <span>还原</span>
          </button>
          <button
            onClick={handleSave}
            disabled={saving}
            className="px-4 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 text-xs font-semibold flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
          >
            <Save className="w-3.5 h-3.5" />
            <span>{saving ? "应用中..." : "保存配置"}</span>
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        {/* 应用常规与无人值守守护驻留 */}
        <div className="console-card rounded-xl p-5 space-y-4">
          <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
            <Sliders className="w-4 h-4 text-cyan-400" />
            <span>应用常规、开机自启与后台防休眠守护</span>
          </h2>
          <div className="space-y-3 text-xs">
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <div className="sm:col-span-2">
                <label className="block text-slate-400 mb-1">本机展示设备名称</label>
                <input
                  value={draft.application.name}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      application: { ...draft.application, name: e.target.value },
                    })
                  }
                  className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none focus:border-cyan-500/50"
                />
              </div>

              <div>
                <label className="block text-slate-400 mb-1">日志级别</label>
                <select
                  value={draft.logging.level}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      logging: { ...draft.logging, level: e.target.value },
                    })
                  }
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
                >
                  <option value="info">info</option>
                  <option value="debug">debug</option>
                  <option value="warn">warn</option>
                  <option value="error">error</option>
                </select>
              </div>
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
              <label className="flex items-center justify-between px-3 py-2.5 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <div>
                  <div className="text-slate-200">Windows 开机自动启动</div>
                  <div className="text-[11px] text-slate-500">登录时以 --minimized 静默后台启动</div>
                </div>
                <input
                  type="checkbox"
                  checked={draft.application.auto_start}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      application: {
                        ...draft.application,
                        auto_start: e.target.checked,
                      },
                    })
                  }
                  className="accent-cyan-400 shrink-0 ml-2"
                />
              </label>

              <label className="flex items-center justify-between px-3 py-2.5 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <div>
                  <div className="text-slate-200">关闭主窗口转入后台待命</div>
                  <div className="text-[11px] text-slate-500">无人值守或活跃会话期间防误关断线</div>
                </div>
                <input
                  type="checkbox"
                  checked={draft.application.close_to_background ?? true}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      application: {
                        ...draft.application,
                        close_to_background: e.target.checked,
                      },
                    })
                  }
                  className="accent-cyan-400 shrink-0 ml-2"
                />
              </label>

              <label className="flex items-center justify-between px-3 py-2.5 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <div>
                  <div className="text-slate-200">无人值守期间防系统休眠断网</div>
                  <div className="text-[11px] text-slate-500">阻止空闲睡眠掉线，允许屏幕正常息屏</div>
                </div>
                <input
                  type="checkbox"
                  checked={draft.application.prevent_sleep_when_unattended ?? true}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      application: {
                        ...draft.application,
                        prevent_sleep_when_unattended: e.target.checked,
                      },
                    })
                  }
                  className="accent-cyan-400 shrink-0 ml-2"
                />
              </label>

              <label className="flex items-center justify-between px-3 py-2.5 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <div>
                  <div className="text-slate-200">远程连入时唤醒显示器输出</div>
                  <div className="text-[11px] text-slate-500">活跃被控会话期间保持屏幕画面不挂起</div>
                </div>
                <input
                  type="checkbox"
                  checked={draft.application.wake_display_on_connect ?? true}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      application: {
                        ...draft.application,
                        wake_display_on_connect: e.target.checked,
                      },
                    })
                  }
                  className="accent-cyan-400 shrink-0 ml-2"
                />
              </label>
            </div>

            <div className="rounded-lg bg-slate-950/80 border border-slate-800/90 px-3 py-2 space-y-1 text-[11px] text-slate-400">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span>
                  防休眠状态：
                  <strong className={powerAwake?.active ? "text-emerald-300 ml-1" : "text-slate-300 ml-1"}>
                    {powerAwake?.reason ?? "遵循系统默认电源策略"}
                  </strong>
                </span>
                <span className="font-mono text-slate-500">
                  自启注册表：{autostart?.enabled ? "HKCU\\...\\Run 已写入" : "未注册"}
                </span>
              </div>
              <div>
                无头工控机/服务器纯 Rust CLI 模式：
                <code className="font-mono text-cyan-300 ml-1">
                  rd-desktop.exe --headless-host [--data-dir &lt;PATH&gt;]
                </code>
              </div>
            </div>
          </div>
        </div>

        {/* Iroh 网络策略 */}
        <div className="console-card rounded-xl p-5 space-y-4">
          <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
            <Network className="w-4 h-4 text-emerald-400" />
            <span>Iroh 网络与 Relay 策略</span>
          </h2>
          <div className="space-y-3 text-xs">
            <div className="grid grid-cols-2 gap-3">
              <div>
                <label className="block text-slate-400 mb-1">网络模式 (network.mode)</label>
                <select
                  value={draft.network.mode}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      network: { ...draft.network, mode: e.target.value as NetworkMode },
                    })
                  }
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
                >
                  <option value="auto">auto (自动直连与回退)</option>
                  <option value="lan_only">lan_only (仅限局域网)</option>
                  <option value="private">private (自建私有节点/中继)</option>
                  <option value="direct_only">direct_only (禁用一切中继)</option>
                </select>
              </div>

              <div>
                <label className="block text-slate-400 mb-1">代理模式</label>
                <select
                  value={draft.network.proxy_mode}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      network: { ...draft.network, proxy_mode: e.target.value as ProxyMode },
                    })
                  }
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
                >
                  <option value="direct">direct (直连网络)</option>
                  <option value="system_env">system_env (跟随系统环境变量)</option>
                </select>
              </div>
            </div>

            <div className="grid grid-cols-2 sm:grid-cols-3 gap-2">
              {[
                { key: "lan_discovery" as const, label: "LAN mDNS 发现" },
                { key: "official_discovery" as const, label: "官方节点发现" },
                { key: "ipv4_enabled" as const, label: "启用 IPv4" },
                { key: "ipv6_enabled" as const, label: "启用 IPv6" },
                { key: "reconnect_enabled" as const, label: "30s 会话快恢复" },
              ].map((item) => (
                <label
                  key={item.key}
                  className="flex items-center justify-between px-2.5 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer"
                >
                  <span className="text-slate-300">{item.label}</span>
                  <input
                    type="checkbox"
                    checked={draft.network[item.key]}
                    onChange={(e) =>
                      setDraft({
                        ...draft,
                        network: { ...draft.network, [item.key]: e.target.checked },
                      })
                    }
                    className="accent-cyan-400"
                  />
                </label>
              ))}
              <label className="flex items-center justify-between px-2.5 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">QUIC Datagram</span>
                <input
                  type="checkbox"
                  checked={draft.network.quic.datagram_enabled}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      network: {
                        ...draft.network,
                        quic: { ...draft.network.quic, datagram_enabled: e.target.checked },
                      },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>
            </div>

            <div className="grid grid-cols-2 gap-2">
              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">允许官方 Relay</span>
                <input
                  type="checkbox"
                  checked={draft.network.relay.official_enabled}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      network: {
                        ...draft.network,
                        relay: { ...draft.network.relay, official_enabled: e.target.checked },
                      },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>
              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">启用私有自建 Relay</span>
                <input
                  type="checkbox"
                  checked={draft.network.relay.custom_enabled}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      network: {
                        ...draft.network,
                        relay: { ...draft.network.relay, custom_enabled: e.target.checked },
                      },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>
            </div>

            <div>
              <label className="block text-slate-400 mb-1">
                私有 Relay URL 列表（每行一个 https:// 地址）
              </label>
              <textarea
                rows={2}
                value={relayUrlsText}
                onChange={(e) => setRelayUrlsText(e.target.value)}
                placeholder="https://relay.example.com"
                className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-[11px] text-cyan-300 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
              />
            </div>
          </div>
        </div>

        {/* 内置专用通道（内嵌 iroh-relay + Cloudflare Tunnel） */}
        <DedicatedChannelCard
          networkMode={draft.network.mode}
          value={embeddedRelay}
          allowlistText={allowlistText}
          onChange={(nextEmb) =>
            setDraft({
              ...draft,
              network: {
                ...draft.network,
                embedded_relay: nextEmb,
              },
            })
          }
          onAllowlistTextChange={setAllowlistText}
        />

        {/* GPU 视频管线配置 */}
        <div className="console-card rounded-xl p-5 space-y-4">
          <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
            <Cpu className="w-4 h-4 text-cyan-400" />
            <span>GPU 硬件编码与自适应码率</span>
          </h2>
          <div className="space-y-3 text-xs">
            <div className="grid grid-cols-2 sm:grid-cols-4 gap-3">
              <div>
                <label className="block text-slate-400 mb-1">首选视频编码</label>
                <select
                  value={draft.video.codec}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      video: { ...draft.video, codec: e.target.value as VideoCodec },
                    })
                  }
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
                >
                  <option value="auto">自动协商 (H.264/HEVC/AV1)</option>
                  <option value="h264">H.264 (AVC)</option>
                  <option value="hevc">H.265 (HEVC)</option>
                  <option value="av1">AV1</option>
                </select>
              </div>
              <div>
                <label className="block text-slate-400 mb-1">默认分辨率</label>
                <select
                  value={draft.video.resolution_mode || "native"}
                  onChange={(e) => {
                    const mode = e.target.value;
                    const dims = getResolutionDimensions(mode);
                    setDraft({
                      ...draft,
                      video: {
                        ...draft.video,
                        resolution_mode: mode,
                        width: dims.width > 0 ? dims.width : 3840,
                        height: dims.height > 0 ? dims.height : 2160,
                      },
                    });
                  }}
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
                >
                  {RESOLUTION_OPTIONS.map((opt) => (
                    <option key={opt.id} value={opt.id}>
                      {opt.label}
                    </option>
                  ))}
                </select>
              </div>
              <div>
                <label className="block text-slate-400 mb-1">默认画质档位</label>
                <select
                  value={draft.video.quality_level || "high"}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      video: { ...draft.video, quality_level: e.target.value },
                    })
                  }
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
                >
                  {QUALITY_OPTIONS.map((opt) => (
                    <option key={opt.id} value={opt.id}>
                      {opt.label}
                    </option>
                  ))}
                </select>
              </div>
              <div>
                <label className="block text-slate-400 mb-1">默认帧频 (FPS，最低 5)</label>
                <select
                  value={draft.video.fps}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      video: {
                        ...draft.video,
                        fps: Math.max(MIN_VIDEO_FPS, Number(e.target.value) || 60),
                      },
                    })
                  }
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200 focus:outline-none"
                >
                  {(FPS_OPTIONS.includes(draft.video.fps)
                    ? FPS_OPTIONS
                    : [...FPS_OPTIONS, draft.video.fps].sort((a, b) => a - b)
                  ).map((fps) => (
                    <option key={fps} value={fps}>
                      {fps} FPS
                    </option>
                  ))}
                </select>
              </div>
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <div>
                <label className="block text-slate-400 mb-1">初始码率 (kbps，≥80)</label>
                <input
                  type="number"
                  min={MIN_VIDEO_BITRATE_KBPS}
                  max={MAX_VIDEO_BITRATE_KBPS}
                  value={draft.video.initial_bitrate_kbps}
                  onChange={(e) => {
                    const parsed = Number(e.target.value);
                    setDraft({
                      ...draft,
                      video: {
                        ...draft.video,
                        initial_bitrate_kbps: Number.isFinite(parsed)
                          ? parsed
                          : MIN_VIDEO_BITRATE_KBPS,
                      },
                    });
                  }}
                  className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                />
              </div>
              <div>
                <label className="block text-slate-400 mb-1">上限码率 (kbps，≥80)</label>
                <input
                  type="number"
                  min={MIN_VIDEO_BITRATE_KBPS}
                  max={MAX_VIDEO_BITRATE_KBPS}
                  value={draft.video.max_bitrate_kbps}
                  onChange={(e) => {
                    const parsed = Number(e.target.value);
                    setDraft({
                      ...draft,
                      video: {
                        ...draft.video,
                        max_bitrate_kbps: Number.isFinite(parsed)
                          ? parsed
                          : MIN_VIDEO_BITRATE_KBPS,
                      },
                    });
                  }}
                  className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                />
              </div>
              <div>
                <label className="block text-slate-400 mb-1">弱网降级策略</label>
                <select
                  value={normalizeDegradationPolicy(draft.video.degradation_policy)}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      video: {
                        ...draft.video,
                        degradation_policy: e.target.value as DegradationPolicy,
                      },
                    })
                  }
                  className="w-full px-2.5 py-2 rounded-lg bg-slate-950 border border-slate-800 text-slate-200 focus:outline-none"
                >
                  {DEGRADATION_POLICY_OPTIONS.map((opt) => (
                    <option key={opt.id} value={opt.id}>
                      {opt.label}
                    </option>
                  ))}
                </select>
              </div>
            </div>

            <div className="grid grid-cols-3 gap-2">
              <label className="flex items-center justify-between px-2.5 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">自适应码率</span>
                <input
                  type="checkbox"
                  checked={draft.video.adaptive_bitrate}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      video: { ...draft.video, adaptive_bitrate: e.target.checked },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>
              <label className="flex items-center justify-between px-2.5 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">自适应分辨率</span>
                <input
                  type="checkbox"
                  checked={draft.video.adaptive_resolution}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      video: { ...draft.video, adaptive_resolution: e.target.checked },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>
              <label className="flex items-center justify-between px-2.5 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">自适应帧率</span>
                <input
                  type="checkbox"
                  checked={draft.video.adaptive_fps}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      video: { ...draft.video, adaptive_fps: e.target.checked },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>
            </div>

            {/* Relay 中继场景默认视频档位 */}
            <div className="rounded-lg bg-slate-950/70 border border-slate-800/90 p-3 space-y-2.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-slate-200 font-medium">Relay 中继起始档位 (relay_profile)</span>
                <span className="text-[11px] text-slate-500">
                  走中继路径时按此档位起步，避免高码率打爆窄带宽
                </span>
              </div>
              <div className="grid grid-cols-2 sm:grid-cols-5 gap-2">
                <div>
                  <label className="block text-[11px] text-slate-400 mb-1">宽 (px)</label>
                  <input
                    type="number"
                    min={320}
                    max={3840}
                    value={draft.video.relay_profile?.initial_width ?? 1280}
                    onChange={(e) =>
                      setDraft({
                        ...draft,
                        video: {
                          ...draft.video,
                          relay_profile: {
                            ...(draft.video.relay_profile ?? {
                              initial_width: 1280,
                              initial_height: 720,
                              initial_fps: 30,
                              initial_bitrate_kbps: 1500,
                              max_bitrate_kbps: 5000,
                            }),
                            initial_width: Number(e.target.value) || 640,
                          },
                        },
                      })
                    }
                    className="w-full px-2.5 py-1.5 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                  />
                </div>
                <div>
                  <label className="block text-[11px] text-slate-400 mb-1">高 (px)</label>
                  <input
                    type="number"
                    min={240}
                    max={2160}
                    value={draft.video.relay_profile?.initial_height ?? 720}
                    onChange={(e) =>
                      setDraft({
                        ...draft,
                        video: {
                          ...draft.video,
                          relay_profile: {
                            ...(draft.video.relay_profile ?? {
                              initial_width: 1280,
                              initial_height: 720,
                              initial_fps: 30,
                              initial_bitrate_kbps: 1500,
                              max_bitrate_kbps: 5000,
                            }),
                            initial_height: Number(e.target.value) || 360,
                          },
                        },
                      })
                    }
                    className="w-full px-2.5 py-1.5 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                  />
                </div>
                <div>
                  <label className="block text-[11px] text-slate-400 mb-1">FPS (≥5)</label>
                  <input
                    type="number"
                    min={MIN_VIDEO_FPS}
                    max={MAX_VIDEO_FPS}
                    value={draft.video.relay_profile?.initial_fps ?? 30}
                    onChange={(e) =>
                      setDraft({
                        ...draft,
                        video: {
                          ...draft.video,
                          relay_profile: {
                            ...(draft.video.relay_profile ?? {
                              initial_width: 1280,
                              initial_height: 720,
                              initial_fps: 30,
                              initial_bitrate_kbps: 1500,
                              max_bitrate_kbps: 5000,
                            }),
                            initial_fps: Number(e.target.value) || MIN_VIDEO_FPS,
                          },
                        },
                      })
                    }
                    className="w-full px-2.5 py-1.5 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                  />
                </div>
                <div>
                  <label className="block text-[11px] text-slate-400 mb-1">初始码率 (kbps)</label>
                  <input
                    type="number"
                    min={MIN_VIDEO_BITRATE_KBPS}
                    max={MAX_VIDEO_BITRATE_KBPS}
                    value={draft.video.relay_profile?.initial_bitrate_kbps ?? 1500}
                    onChange={(e) =>
                      setDraft({
                        ...draft,
                        video: {
                          ...draft.video,
                          relay_profile: {
                            ...(draft.video.relay_profile ?? {
                              initial_width: 1280,
                              initial_height: 720,
                              initial_fps: 30,
                              initial_bitrate_kbps: 1500,
                              max_bitrate_kbps: 5000,
                            }),
                            initial_bitrate_kbps: Number(e.target.value) || MIN_VIDEO_BITRATE_KBPS,
                          },
                        },
                      })
                    }
                    className="w-full px-2.5 py-1.5 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                  />
                </div>
                <div>
                  <label className="block text-[11px] text-slate-400 mb-1">上限码率 (kbps)</label>
                  <input
                    type="number"
                    min={MIN_VIDEO_BITRATE_KBPS}
                    max={MAX_VIDEO_BITRATE_KBPS}
                    value={draft.video.relay_profile?.max_bitrate_kbps ?? 5000}
                    onChange={(e) =>
                      setDraft({
                        ...draft,
                        video: {
                          ...draft.video,
                          relay_profile: {
                            ...(draft.video.relay_profile ?? {
                              initial_width: 1280,
                              initial_height: 720,
                              initial_fps: 30,
                              initial_bitrate_kbps: 1500,
                              max_bitrate_kbps: 5000,
                            }),
                            max_bitrate_kbps: Number(e.target.value) || MIN_VIDEO_BITRATE_KBPS,
                          },
                        },
                      })
                    }
                    className="w-full px-2.5 py-1.5 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                  />
                </div>
              </div>
            </div>
          </div>
        </div>

        {/* 音频、传输与安全门禁 */}
        <div className="console-card rounded-xl p-5 space-y-4">
          <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
            <FolderSync className="w-4 h-4 text-emerald-400" />
            <span>音频、传输与授权参数</span>
          </h2>
          <div className="space-y-3 text-xs">
            <div className="grid grid-cols-2 gap-2">
              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300 flex items-center gap-1.5">
                  <Volume2 className="w-3.5 h-3.5 text-cyan-400" /> 系统音频传输
                </span>
                <input
                  type="checkbox"
                  checked={draft.audio.enabled}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      audio: { ...draft.audio, enabled: e.target.checked },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>

              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">剪贴板自动同步</span>
                <input
                  type="checkbox"
                  checked={draft.clipboard.enabled}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      clipboard: { ...draft.clipboard, enabled: e.target.checked },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>

              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">启用文件传输</span>
                <input
                  type="checkbox"
                  checked={draft.file_transfer.enabled}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      file_transfer: { ...draft.file_transfer, enabled: e.target.checked },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>

              <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
                <span className="text-slate-300">入站文件人工确认</span>
                <input
                  type="checkbox"
                  checked={draft.file_transfer.require_confirmation}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      file_transfer: {
                        ...draft.file_transfer,
                        require_confirmation: e.target.checked,
                      },
                    })
                  }
                  className="accent-cyan-400"
                />
              </label>
            </div>

            <label className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
              <div>
                <div className="text-slate-200">文件传输 QoS 自适应限速 (adaptive_limit)</div>
                <div className="text-[11px] text-slate-500 mt-0.5">
                  开启后在弱网拥塞或键鼠实时操作期间自动限速/暂停文件传输，保障操控不卡顿
                </div>
              </div>
              <input
                type="checkbox"
                checked={draft.file_transfer.adaptive_limit}
                onChange={(e) =>
                  setDraft({
                    ...draft,
                    file_transfer: {
                      ...draft.file_transfer,
                      adaptive_limit: e.target.checked,
                    },
                  })
                }
                className="accent-cyan-400 shrink-0 ml-3"
              />
            </label>

            <div>
              <label className="block text-slate-400 mb-1">文件接收沙箱目录 (为空时使用默认 Downloads)</label>
              <input
                value={draft.file_transfer.receive_dir}
                onChange={(e) =>
                  setDraft({
                    ...draft,
                    file_transfer: { ...draft.file_transfer, receive_dir: e.target.value },
                  })
                }
                placeholder="默认: 用户下载目录/RemoteDesktop"
                className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-[11px] text-slate-200 focus:outline-none focus:border-cyan-500/50"
              />
            </div>

            <div className="grid grid-cols-2 gap-3">
              <div>
                <label className="block text-slate-400 mb-1">邀请默认有效期 (秒)</label>
                <input
                  type="number"
                  min={30}
                  max={3600}
                  value={draft.security.invite_expiry_seconds}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      security: {
                        ...draft.security,
                        invite_expiry_seconds: Number(e.target.value) || 300,
                      },
                    })
                  }
                  className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                />
              </div>
              <div>
                <label className="block text-slate-400 mb-1">连续鉴权失败限流阈值</label>
                <input
                  type="number"
                  min={1}
                  max={20}
                  value={draft.security.max_auth_attempts}
                  onChange={(e) =>
                    setDraft({
                      ...draft,
                      security: {
                        ...draft.security,
                        max_auth_attempts: Number(e.target.value) || 5,
                      },
                    })
                  }
                  className="w-full px-3 py-2 rounded-lg bg-slate-950 border border-slate-800 font-mono text-slate-200"
                />
              </div>
            </div>

            <div className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-900/90 border border-slate-800 text-slate-300">
              <span className="flex items-center gap-1.5">
                <Lock className="w-3.5 h-3.5 text-amber-400" />
                <span>
                  无人值守访问（默认关闭，需先设 Argon2id 密码）：
                  <strong
                    className={
                      draft.security.unattended_access && hasHostPassword
                        ? "text-amber-300 ml-1"
                        : "text-slate-400 ml-1"
                    }
                  >
                    {draft.security.unattended_access && hasHostPassword ? "已开启" : "已关闭"}
                  </strong>
                </span>
              </span>
              <button
                type="button"
                onClick={() => setTab("security")}
                className="text-[11px] text-cyan-400 hover:underline cursor-pointer"
              >
                前往安全中心管理 →
              </button>
            </div>
          </div>
        </div>

        {/* 软件版本与自动更新 */}
        <div className="console-card rounded-xl p-5 space-y-4 lg:col-span-2">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <ArrowUpCircle className="w-4 h-4 text-cyan-400" />
              <span>软件版本与 GitHub 自动更新</span>
            </h2>

            <div className="flex flex-wrap items-center gap-2">
              <button
                type="button"
                onClick={() =>
                  api.openReleasePage().catch((e) => pushToast("error", String(e)))
                }
                className="px-3 py-1.5 rounded-lg bg-slate-900 hover:bg-slate-800 border border-slate-700 text-xs text-slate-300 flex items-center gap-1.5 cursor-pointer"
              >
                <ExternalLink className="w-3.5 h-3.5" />
                <span>GitHub Releases</span>
              </button>

              {updateState?.available && (
                <button
                  type="button"
                  onClick={() => setUpdateModalOpen(true)}
                  className="px-3.5 py-1.5 rounded-lg bg-emerald-500/20 hover:bg-emerald-500/30 border border-emerald-500/40 text-xs font-semibold text-emerald-200 flex items-center gap-1.5 cursor-pointer"
                >
                  <ArrowUpCircle className="w-3.5 h-3.5" />
                  <span>安装新版本 v{updateState.available.version}</span>
                </button>
              )}

              <button
                type="button"
                disabled={
                  updateState?.phase === "checking" ||
                  updateState?.phase === "downloading" ||
                  updateState?.phase === "verifying" ||
                  updateState?.phase === "installing"
                }
                onClick={() => void checkForUpdates(true)}
                className="px-3.5 py-1.5 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 text-xs font-semibold flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
              >
                <RefreshCw
                  className={`w-3.5 h-3.5 ${updateState?.phase === "checking" ? "animate-spin" : ""}`}
                />
                <span>
                  {updateState?.phase === "checking" ? "检查中..." : "立即检查更新"}
                </span>
              </button>
            </div>
          </div>

          <div className="grid grid-cols-1 md:grid-cols-3 gap-3 text-xs">
            <div className="rounded-lg bg-slate-950/75 border border-slate-800 px-3.5 py-2.5 space-y-1">
              <div className="text-slate-400">当前版本与打包格式</div>
              <div className="font-mono text-slate-100">
                v{updateState?.current_version ?? __APP_VERSION__} ·{" "}
                {formatBundleKind(updateState?.installed_bundle_kind ?? "portable")}
              </div>
            </div>

            <div className="rounded-lg bg-slate-950/75 border border-slate-800 px-3.5 py-2.5 space-y-1">
              <div className="text-slate-400">上次检查时间</div>
              <div className="font-mono text-slate-200">
                {formatTimestampMs(updateState?.last_checked_unix_ms)}
              </div>
            </div>

            <div className="rounded-lg bg-slate-950/75 border border-slate-800 px-3.5 py-2.5 space-y-1">
              <div className="text-slate-400">更新状态</div>
              <div className="font-mono text-cyan-300 truncate">
                {updateState?.phase === "checking"
                  ? "正在查询 GitHub Releases..."
                  : updateState?.phase === "up_to_date"
                    ? "已是最新版本"
                    : updateState?.phase === "available" && updateState.available
                      ? `发现新版本 v${updateState.available.version}`
                      : updateState?.phase === "downloading"
                        ? `正在下载 (${Math.round(updateState.progress_percent)}%)`
                        : updateState?.phase === "verifying"
                          ? "正在校验 SHA-256..."
                          : updateState?.phase === "installing"
                            ? "正在启动安装程序..."
                            : updateState?.phase === "error"
                              ? "检查或下载失败"
                              : "等待检查"}
              </div>
            </div>
          </div>

          <div className="grid grid-cols-1 md:grid-cols-2 gap-3 text-xs">
            <label className="flex items-center justify-between px-3.5 py-2.5 rounded-lg bg-slate-950/75 border border-slate-800 cursor-pointer">
              <div>
                <div className="text-slate-200 font-medium">启动时自动检查 GitHub 新版本</div>
                <div className="text-[11px] text-slate-500 mt-0.5">
                  发现版本后校验 SHA-256 并弹窗提示（修改后请点击右上角“保存配置”）
                </div>
              </div>
              <input
                type="checkbox"
                checked={draft.application.auto_check_updates}
                onChange={(e) =>
                  setDraft({
                    ...draft,
                    application: {
                      ...draft.application,
                      auto_check_updates: e.target.checked,
                    },
                  })
                }
                className="accent-cyan-400 shrink-0 ml-3"
              />
            </label>

            <div className="flex items-center justify-between px-3.5 py-2.5 rounded-lg bg-slate-950/75 border border-slate-800">
              <div>
                <div className="text-slate-200 font-medium">已忽略自动弹窗的版本</div>
                <div className="text-[11px] font-mono text-slate-400 mt-0.5">
                  {draft.application.skipped_update_version
                    ? `v${draft.application.skipped_update_version}`
                    : "无（所有新版本均会弹窗提醒）"}
                </div>
              </div>
              {draft.application.skipped_update_version && (
                <button
                  type="button"
                  onClick={() => void skipUpdateVersion("")}
                  className="px-2.5 py-1 rounded bg-slate-800 hover:bg-slate-700 border border-slate-700 text-[11px] text-slate-200 cursor-pointer"
                >
                  恢复提醒
                </button>
              )}
            </div>
          </div>

          {draft.network.mode === "lan_only" && (
            <div className="text-[11px] text-amber-300/90 bg-amber-500/10 border border-amber-500/25 rounded-lg px-3 py-2">
              当前网络模式为仅局域网 (lan_only)，系统已禁止所有外网 GitHub 更新请求。
            </div>
          )}

          {updateState?.error && (
            <div className="text-xs text-rose-200 bg-rose-500/10 border border-rose-500/30 rounded-lg px-3 py-2 break-words">
              {updateState.error}
              {updateState.available?.size ? ` (目标安装包 ${formatBytes(updateState.available.size)})` : ""}
            </div>
          )}
        </div>
      </div>
    </div>
  );
};
