import React, { useEffect, useState } from "react";
import {
  AlertTriangle,
  ArrowRight,
  Check,
  Gauge,
  Keyboard,
  Lock,
  Maximize2,
  Monitor,
  MonitorUp,
  PowerOff,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
  Sliders,
  Volume2,
  VolumeX,
  Zap,
} from "lucide-react";
import { PerformanceMonitor } from "../components/PerformanceMonitor";
import { TelemetryCharts } from "../components/TelemetryCharts";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type { DegradationPolicy, SessionPermissions } from "../types";
import { formatBitrateKbps } from "../utils/format";
import {
  BITRATE_CAP_OPTIONS,
  computeRecommendedBitrateKbps,
  DEGRADATION_POLICY_OPTIONS,
  FPS_OPTIONS,
  getDegradationPolicyLabel,
  getResolutionDimensions,
  normalizeDegradationPolicy,
  normalizeQualityLevel,
  normalizeResolutionMode,
  QUALITY_OPTIONS,
  QUICK_PRESET_OPTIONS,
  RESOLUTION_OPTIONS,
  resolveFileBudgetKbps,
  type QuickPresetId,
  type ResolutionMode,
  type VideoQualityLevel,
} from "../utils/videoOptions";

export const SessionPage: React.FC = () => {
  const session = useAppStore((s) => s.session);
  const telemetry = useAppStore((s) => s.telemetry);
  const isElevated = useAppStore((s) => s.isElevated);
  const systemService = useAppStore((s) => s.systemService);
  const refreshSystemServiceStatus = useAppStore((s) => s.refreshSystemServiceStatus);
  const bootstrapped = useAppStore((s) => s.bootstrapped);
  const pushToast = useAppStore((s) => s.pushToast);
  const setTab = useAppStore((s) => s.setTab);

  const [casVal, setCasVal] = useState(session?.cas_sharpening ?? 0.45);
  const [fitMode, setFitMode] = useState(session?.fit_mode ?? "fit");
  const [viewOnly, setViewOnly] = useState(session?.view_only ?? false);
  const [resMode, setResMode] = useState<ResolutionMode>(
    normalizeResolutionMode(session?.resolution_mode)
  );
  const [qualLevel, setQualLevel] = useState<VideoQualityLevel>(
    normalizeQualityLevel(session?.quality_level)
  );
  const [targetFps, setTargetFps] = useState<number>(session?.target_fps || 60);
  const [bitrateCapKbps, setBitrateCapKbps] = useState<number>(0);
  const [degradationPolicy, setDegradationPolicy] = useState<DegradationPolicy>(
    normalizeDegradationPolicy(session?.degradation_policy)
  );
  const [adaptive, setAdaptive] = useState<boolean>(session?.adaptive_bitrate ?? true);
  const [relaunching, setRelaunching] = useState(false);
  const [installingService, setInstallingService] = useState(false);
  const [togglingAudio, setTogglingAudio] = useState(false);
  const [applyingPreset, setApplyingPreset] = useState<string | null>(null);
  const [sendingShortcut, setSendingShortcut] = useState<number | null>(null);
  const [recentSentShortcut, setRecentSentShortcut] = useState<number | null>(null);
  const [reconnectElapsedSec, setReconnectElapsedSec] = useState<number>(0);

  // Keep local viewport & video controls synchronized with authoritative backend SessionSnapshot
  // so transient Connecting state never latches the native viewport into view-only mode.
  useEffect(() => {
    if (!session) return;
    setCasVal(session.cas_sharpening);
    setFitMode(session.fit_mode || "fit");
    setViewOnly(session.view_only);
    if (session.resolution_mode) {
      setResMode(normalizeResolutionMode(session.resolution_mode));
    }
    if (session.quality_level) {
      setQualLevel(normalizeQualityLevel(session.quality_level));
    }
    if (session.target_fps && session.target_fps > 0) {
      setTargetFps(session.target_fps);
    }
    if (session.degradation_policy) {
      setDegradationPolicy(normalizeDegradationPolicy(session.degradation_policy));
    }
    setAdaptive(session.adaptive_bitrate);
  }, [
    session?.cas_sharpening,
    session?.fit_mode,
    session?.view_only,
    session?.resolution_mode,
    session?.quality_level,
    session?.target_fps,
    session?.degradation_policy,
    session?.adaptive_bitrate,
    session?.session_epoch,
  ]);

  const hostForcesViewOnly = Boolean(
    session &&
      session.role === "controller" &&
      !session.permissions.control_mouse &&
      !session.permissions.control_keyboard
  );

  const handleRelaunchAsAdmin = async () => {
    setRelaunching(true);
    try {
      await api.relaunchAsAdmin();
    } catch (e) {
      pushToast("warn", String(e));
      setRelaunching(false);
    }
  };

  const handleInstallSystemService = async () => {
    setInstallingService(true);
    try {
      const st = await api.installSystemService();
      await refreshSystemServiceStatus();
      if (st.helper_connected) {
        pushToast("success", "系统权限服务已启用（SYSTEM）：现已支持锁屏画面与登录密码输入");
      } else {
        pushToast("info", st.message || "已提交系统权限服务启动请求");
      }
    } catch (e) {
      pushToast("warn", String(e));
    } finally {
      setInstallingService(false);
    }
  };

  const handleSendShortcut = async (shortcut: number, label: string) => {
    setSendingShortcut(shortcut);
    try {
      await api.sendSystemShortcut(shortcut);
      setRecentSentShortcut(shortcut);
      pushToast("success", `已向远端发送指令：${label}`);
      setTimeout(() => {
        setRecentSentShortcut((cur) => (cur === shortcut ? null : cur));
      }, 1500);
    } catch (e) {
      pushToast("error", `发送组合键失败: ${String(e)}`);
    } finally {
      setSendingShortcut(null);
    }
  };

  const serviceReady = Boolean(
    systemService?.helper_connected && systemService?.binary_matches_current
  );

  const isConnecting =
    session?.state === "connecting" || session?.state === "authenticating";
  const isReconnecting = session?.state === "reconnecting";

  useEffect(() => {
    if (!isReconnecting) {
      setReconnectElapsedSec(0);
      return;
    }
    const started = Date.now();
    const timer = setInterval(() => {
      setReconnectElapsedSec(Math.floor((Date.now() - started) / 1000));
    }, 500);
    return () => clearInterval(timer);
  }, [isReconnecting]);

  const isActive =
    session?.state === "active" ||
    session?.state === "degraded" ||
    session?.state === "reconnecting";

  const isDegraded = Boolean(
    isActive && (session?.state === "degraded" || session?.degraded || telemetry?.degraded)
  );
  const isLowBwMode = Boolean(
    isActive && (session?.low_bandwidth_mode || telemetry?.low_bandwidth_mode)
  );
  const audioPermitted = Boolean(session?.permissions.receive_audio);
  const audioUserEnabled = session?.audio_user_enabled ?? true;
  const audioCongestionPaused = Boolean(session?.audio_paused || telemetry?.audio_paused);
  const audioBitrateKbps = session?.audio_bitrate_kbps ?? 0;
  const fileBudgetKbps = resolveFileBudgetKbps(telemetry, session);

  const effectiveWidth =
    session?.effective_width && session.effective_width > 0
      ? session.effective_width
      : telemetry?.width || 0;
  const effectiveHeight =
    session?.effective_height && session.effective_height > 0
      ? session.effective_height
      : telemetry?.height || 0;
  const effectiveFps =
    session?.effective_fps && session.effective_fps > 0
      ? session.effective_fps
      : Math.round(telemetry?.render_fps || telemetry?.encode_fps || 0);
  const effectiveBitrateKbps =
    session?.effective_bitrate_kbps && session.effective_bitrate_kbps > 0
      ? session.effective_bitrate_kbps
      : telemetry?.bitrate_kbps || 0;

  const showNetworkProtectionBanner = Boolean(
    isActive &&
      (isDegraded ||
        isLowBwMode ||
        audioCongestionPaused ||
        fileBudgetKbps === 0 ||
        (fileBudgetKbps != null && fileBudgetKbps > 0 && fileBudgetKbps < 500))
  );

  const handleDisconnect = async () => {
    try {
      await api.disconnectSession();
      pushToast("info", "已请求断开当前会话");
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const handleEmergencyStop = async () => {
    try {
      await api.emergencyStop("用户在会话控制台触发紧急停止");
      pushToast("warn", "紧急停止已生效：所有远端输入已归零释放");
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const handleToggleAudio = async () => {
    if (!session) return;
    const nextEnabled = !audioUserEnabled;
    setTogglingAudio(true);
    try {
      await api.setSessionAudioEnabled(nextEnabled, session.session_id || null);
      pushToast(
        "info",
        nextEnabled ? "已开启远程系统音频" : "已静音并暂停远端音频发送（节省带宽）"
      );
    } catch (e) {
      pushToast("error", `切换远程音频失败: ${String(e)}`);
    } finally {
      setTogglingAudio(false);
    }
  };

  const applyViewportOpts = async (nextFit: string, nextCas: number, nextViewOnly: boolean) => {
    setFitMode(nextFit);
    setCasVal(nextCas);
    setViewOnly(nextViewOnly);
    try {
      await api.setViewportOptions(nextFit, nextCas, nextViewOnly);
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const activeRemoteDisplay = session?.displays.find(
    (d) => d.numeric_id === session.active_display_numeric_id
  );

  const handleApplyPreset = async (presetId: QuickPresetId) => {
    const presetDef = QUICK_PRESET_OPTIONS.find((p) => p.id === presetId);
    setApplyingPreset(presetId);
    try {
      await api.setQualityPreset(presetId, adaptive, session?.session_id || null);
      if (presetDef) {
        setResMode(presetDef.resolutionMode);
        setQualLevel(presetDef.qualityLevel);
        setTargetFps(presetDef.fps);
        setDegradationPolicy(presetDef.degradationPolicy);
        setBitrateCapKbps(0);
        pushToast("success", `已切换至「${presetDef.label}」预设 (${presetDef.badge})`);
      } else {
        pushToast("success", `已应用画质预设：${presetId}`);
      }
    } catch (e) {
      pushToast("error", `切换画质预设失败: ${String(e)}`);
    } finally {
      setApplyingPreset(null);
    }
  };

  const applyVideoParams = async (
    nextRes: ResolutionMode,
    nextQual: VideoQualityLevel,
    nextFps: number,
    nextAdaptive: boolean,
    nextCapKbps: number = bitrateCapKbps,
    nextPolicy: DegradationPolicy = degradationPolicy
  ) => {
    setResMode(nextRes);
    setQualLevel(nextQual);
    setTargetFps(nextFps);
    setAdaptive(nextAdaptive);
    setBitrateCapKbps(nextCapKbps);
    setDegradationPolicy(nextPolicy);
    const dims = getResolutionDimensions(nextRes);
    const brKbps =
      nextCapKbps > 0
        ? nextCapKbps
        : computeRecommendedBitrateKbps(
            nextRes,
            nextQual,
            nextFps,
            activeRemoteDisplay?.width,
            activeRemoteDisplay?.height
          );
    try {
      await api.setVideoParams({
        maxWidth: dims.width,
        maxHeight: dims.height,
        targetFps: nextFps,
        maxBitrateKbps: brKbps,
        adaptive: nextAdaptive,
        resolutionMode: nextRes,
        qualityLevel: nextQual,
        degradationPolicy: nextPolicy,
      });
      pushToast(
        "success",
        `已应用画面参数：${nextRes === "native" ? "原屏" : nextRes} · ${nextFps}FPS · ${formatBitrateKbps(brKbps, 1)} · ${getDegradationPolicyLabel(nextPolicy)}`
      );
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const toggleHostPermission = async (key: keyof Omit<SessionPermissions, "unattended">) => {
    if (!session) return;
    const next: SessionPermissions = {
      ...session.permissions,
      [key]: !session.permissions[key],
    };
    try {
      await api.updateActivePermissions(next);
      pushToast("info", "已动态更新并即时生效会话权限");
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const fpsSelectOptions = FPS_OPTIONS.includes(targetFps)
    ? FPS_OPTIONS
    : [...FPS_OPTIONS, targetFps].sort((a, b) => a - b);

  const activeTargetBitratePreview =
    bitrateCapKbps > 0
      ? bitrateCapKbps
      : session?.target_bitrate_kbps && session.target_bitrate_kbps > 0
        ? session.target_bitrate_kbps
        : computeRecommendedBitrateKbps(
            resMode,
            qualLevel,
            targetFps,
            activeRemoteDisplay?.width,
            activeRemoteDisplay?.height
          );

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-slate-100">会话控制台与实时遥测</h1>
          <p className="text-xs text-slate-400 mt-1">
            视频画面由独立的 Win32 原生 D3D11VA + FidelityFX CAS 硬件视窗直出渲染，此处负责全双工控制与实时监控
          </p>
        </div>

        {isActive && (
          <div className="flex flex-wrap items-center gap-2.5">
            {session?.role === "controller" && (
              <>
                <button
                  onClick={() =>
                    api.focusNativeViewport().catch((e) => pushToast("error", String(e)))
                  }
                  className="px-3.5 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-xs flex items-center gap-1.5 cursor-pointer"
                >
                  <MonitorUp className="w-4 h-4" />
                  前置原生视窗
                </button>
                <button
                  disabled={!audioPermitted || togglingAudio}
                  onClick={handleToggleAudio}
                  title={
                    !audioPermitted
                      ? "当前会话未授权音频"
                      : audioCongestionPaused
                        ? "当前因网络拥塞被 ABR 自动暂停，点击可手动关闭远程音频"
                        : audioUserEnabled
                          ? "点击关闭远端音频流以节省带宽"
                          : "点击恢复远端音频流"
                  }
                  className={`px-3 py-2 rounded-lg border text-xs font-medium flex items-center gap-1.5 cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed ${
                    !audioPermitted || !audioUserEnabled
                      ? "bg-slate-800 hover:bg-slate-700 border-slate-700 text-slate-300"
                      : audioCongestionPaused
                        ? "bg-amber-500/15 hover:bg-amber-500/25 border-amber-500/45 text-amber-200"
                        : "bg-emerald-500/15 hover:bg-emerald-500/25 border-emerald-500/40 text-emerald-200"
                  }`}
                >
                  {audioUserEnabled && audioPermitted && !audioCongestionPaused ? (
                    <Volume2 className="w-4 h-4 text-emerald-400" />
                  ) : (
                    <VolumeX
                      className={`w-4 h-4 ${audioCongestionPaused ? "text-amber-400" : "text-slate-400"}`}
                    />
                  )}
                  <span>
                    {!audioPermitted
                      ? "音频未授权"
                      : !audioUserEnabled
                        ? "音频已静音"
                        : audioCongestionPaused
                          ? "音频拥堵暂停"
                          : "静音远程音频"}
                  </span>
                </button>
              </>
            )}
            <button
              onClick={handleDisconnect}
              className="px-3.5 py-2 rounded-lg bg-slate-800 hover:bg-slate-700 border border-slate-700 text-xs text-slate-200 flex items-center gap-1.5 cursor-pointer"
            >
              <PowerOff className="w-4 h-4" />
              安全断开
            </button>
            <button
              onClick={handleEmergencyStop}
              className="px-3.5 py-2 rounded-lg bg-rose-500/20 hover:bg-rose-500/30 border border-rose-500/50 text-xs font-semibold text-rose-200 flex items-center gap-1.5 cursor-pointer"
            >
              <ShieldAlert className="w-4 h-4 text-rose-400" />
              紧急停止
            </button>
          </div>
        )}
      </div>

      {/* 会话状态条 */}
      <div className="console-card rounded-2xl p-4 grid grid-cols-2 sm:grid-cols-5 gap-3 text-xs">
        <div>
          <div className="text-slate-500 text-[11px]">FSM 会话状态</div>
          <div
            className={`font-mono text-sm font-semibold mt-0.5 uppercase flex items-center gap-1.5 flex-wrap ${
              session?.state === "degraded" || session?.state === "reconnecting"
                ? "text-amber-300"
                : "text-cyan-300"
            }`}
          >
            <span>
              {session?.state ?? "idle"} ({session?.role ?? "none"})
            </span>
            {isDegraded && (
              <span className="px-1.5 py-0.5 rounded bg-rose-500/20 border border-rose-400/45 text-[10px] text-rose-200 normal-case">
                弱网降级
              </span>
            )}
            {isLowBwMode && !isDegraded && (
              <span className="px-1.5 py-0.5 rounded bg-amber-500/20 border border-amber-400/45 text-[10px] text-amber-200 normal-case">
                低带宽
              </span>
            )}
            {isActive && session?.permissions.unattended && (
              <span className="px-1.5 py-0.5 rounded bg-amber-500/20 border border-amber-400/45 text-[10px] text-amber-200 normal-case">
                无人值守
              </span>
            )}
          </div>
        </div>
        <div>
          <div className="text-slate-500 text-[11px]">对端身份 / Epoch</div>
          <div className="font-mono text-slate-200 mt-0.5 truncate">
            {session?.peer_device_name || "未连接"} · #{session?.session_epoch ?? 0}
          </div>
        </div>
        <div>
          <div className="text-slate-500 text-[11px]">传输路径</div>
          <div className="font-mono text-emerald-300 mt-0.5 truncate">
            {telemetry?.path_label ?? "未连接"}
          </div>
        </div>
        <div>
          <div className="text-slate-500 text-[11px] flex items-center justify-between gap-1">
            <span>音频通道状态</span>
            {isActive && session?.role === "controller" && audioPermitted && (
              <button
                type="button"
                disabled={togglingAudio}
                onClick={handleToggleAudio}
                className="text-[10px] text-cyan-400 hover:underline cursor-pointer disabled:opacity-50"
              >
                {audioUserEnabled ? "关闭" : "开启"}
              </button>
            )}
          </div>
          <div className="flex items-center gap-1.5 mt-0.5 text-slate-200 truncate">
            {!isActive ? (
              <VolumeX className="w-3.5 h-3.5 text-slate-500 shrink-0" />
            ) : !audioPermitted || !audioUserEnabled ? (
              <VolumeX className="w-3.5 h-3.5 text-slate-400 shrink-0" />
            ) : audioCongestionPaused ? (
              <VolumeX className="w-3.5 h-3.5 text-amber-400 shrink-0" />
            ) : session?.audio_available ? (
              <Volume2 className="w-3.5 h-3.5 text-emerald-400 shrink-0" />
            ) : (
              <VolumeX className="w-3.5 h-3.5 text-slate-500 shrink-0" />
            )}
            <span
              className={`truncate ${
                audioCongestionPaused
                  ? "text-amber-200"
                  : !audioUserEnabled && isActive
                    ? "text-slate-400"
                    : "text-slate-200"
              }`}
            >
              {!isActive
                ? session?.audio_status ?? "—"
                : !audioPermitted
                  ? "未授权"
                  : !audioUserEnabled
                    ? "已手动静音"
                    : audioCongestionPaused
                      ? "拥堵自动暂停"
                      : `${session?.audio_status ?? "已开启"}${audioBitrateKbps > 0 ? ` (${audioBitrateKbps}kbps)` : ""}`}
            </span>
          </div>
        </div>
        <div>
          <div className="text-slate-500 text-[11px]">剪贴板同步</div>
          <div className="font-mono text-slate-200 mt-0.5">
            {session?.clipboard_enabled ? "BLAKE3 防回环已启用" : "未授权或关闭"}
          </div>
        </div>
      </div>

      {/* 连接建立中（Connecting / Authenticating）进度提示横幅 */}
      {isConnecting && (
        <div className="rounded-2xl bg-cyan-950/30 border border-cyan-500/45 px-4 py-3.5 flex flex-wrap items-center justify-between gap-3 text-xs">
          <div className="flex items-start gap-3">
            <RefreshCw className="w-4 h-4 text-cyan-400 animate-spin shrink-0 mt-0.5" />
            <div className="space-y-1">
              <div className="font-semibold text-cyan-100">
                {session?.state === "connecting"
                  ? "正在建立 Iroh QUIC 端到端加密传输链路（P2P 直连探测与 Relay 双保险并行中）..."
                  : "连接已建立，正在执行 Ed25519 节点身份认证与细粒度会话权限协商..."}
              </div>
              <div className="text-slate-300 font-mono text-[11px]">
                目标对端：{session?.peer_device_name || session?.peer_endpoint_id || "解析中..."}
              </div>
            </div>
          </div>
          <button
            onClick={handleDisconnect}
            className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 border border-slate-700 text-slate-200 flex items-center gap-1.5 cursor-pointer"
          >
            <PowerOff className="w-3.5 h-3.5" />
            <span>取消连接</span>
          </button>
        </div>
      )}

      {/* 断线自动重连（Reconnecting）保活横幅 */}
      {isReconnecting && (
        <div className="rounded-2xl bg-amber-950/35 border border-amber-500/50 px-4 py-3.5 flex flex-wrap items-center justify-between gap-3 text-xs">
          <div className="flex items-start gap-3">
            <RefreshCw className="w-4 h-4 text-amber-400 animate-spin shrink-0 mt-0.5" />
            <div className="space-y-1">
              <div className="font-semibold text-amber-100 flex flex-wrap items-center gap-2">
                <span>
                  网络闪断自动重连中（已持续 {reconnectElapsedSec}s
                  {session?.reconnect_attempt ? ` · 第 ${session.reconnect_attempt} 次重拨` : ""}）
                </span>
                <span className="px-2 py-0.5 rounded bg-amber-500/20 border border-amber-400/40 font-mono text-[10px] text-amber-200">
                  Epoch #{session?.session_epoch ?? 0} · 原生渲染视窗保持开启
                </span>
              </div>
              <div className="text-amber-200/90 leading-relaxed">
                正在通过指数退避自动重拨 Iroh Direct / Relay 路径并校验 ResumeToken，恢复连接后将立即请求关键帧无缝接续画面与键鼠控制。
              </div>
            </div>
          </div>
          <button
            onClick={handleDisconnect}
            className="px-3 py-1.5 rounded-lg bg-rose-500/20 hover:bg-rose-500/30 border border-rose-500/45 text-rose-100 font-medium flex items-center gap-1.5 shrink-0 cursor-pointer"
          >
            <PowerOff className="w-3.5 h-3.5" />
            <span>放弃重连并断开</span>
          </button>
        </div>
      )}

      {/* 未连接 / 已断开状态提示与错误原因诊断 */}
      {!isActive && !isConnecting && (
        <div className="rounded-2xl bg-slate-900/75 border border-slate-800 px-4 py-4 flex flex-wrap items-center justify-between gap-3 text-xs">
          <div className="space-y-1">
            <div className="font-semibold text-slate-200">
              当前暂无活跃远程会话（本机节点正处于待命监听状态）
            </div>
            {session?.last_error ? (
              <div className="text-rose-300 flex items-center gap-1.5">
                <AlertTriangle className="w-3.5 h-3.5 text-rose-400 shrink-0" />
                <span>最近会话断开原因：{session.last_error}</span>
              </div>
            ) : (
              <div className="text-slate-400">
                可前往「主页连接」输入对端固定 EndpointId 或一次性邀请链接发起远程桌面连接。
              </div>
            )}
          </div>
          <button
            onClick={() => setTab("home")}
            className="px-3.5 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold flex items-center gap-1.5 cursor-pointer"
          >
            <span>前往主页发起连接</span>
            <ArrowRight className="w-3.5 h-3.5" />
          </button>
        </div>
      )}

      {/* 弱网 / 低带宽保护与 ABR 生效状态横幅 */}
      {showNetworkProtectionBanner && (
        <div
          className={`rounded-2xl border px-4 py-3 flex flex-wrap items-center justify-between gap-3 text-xs ${
            isDegraded
              ? "bg-rose-950/25 border-rose-500/40"
              : "bg-amber-950/25 border-amber-500/40"
          }`}
        >
          <div className="space-y-1.5 min-w-0">
            <div className="flex flex-wrap items-center gap-2">
              <AlertTriangle
                className={`w-4 h-4 shrink-0 ${isDegraded ? "text-rose-400" : "text-amber-400"}`}
              />
              <span
                className={`font-semibold ${isDegraded ? "text-rose-100" : "text-amber-100"}`}
              >
                {isDegraded
                  ? "弱网降级保护运行中 (Degraded) — 优先保障键鼠操控低延迟"
                  : "低带宽省流模式运行中 — ABR 动态压低带宽占用"}
              </span>
              <span className="px-2 py-0.5 rounded bg-slate-900/90 border border-slate-700 font-mono text-[10px] text-cyan-200">
                策略: {getDegradationPolicyLabel(session?.degradation_policy)}
              </span>
            </div>

            <div className="flex flex-wrap items-center gap-2 text-[11px] font-mono">
              <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-slate-950/80 border border-slate-800 text-slate-200">
                <Gauge className="w-3 h-3 text-cyan-400" />
                ABR 实际生效：
                {effectiveWidth > 0 ? `${effectiveWidth}×${effectiveHeight}` : "自适应"} @{" "}
                {effectiveFps} FPS · {formatBitrateKbps(effectiveBitrateKbps, 1)}
              </span>

              {audioCongestionPaused && (
                <span className="px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/35 text-amber-200">
                  音频让路：拥堵自动暂停
                </span>
              )}
              {!audioCongestionPaused && audioUserEnabled && audioBitrateKbps > 0 && audioBitrateKbps <= 32 && (
                <span className="px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/35 text-amber-200">
                  音频降码：{audioBitrateKbps} kbps
                </span>
              )}
              {fileBudgetKbps === 0 && (
                <span className="px-2 py-0.5 rounded bg-rose-500/15 border border-rose-500/35 text-rose-200">
                  文件让路：已暂停 (0 kbps)
                </span>
              )}
              {fileBudgetKbps != null && fileBudgetKbps > 0 && fileBudgetKbps < 1000 && (
                <span className="px-2 py-0.5 rounded bg-amber-500/15 border border-amber-500/35 text-amber-200">
                  文件限速：{formatBitrateKbps(fileBudgetKbps, 1)}
                </span>
              )}
            </div>
          </div>

          {session?.role === "controller" && session.quality_preset !== "control_first" && (
            <button
              disabled={applyingPreset !== null}
              onClick={() => handleApplyPreset("control_first")}
              className="px-3 py-1.5 rounded-lg bg-amber-500 hover:bg-amber-400 text-slate-950 font-semibold text-xs flex items-center gap-1.5 shrink-0 cursor-pointer disabled:opacity-50"
            >
              <Zap className="w-3.5 h-3.5" />
              {applyingPreset === "control_first" ? "切换中..." : "一键切至操控优先"}
            </button>
          )}
        </div>
      )}

      {isActive && session?.role === "controller" && (
        <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
          {/* 原生视窗与画质控制 */}
          <div className="console-card rounded-2xl p-4 space-y-4">
            <div className="flex items-center justify-between gap-2">
              <div className="flex items-center gap-2 text-sm font-semibold text-slate-100">
                <Sliders className="w-4 h-4 text-cyan-400" />
                原生 D3D11 视窗与画质参数
              </div>
              <button
                onClick={() => api.toggleNativeFullscreen().catch(() => {})}
                className="px-2.5 py-1 rounded bg-slate-800 hover:bg-slate-700 text-xs text-slate-200 flex items-center gap-1 cursor-pointer"
              >
                <Maximize2 className="w-3.5 h-3.5" />
                全屏切换
              </button>
            </div>

            {/* 一键场景预设（含操控优先/低带宽省流） */}
            <div className="space-y-1.5">
              <div className="flex items-center justify-between text-[11px]">
                <span className="text-slate-400 flex items-center gap-1">
                  <Zap className="w-3 h-3 text-amber-400" />
                  一键场景预设
                </span>
                <span className="font-mono text-slate-500">
                  目标 {formatBitrateKbps(activeTargetBitratePreview, 1)}
                  {effectiveBitrateKbps > 0 &&
                    ` · 实效 ${effectiveWidth > 0 ? `${effectiveWidth}×${effectiveHeight}@${effectiveFps}` : `${effectiveFps}fps`} · ${formatBitrateKbps(effectiveBitrateKbps, 1)}`}
                </span>
              </div>
              <div className="grid grid-cols-2 sm:grid-cols-3 gap-1.5">
                {QUICK_PRESET_OPTIONS.map((presetOpt) => {
                  const selected = session.quality_preset === presetOpt.id;
                  return (
                    <button
                      key={presetOpt.id}
                      type="button"
                      disabled={applyingPreset !== null}
                      onClick={() => handleApplyPreset(presetOpt.id)}
                      title={presetOpt.summary}
                      className={`text-left px-2.5 py-1.5 rounded-lg border transition-all cursor-pointer disabled:opacity-50 ${
                        selected
                          ? presetOpt.lowBandwidth
                            ? "bg-amber-500/20 border-amber-400/60 text-amber-100"
                            : "bg-cyan-500/20 border-cyan-400/60 text-cyan-100"
                          : presetOpt.lowBandwidth
                            ? "bg-amber-950/20 border-amber-500/30 text-amber-200/90 hover:bg-amber-500/15"
                            : "bg-slate-900/80 border-slate-800 text-slate-300 hover:border-slate-700"
                      }`}
                    >
                      <div className="text-[11px] font-semibold truncate">{presetOpt.label}</div>
                      <div className="text-[10px] font-mono text-slate-400 truncate mt-0.5">
                        {presetOpt.badge}
                      </div>
                    </button>
                  );
                })}
              </div>
            </div>

            <div className="space-y-3 text-xs">
              <div className="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
                <div>
                  <label className="block text-slate-400 mb-1">分辨率</label>
                  <select
                    value={resMode}
                    onChange={(e) =>
                      applyVideoParams(
                        e.target.value as ResolutionMode,
                        qualLevel,
                        targetFps,
                        adaptive
                      )
                    }
                    className="w-full rounded-lg bg-slate-950 border border-slate-800 px-2.5 py-1.5 text-xs text-slate-100"
                  >
                    {RESOLUTION_OPTIONS.map((opt) => (
                      <option key={opt.id} value={opt.id}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </div>

                <div>
                  <label className="block text-slate-400 mb-1">画质 / 清晰度</label>
                  <select
                    value={qualLevel}
                    onChange={(e) =>
                      applyVideoParams(
                        resMode,
                        e.target.value as VideoQualityLevel,
                        targetFps,
                        adaptive
                      )
                    }
                    className="w-full rounded-lg bg-slate-950 border border-slate-800 px-2.5 py-1.5 text-xs text-slate-100"
                  >
                    {QUALITY_OPTIONS.map((opt) => (
                      <option key={opt.id} value={opt.id}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </div>

                <div>
                  <label className="block text-slate-400 mb-1">帧频 (FPS)</label>
                  <select
                    value={targetFps}
                    onChange={(e) =>
                      applyVideoParams(resMode, qualLevel, Number(e.target.value), adaptive)
                    }
                    className="w-full rounded-lg bg-slate-950 border border-slate-800 px-2.5 py-1.5 text-xs text-slate-100"
                  >
                    {fpsSelectOptions.map((fps) => (
                      <option key={fps} value={fps}>
                        {fps} FPS
                      </option>
                    ))}
                  </select>
                </div>
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                <div>
                  <label className="block text-slate-400 mb-1">目标码率上限</label>
                  <select
                    value={bitrateCapKbps}
                    onChange={(e) =>
                      applyVideoParams(
                        resMode,
                        qualLevel,
                        targetFps,
                        adaptive,
                        Number(e.target.value),
                        degradationPolicy
                      )
                    }
                    className="w-full rounded-lg bg-slate-950 border border-slate-800 px-2.5 py-1.5 text-xs font-mono text-slate-100"
                  >
                    {BITRATE_CAP_OPTIONS.map((opt) => (
                      <option key={opt.value} value={opt.value}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </div>

                <div>
                  <label className="block text-slate-400 mb-1">弱网降级策略</label>
                  <select
                    value={degradationPolicy}
                    onChange={(e) =>
                      applyVideoParams(
                        resMode,
                        qualLevel,
                        targetFps,
                        adaptive,
                        bitrateCapKbps,
                        e.target.value as DegradationPolicy
                      )
                    }
                    className="w-full rounded-lg bg-slate-950 border border-slate-800 px-2.5 py-1.5 text-xs text-slate-100"
                  >
                    {DEGRADATION_POLICY_OPTIONS.map((opt) => (
                      <option key={opt.id} value={opt.id}>
                        {opt.label}
                      </option>
                    ))}
                  </select>
                </div>
              </div>

              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-1.5">
                  <span className="text-slate-400 mr-1">画面适配</span>
                  {[
                    { id: "fit", label: "等比适应" },
                    { id: "fill", label: "拉伸铺满" },
                    { id: "actual", label: "1:1 原画" },
                  ].map((m) => (
                    <button
                      key={m.id}
                      onClick={() => applyViewportOpts(m.id, casVal, session?.view_only ?? viewOnly)}
                      className={`px-2.5 py-1 rounded-lg border text-[11px] cursor-pointer ${
                        fitMode === m.id
                          ? "bg-cyan-500/20 border-cyan-400/50 text-cyan-200"
                          : "bg-slate-900 border-slate-800 text-slate-400"
                      }`}
                    >
                      {m.label}
                    </button>
                  ))}
                </div>

                <label className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-lg bg-slate-900 border border-slate-800 text-[11px] text-slate-300 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={adaptive}
                    onChange={(e) =>
                      applyVideoParams(resMode, qualLevel, targetFps, e.target.checked)
                    }
                    className="accent-cyan-400"
                  />
                  <span>自适应降码 (ABR)</span>
                </label>
              </div>
            </div>

            <div className="flex flex-wrap items-center justify-between gap-4 pt-1">
              <div className="flex-1 min-w-[180px]">
                <div className="flex justify-between text-xs mb-1">
                  <span className="text-slate-400">FidelityFX CAS 字体锐化</span>
                  <span className="font-mono text-cyan-300">{Math.round(casVal * 100)}%</span>
                </div>
                <input
                  type="range"
                  min={0}
                  max={1}
                  step={0.05}
                  value={casVal}
                  onChange={(e) =>
                    applyViewportOpts(
                      fitMode,
                      parseFloat(e.target.value),
                      session?.view_only ?? viewOnly
                    )
                  }
                  className="w-full accent-cyan-400 cursor-pointer"
                />
              </div>

              <button
                disabled={hostForcesViewOnly}
                onClick={() => applyViewportOpts(fitMode, casVal, !viewOnly)}
                className={`px-3 py-1.5 rounded-lg border text-xs cursor-pointer disabled:opacity-60 disabled:cursor-not-allowed ${
                  viewOnly || hostForcesViewOnly
                    ? "bg-amber-500/20 border-amber-500/40 text-amber-200"
                    : "bg-emerald-500/15 border-emerald-500/40 text-emerald-200"
                }`}
              >
                {hostForcesViewOnly
                  ? "被控端仅授只读"
                  : viewOnly
                    ? "本地仅观看（点击恢复控制）"
                    : "键鼠控制已开启（点击切只读）"}
              </button>
            </div>
          </div>

          {/* 远端多显示器切换 */}
          <div className="console-card rounded-2xl p-4 space-y-3">
            <div className="flex items-center justify-between">
              <div className="flex items-center gap-2 text-sm font-semibold text-slate-100">
                <Monitor className="w-4 h-4 text-emerald-400" />
                被控端显示器拓扑 (Epoch {session.topology_epoch})
              </div>
              <span className="text-xs text-slate-400 font-mono">
                共 {session.displays.length} 台
              </span>
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
              {session.displays.map((d) => {
                const selected = d.numeric_id === session.active_display_numeric_id;
                return (
                  <button
                    key={d.id}
                    onClick={() =>
                      api
                        .switchDisplay(d.id, d.numeric_id)
                        .catch((e) => pushToast("error", String(e)))
                    }
                    className={`text-left rounded-xl p-3 border transition-all cursor-pointer ${
                      selected
                        ? "bg-emerald-500/12 border-emerald-500/45 text-emerald-100"
                        : "bg-slate-900/70 border-slate-800 text-slate-300 hover:border-slate-700"
                    }`}
                  >
                    <div className="flex items-center justify-between text-xs font-semibold">
                      <span className="truncate">{d.name}</span>
                      {d.is_primary && (
                        <span className="text-[10px] font-mono text-cyan-300">主屏</span>
                      )}
                    </div>
                    <div className="font-mono text-[11px] text-slate-400 mt-1">
                      {d.width}×{d.height} @ {d.refresh_hz}Hz · 坐标 ({d.x}, {d.y})
                    </div>
                  </button>
                );
              })}
            </div>

            <div className="pt-2 border-t border-slate-800/80 space-y-2">
              <div className="flex flex-wrap items-center justify-between gap-1 text-xs">
                <span className="text-slate-300 font-medium flex items-center gap-1.5">
                  <Keyboard className="w-3.5 h-3.5 text-cyan-400" />
                  远端系统组合键（含锁屏/登录页解锁）
                </span>
                <span className="text-[11px] text-slate-500">
                  {isReconnecting
                    ? "重连恢复后可立即发送组合键"
                    : "原生视窗内也可按 Ctrl+Alt+End 发送 CAD"}
                </span>
              </div>
              <div className="flex flex-wrap gap-2">
                {[
                  {
                    id: 4,
                    label: "发送 Ctrl+Alt+Del",
                    toastLabel: "Ctrl+Alt+Del (安全注意序列 SAS)",
                    primary: true,
                    icon: "sas" as const,
                  },
                  {
                    id: 3,
                    label: "锁定远端 (Win+L)",
                    toastLabel: "锁定远端屏幕 (Win+L)",
                    primary: false,
                    icon: "lock" as const,
                  },
                  {
                    id: 2,
                    label: "切换窗口 (Alt+Tab)",
                    toastLabel: "切换远端活动窗口 (Alt+Tab)",
                    primary: false,
                    icon: "none" as const,
                  },
                  {
                    id: 1,
                    label: "任务管理器",
                    toastLabel: "打开远端任务管理器 (Ctrl+Shift+Esc)",
                    primary: false,
                    icon: "none" as const,
                  },
                  {
                    id: 0,
                    label: "显示桌面",
                    toastLabel: "切换显示远端桌面 (Win+D)",
                    primary: false,
                    icon: "none" as const,
                  },
                ].map((item) => {
                  const sent = recentSentShortcut === item.id;
                  const busy = sendingShortcut === item.id;
                  const disabled =
                    viewOnly || hostForcesViewOnly || isReconnecting || sendingShortcut !== null;
                  return (
                    <button
                      key={item.id}
                      disabled={disabled}
                      onClick={() => handleSendShortcut(item.id, item.toastLabel)}
                      className={`px-3 py-1.5 rounded-lg border text-xs flex items-center gap-1.5 transition-all cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed ${
                        sent
                          ? "bg-emerald-500/25 border-emerald-400/60 text-emerald-100 font-semibold"
                          : item.primary
                            ? "bg-cyan-500/15 hover:bg-cyan-500/25 border-cyan-500/40 text-cyan-200 font-medium"
                            : "bg-slate-900 hover:bg-slate-800 border-slate-700 text-slate-200"
                      }`}
                    >
                      {sent ? (
                        <Check className="w-3.5 h-3.5 text-emerald-400" />
                      ) : item.icon === "sas" ? (
                        <ShieldCheck className="w-3.5 h-3.5" />
                      ) : item.icon === "lock" ? (
                        <Lock className="w-3.5 h-3.5 text-amber-400" />
                      ) : null}
                      <span>{busy ? "发送中..." : sent ? `${item.label} · 已发送` : item.label}</span>
                    </button>
                  );
                })}
              </div>
            </div>
          </div>
        </div>
      )}

      {/* 被控端权限级别提示（防 Windows 安全桌面 / UIPI 拦截） */}
      {isActive && session?.role === "host" && bootstrapped && !serviceReady && (
        <div className="rounded-2xl bg-amber-950/30 border border-amber-500/40 px-4 py-3 flex flex-wrap items-center justify-between gap-3 text-xs">
          <div className="flex items-start gap-2.5 text-amber-100">
            <ShieldAlert className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" />
            <span>
              {isElevated ? (
                <>
                  被控端当前仅为<strong>普通管理员权限</strong>：进入 Windows{" "}
                  <strong>锁屏 / 输入登录密码</strong>或 UAC
                  弹窗时仍会黑屏且无法注入键鼠。点击右侧启用系统权限服务后立即生效，无需断开重连。
                </>
              ) : (
                <>
                  被控端当前以<strong>标准权限</strong>运行：无法控制管理员窗口、UAC
                  弹窗及锁屏登录密码界面。推荐一键启用系统权限服务。
                </>
              )}
            </span>
          </div>
          <div className="flex items-center gap-2 shrink-0">
            <button
              disabled={installingService}
              onClick={handleInstallSystemService}
              className="px-3 py-1.5 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
            >
              <ShieldCheck className="w-3.5 h-3.5" />
              {installingService ? "正在启动服务..." : "一键启用系统权限服务"}
            </button>
            {!isElevated && (
              <button
                disabled={relaunching}
                onClick={handleRelaunchAsAdmin}
                className="px-3 py-1.5 rounded-lg bg-amber-500/20 hover:bg-amber-500/30 border border-amber-400/45 text-amber-100 font-medium flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
              >
                {relaunching ? "正在请求 UAC..." : "以管理员身份重启"}
              </button>
            )}
          </div>
        </div>
      )}

      {/* 被控端实时权限矩阵动态调节 */}
      {isActive && session?.role === "host" && (
        <div className="console-card rounded-2xl p-4 space-y-3">
          <div className="flex items-center justify-between">
            <h2 className="text-sm font-semibold text-slate-100">被控端实时权限动态调控</h2>
            <span className="text-xs text-slate-400">
              取消鼠标或键盘权限时，将立即释放对端按住的所有按键并阻断输入
            </span>
          </div>
          <div className="flex flex-wrap gap-2">
            {(
              [
                ["control_mouse", "允许鼠标控制"],
                ["control_keyboard", "允许键盘控制"],
                ["receive_audio", "允许系统音频"],
                ["clipboard_read", "允许读取本机剪贴板"],
                ["clipboard_write", "允许写入本机剪贴板"],
                ["file_upload", "允许上传文件至本机"],
                ["file_download", "允许从本机下载"],
                ["switch_display", "允许切换显示器"],
              ] as [keyof Omit<SessionPermissions, "unattended">, string][]
            ).map(([key, label]) => {
              const on = session.permissions[key];
              return (
                <button
                  key={key}
                  onClick={() => toggleHostPermission(key)}
                  className={`px-3 py-1.5 rounded-lg border text-xs font-medium cursor-pointer transition-all ${
                    on
                      ? "bg-emerald-500/15 border-emerald-500/40 text-emerald-200"
                      : "bg-slate-900 border-slate-800 text-slate-500 hover:text-slate-300"
                  }`}
                >
                  {on ? "✓ " : "✕ "}
                  {label}
                </button>
              );
            })}
          </div>
        </div>
      )}

      <TelemetryCharts telemetry={telemetry} />
      <PerformanceMonitor telemetry={telemetry} role={session?.role} session={session} />
    </div>
  );
};
