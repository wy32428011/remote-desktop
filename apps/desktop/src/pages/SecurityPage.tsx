import React, { useEffect, useRef, useState } from "react";
import {
  AlertTriangle,
  Eye,
  EyeOff,
  KeyRound,
  Lock,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
  Sparkles,
  Trash2,
} from "lucide-react";
import { UnattendedReadinessCard } from "../components/UnattendedReadinessCard";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";

export const SecurityPage: React.FC = () => {
  const identity = useAppStore((s) => s.identity);
  const config = useAppStore((s) => s.config);
  const hasHostPassword = useAppStore((s) => s.hasHostPassword);
  const systemService = useAppStore((s) => s.systemService);
  const refreshSystemServiceStatus = useAppStore((s) => s.refreshSystemServiceStatus);
  const activeInvites = useAppStore((s) => s.activeInvites);
  const securityAudit = useAppStore((s) => s.securityAudit);
  const refreshSecurityLists = useAppStore((s) => s.refreshSecurityLists);
  const loadBootstrap = useAppStore((s) => s.loadBootstrap);
  const setIdentity = useAppStore((s) => s.setIdentity);
  const setActiveInvite = useAppStore((s) => s.setActiveInvite);
  const setTab = useAppStore((s) => s.setTab);
  const pushToast = useAppStore((s) => s.pushToast);

  const [newPassword, setNewPassword] = useState("");
  const [showPassword, setShowPassword] = useState(false);
  const [busyPassword, setBusyPassword] = useState(false);
  const [busyUnattended, setBusyUnattended] = useState(false);
  const [busyService, setBusyService] = useState(false);
  const [confirmResetKey, setConfirmResetKey] = useState(false);
  const [resettingKey, setResettingKey] = useState(false);
  const [auditFilter, setAuditFilter] = useState("");
  const [highlightPasswordBox, setHighlightPasswordBox] = useState(false);
  const passwordInputRef = useRef<HTMLInputElement | null>(null);

  const focusPasswordPrompt = () => {
    setHighlightPasswordBox(true);
    passwordInputRef.current?.scrollIntoView({ behavior: "smooth", block: "center" });
    setTimeout(() => {
      passwordInputRef.current?.focus();
    }, 120);
    setTimeout(() => {
      setHighlightPasswordBox(false);
    }, 3200);
  };

  const unattendedEnabled = Boolean(config?.security.unattended_access && hasHostPassword);
  const requireTrustedDevice = Boolean(config?.security.unattended_require_trusted_device);
  const serviceReady = Boolean(
    systemService?.helper_connected && systemService?.binary_matches_current
  );

  const handleInstallSystemService = async () => {
    setBusyService(true);
    try {
      const st = await api.installSystemService();
      await refreshSystemServiceStatus();
      if (st.helper_connected) {
        pushToast(
          "success",
          "系统权限服务已就绪（SYSTEM）：支持锁屏画面采集、登录密码输入、UAC 及 Ctrl+Alt+Del"
        );
      } else {
        pushToast("info", st.message || "已请求启动系统权限服务，请点击刷新状态确认");
      }
    } catch (err) {
      pushToast("warn", String(err));
    } finally {
      setBusyService(false);
    }
  };

  const handleUninstallSystemService = async () => {
    setBusyService(true);
    try {
      await api.uninstallSystemService();
      await refreshSystemServiceStatus();
      pushToast("info", "已停止并卸载 RemoteDesktop 系统权限服务");
    } catch (err) {
      pushToast("error", String(err));
    } finally {
      setBusyService(false);
    }
  };

  const handleUpdateUnattended = async (nextEnabled: boolean, nextRequireTrusted: boolean) => {
    if (!config) return;
    if (nextEnabled && !hasHostPassword) {
      pushToast("warn", "已拦截：开启无人值守访问前，必须先设置本机 Argon2id 固定连接密码（≥6位）");
      focusPasswordPrompt();
      return;
    }
    setBusyUnattended(true);
    try {
      await api.updateConfig({
        ...config,
        security: {
          ...config.security,
          unattended_access: nextEnabled,
          unattended_require_trusted_device: nextRequireTrusted,
        },
      });
      await loadBootstrap();
      await refreshSecurityLists();
      pushToast(
        nextEnabled ? "warn" : "success",
        nextEnabled
          ? "已开启无人值守访问：请妥善保管连接密码并定期检查安全审计日志"
          : "已关闭无人值守访问"
      );
    } catch (err) {
      pushToast("error", `更新无人值守策略失败: ${String(err)}`);
    } finally {
      setBusyUnattended(false);
    }
  };

  useEffect(() => {
    void refreshSecurityLists();
  }, [refreshSecurityLists]);

  const handleSetPassword = async (e: React.FormEvent) => {
    e.preventDefault();
    if (newPassword.trim().length < 6) {
      pushToast("warn", "连接密码长度至少需要 6 个字符");
      return;
    }
    setBusyPassword(true);
    try {
      await api.setHostPassword(newPassword);
      setNewPassword("");
      await refreshSecurityLists();
      pushToast("success", "已使用 Argon2id 算法更新本地连接密码并写入 Windows DPAPI");
    } catch (err) {
      pushToast("error", `设置连接密码失败: ${String(err)}`);
    } finally {
      setBusyPassword(false);
    }
  };

  const handleClearPassword = async () => {
    setBusyPassword(true);
    try {
      await api.clearHostPassword();
      await refreshSecurityLists();
      pushToast("info", "已清除本机连接密码");
    } catch (err) {
      pushToast("error", `清除失败: ${String(err)}`);
    } finally {
      setBusyPassword(false);
    }
  };

  const handleIssueInvite = async () => {
    try {
      const inv = await api.createInvite();
      setActiveInvite(inv);
      await refreshSecurityLists();
      pushToast("success", "已生成新的一次性连接邀请，可前往主页查看二维码");
    } catch (err) {
      pushToast("error", String(err));
    }
  };

  const handleRevokeInvites = async () => {
    try {
      await api.revokeAllInvites();
      setActiveInvite(null);
      await refreshSecurityLists();
      pushToast("info", "已吊销全部未兑换连接邀请");
    } catch (err) {
      pushToast("error", String(err));
    }
  };

  const handleResetDeviceIdentity = async () => {
    setResettingKey(true);
    try {
      const next = await api.resetDeviceIdentity();
      setIdentity(next);
      setConfirmResetKey(false);
      await loadBootstrap();
      await refreshSecurityLists();
      pushToast("warn", "设备 Ed25519 身份密钥已重新生成，请通知对端使用新 EndpointId");
    } catch (err) {
      pushToast("error", `重置密钥失败: ${String(err)}`);
    } finally {
      setResettingKey(false);
    }
  };

  const filteredAudit = securityAudit.filter((row) => {
    const q = auditFilter.trim().toLowerCase();
    if (!q) return true;
    return (
      row.event_type.toLowerCase().includes(q) ||
      row.peer_id.toLowerCase().includes(q) ||
      row.detail.toLowerCase().includes(q)
    );
  });

  return (
    <div className="space-y-5 max-w-6xl mx-auto">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div>
          <h1 className="text-xl font-semibold text-slate-100 flex items-center gap-2.5">
            <ShieldCheck className="w-5 h-5 text-emerald-400" />
            <span>安全基线与审计中心</span>
          </h1>
          <p className="text-xs text-slate-400 mt-1">
            端到端 QUIC 身份校验、Argon2id 口令与一次性邀请管理、防暴力破解限流以及安全审计追踪
          </p>
        </div>

        <button
          onClick={() => void refreshSecurityLists()}
          className="px-3.5 py-2 rounded-lg bg-slate-800/80 hover:bg-slate-800 border border-slate-700 text-xs font-medium text-slate-200 flex items-center gap-2 transition-colors cursor-pointer"
        >
          <RefreshCw className="w-3.5 h-3.5" />
          <span>刷新状态</span>
        </button>
      </div>

      <div
        className={`rounded-xl p-4 flex flex-wrap items-center justify-between gap-3 border ${
          unattendedEnabled
            ? "bg-amber-500/8 border-amber-500/35"
            : "bg-emerald-500/8 border-emerald-500/30"
        }`}
      >
        <div className="flex items-start gap-3">
          <Lock
            className={`w-5 h-5 shrink-0 mt-0.5 ${
              unattendedEnabled ? "text-amber-400" : "text-emerald-400"
            }`}
          />
          <div className="text-xs space-y-1">
            <div
              className={`font-semibold ${
                unattendedEnabled ? "text-amber-200" : "text-emerald-200"
              }`}
            >
              {unattendedEnabled
                ? `无人值守访问已开启（Argon2id 口令保护${requireTrustedDevice ? " · 仅限受信任设备" : ""}）`
                : "安全基线默认关闭无人值守访问（unattended_access = false）"}
            </div>
            <div className="text-slate-300">
              禁止业务级 0-RTT；所有远程控制端必须通过 Iroh Ed25519 签名握手与应用层授权，断连与失焦自动执行
              ReleaseAllInputs，无人值守接入将写入审计日志并弹出本机告警。
            </div>
          </div>
        </div>
        <span className="px-2.5 py-1 rounded-md bg-slate-900/70 border border-slate-700 text-[11px] font-mono text-slate-200">
          TLS + EndpointId + Epoch Gate
        </span>
      </div>

      {/* 无人值守全天候 6 项就绪度总览与快捷控制 */}
      <UnattendedReadinessCard onRequestFocusPassword={focusPasswordPrompt} />

      {/* Windows 系统权限服务（锁屏 / 登录密码 / UAC 安全桌面） */}
      <div className="console-card rounded-xl p-5 space-y-3 border border-slate-800">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <ShieldCheck
                className={`w-4 h-4 ${serviceReady ? "text-emerald-400" : "text-amber-400"}`}
              />
              <span>Windows 锁屏 / 安全桌面系统服务（LocalSystem）</span>
              <span
                className={`px-2 py-0.5 rounded border text-[11px] font-mono ${
                  serviceReady
                    ? "bg-emerald-500/15 border-emerald-500/35 text-emerald-300"
                    : "bg-amber-500/15 border-amber-500/35 text-amber-200"
                }`}
              >
                {serviceReady
                  ? "运行中 (SYSTEM)"
                  : systemService?.installed
                    ? systemService.running
                      ? "需同步重启"
                      : "已停止"
                    : "未安装"}
              </span>
            </h2>
            <p className="text-xs text-slate-400 mt-1">
              Windows 的锁屏登录密码界面与 UAC 弹窗运行在受保护的 <code className="text-slate-300">Winlogon</code> 安全桌面，普通管理员权限无法采集画面（导致黑屏）或调用 <code className="text-slate-300">SendInput</code>。
              启用本服务后将以标准 Windows 服务（<code className="text-slate-300">RemoteDesktopSystemHelper</code>）在活动控制台会话提供安全桌面采集、键鼠输入与 <code className="text-slate-300">Ctrl+Alt+Del</code>，并严格校验调用进程身份。
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <button
              type="button"
              disabled={busyService}
              onClick={handleInstallSystemService}
              className="px-3.5 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 text-xs font-semibold transition-colors cursor-pointer disabled:opacity-50"
            >
              {busyService
                ? "处理中..."
                : serviceReady
                  ? "重新同步服务"
                  : systemService?.installed
                    ? "启动并同步服务"
                    : "一键安装并启动服务"}
            </button>
            {systemService?.installed && (
              <button
                type="button"
                disabled={busyService}
                onClick={handleUninstallSystemService}
                className="px-3 py-2 rounded-lg bg-rose-500/15 hover:bg-rose-500/25 border border-rose-500/40 text-rose-200 text-xs font-medium transition-colors cursor-pointer disabled:opacity-50"
              >
                停止并卸载服务
              </button>
            )}
          </div>
        </div>
        {systemService?.message && (
          <div className="text-xs text-slate-300 rounded-lg bg-slate-950/70 border border-slate-800 px-3 py-2">
            当前状态：{systemService.message}
          </div>
        )}
      </div>

      {/* 无人值守访问控制卡片 */}
      <div className="console-card rounded-xl p-5 space-y-3 border border-slate-800">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <ShieldCheck className="w-4 h-4 text-amber-400" />
              <span>无人值守访问控制（默认关闭）</span>
            </h2>
            <p className="text-xs text-slate-400 mt-1">
              开启后，控制端可通过「无人值守密码直连」或经本机明确授权的「受信任设备免确认」直接接入，无需被控端人工点选弹窗。
              清除本机密码时会自动关闭此功能。
            </p>
          </div>
          <button
            type="button"
            disabled={busyUnattended}
            onClick={() => handleUpdateUnattended(!unattendedEnabled, requireTrustedDevice)}
            className={`px-4 py-2 rounded-lg text-xs font-semibold border transition-colors cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed ${
              unattendedEnabled
                ? "bg-amber-500/20 hover:bg-amber-500/30 border-amber-400/50 text-amber-200"
                : "bg-cyan-500 hover:bg-cyan-400 border-cyan-400 text-slate-950"
            }`}
          >
            {busyUnattended
              ? "正在更新策略..."
              : unattendedEnabled
                ? "一键关闭无人值守"
                : "开启无人值守访问"}
          </button>
        </div>

        {!hasHostPassword && (
          <div className="rounded-lg bg-amber-950/30 border border-amber-500/30 px-3 py-2 text-xs text-amber-200 flex items-center gap-2">
            <AlertTriangle className="w-4 h-4 text-amber-400 shrink-0" />
            <span>请先在下方「连接密码防护」中设置本机 Argon2id 访问密码后，方可开启无人值守访问。</span>
          </div>
        )}

        <div className="flex flex-wrap items-center justify-between gap-3 pt-1">
          <label className="inline-flex items-center gap-2 text-xs text-slate-300 cursor-pointer">
            <input
              type="checkbox"
              disabled={busyUnattended || !unattendedEnabled}
              checked={requireTrustedDevice}
              onChange={(e) => handleUpdateUnattended(unattendedEnabled, e.target.checked)}
              className="accent-amber-400"
            />
            <span>仅允许设备簿中标记为「受信任设备」的节点进行无人值守密码连接（推荐更高安全性）</span>
          </label>
          <button
            type="button"
            onClick={() => setTab("devices")}
            className="text-xs text-cyan-400 hover:underline cursor-pointer"
          >
            前往设备管理配置受信任设备 →
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        <div
          className={`console-card rounded-xl p-5 space-y-4 transition-all ${
            highlightPasswordBox
              ? "ring-2 ring-amber-400/80 border-amber-400/60 shadow-[0_0_24px_rgba(251,191,36,0.2)]"
              : ""
          }`}
        >
          <div className="flex items-center justify-between">
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <KeyRound className="w-4 h-4 text-cyan-400" />
              <span>连接密码防护（Argon2id + DPAPI）</span>
            </h2>
            <span
              className={`px-2 py-0.5 rounded border text-[11px] font-mono ${
                hasHostPassword
                  ? "bg-emerald-500/15 border-emerald-500/30 text-emerald-300"
                  : "bg-slate-800 border-slate-700 text-slate-400"
              }`}
            >
              {hasHostPassword ? "已保护" : "未设置密码"}
            </span>
          </div>

          <form onSubmit={handleSetPassword} className="space-y-3">
            <div className="relative">
              <input
                ref={passwordInputRef}
                type={showPassword ? "text" : "password"}
                value={newPassword}
                onChange={(e) => setNewPassword(e.target.value)}
                placeholder={hasHostPassword ? "输入新密码以替换现有密码（>=6位）" : "设置连接密码（>=6位）"}
                className="w-full pr-10 pl-3 py-2 rounded-lg bg-slate-950/90 border border-slate-800 text-xs text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
              />
              <button
                type="button"
                onClick={() => setShowPassword((v) => !v)}
                className="absolute right-2.5 top-1/2 -translate-y-1/2 text-slate-500 hover:text-slate-300 cursor-pointer"
              >
                {showPassword ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
              </button>
            </div>
            <div className="flex items-center gap-2">
              <button
                type="submit"
                disabled={busyPassword}
                className="px-3.5 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 text-xs font-semibold transition-colors cursor-pointer disabled:opacity-50"
              >
                {hasHostPassword ? "更新连接密码" : "保存连接密码"}
              </button>
              {hasHostPassword && (
                <button
                  type="button"
                  disabled={busyPassword}
                  onClick={handleClearPassword}
                  className="px-3.5 py-2 rounded-lg bg-rose-500/15 hover:bg-rose-500/25 border border-rose-500/40 text-rose-200 text-xs font-medium transition-colors cursor-pointer"
                >
                  清除密码
                </button>
              )}
            </div>
          </form>
        </div>

        <div className="console-card rounded-xl p-5 space-y-4">
          <div className="flex items-center justify-between">
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <Sparkles className="w-4 h-4 text-cyan-400" />
              <span>一次性连接邀请 ({activeInvites.length})</span>
            </h2>
            <div className="flex items-center gap-2">
              <button
                onClick={handleIssueInvite}
                className="px-2.5 py-1 rounded bg-cyan-500/15 hover:bg-cyan-500/25 border border-cyan-500/35 text-cyan-200 text-xs cursor-pointer"
              >
                签发邀请
              </button>
              <button
                onClick={handleRevokeInvites}
                className="px-2.5 py-1 rounded bg-rose-500/15 hover:bg-rose-500/25 border border-rose-500/35 text-rose-200 text-xs cursor-pointer"
              >
                全部吊销
              </button>
            </div>
          </div>

          <div className="space-y-2 max-h-36 overflow-y-auto">
            {activeInvites.length === 0 ? (
              <div className="text-xs text-slate-500 py-5 text-center border border-dashed border-slate-800 rounded-lg">
                当前无活跃未兑换邀请，可点击右上角签发或返回{" "}
                <button
                  onClick={() => setTab("home")}
                  className="text-cyan-400 hover:underline cursor-pointer"
                >
                  主页连接
                </button>
              </div>
            ) : (
              activeInvites.map((inv) => (
                <div
                  key={inv.invite_id}
                  className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800 text-xs"
                >
                  <span className="font-mono text-slate-300 truncate">{inv.invite_id}</span>
                  <div className="flex items-center gap-2 shrink-0">
                    <span className="font-mono text-cyan-300">{inv.remaining_seconds}s</span>
                    <span
                      className={`px-1.5 py-0.5 rounded text-[10px] ${
                        inv.redeemed
                          ? "bg-slate-800 text-slate-500"
                          : "bg-emerald-500/15 text-emerald-300"
                      }`}
                    >
                      {inv.redeemed ? "已使用" : "待兑换"}
                    </span>
                  </div>
                </div>
              ))
            )}
          </div>
        </div>
      </div>

      <div className="console-card rounded-xl p-5 border border-rose-500/25 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div>
            <h2 className="text-sm font-semibold text-rose-200 flex items-center gap-2">
              <ShieldAlert className="w-4 h-4 text-rose-400" />
              <span>设备身份密钥重置（危险操作）</span>
            </h2>
            <p className="text-xs text-slate-400 mt-1">
              当前 EndpointId：
              <span className="font-mono text-slate-200 ml-1">
                {identity?.endpoint_id || "未知"}
              </span>
              。重置密钥将立即使本机获得新节点 ID，所有对端上的信任关系需重新配对。
            </p>
          </div>

          {!confirmResetKey ? (
            <button
              onClick={() => setConfirmResetKey(true)}
              className="px-3.5 py-2 rounded-lg bg-rose-500/15 hover:bg-rose-500/25 border border-rose-500/40 text-rose-200 text-xs font-medium flex items-center gap-1.5 cursor-pointer"
            >
              <Trash2 className="w-3.5 h-3.5" />
              <span>重置身份密钥</span>
            </button>
          ) : (
            <div className="flex items-center gap-2 bg-rose-950/50 border border-rose-500/40 px-3 py-2 rounded-lg">
              <AlertTriangle className="w-4 h-4 text-rose-400 shrink-0" />
              <span className="text-xs text-rose-200">确认覆盖 DPAPI 私钥？</span>
              <button
                disabled={resettingKey}
                onClick={handleResetDeviceIdentity}
                className="px-2.5 py-1 rounded bg-rose-500 hover:bg-rose-400 text-white text-xs font-semibold cursor-pointer"
              >
                {resettingKey ? "重置中..." : "确认重置"}
              </button>
              <button
                onClick={() => setConfirmResetKey(false)}
                className="px-2.5 py-1 rounded bg-slate-800 hover:bg-slate-700 text-slate-300 text-xs cursor-pointer"
              >
                取消
              </button>
            </div>
          )}
        </div>
      </div>

      <div className="console-card rounded-xl p-5 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h2 className="text-sm font-semibold text-slate-100">本地安全审计日志 (最近 100 条)</h2>
          <input
            value={auditFilter}
            onChange={(e) => setAuditFilter(e.target.value)}
            placeholder="过滤事件类型 / Peer ID / 详情..."
            className="w-full sm:w-64 px-3 py-1.5 rounded-lg bg-slate-950/90 border border-slate-800 text-xs text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
          />
        </div>

        <div className="overflow-x-auto max-h-80 overflow-y-auto">
          <table className="w-full text-left border-collapse text-xs">
            <thead>
              <tr className="border-b border-slate-800 text-[11px] text-slate-500 uppercase">
                <th className="py-2 px-3">时间</th>
                <th className="py-2 px-3">事件类型</th>
                <th className="py-2 px-3">对端节点</th>
                <th className="py-2 px-3">审计详情</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-slate-800/60">
              {filteredAudit.length === 0 ? (
                <tr>
                  <td colSpan={4} className="py-8 text-center text-slate-500">
                    暂无安全审计记录
                  </td>
                </tr>
              ) : (
                filteredAudit.map((row) => {
                  const ms =
                    row.event_time > 1_000_000_000_000 ? row.event_time : row.event_time * 1000;
                  return (
                    <tr key={row.id} className="hover:bg-slate-800/25">
                      <td className="py-2 px-3 font-mono text-slate-400 whitespace-nowrap">
                        {new Date(ms).toLocaleString("zh-CN")}
                      </td>
                      <td className="py-2 px-3 whitespace-nowrap">
                        <span className="px-2 py-0.5 rounded bg-slate-800 border border-slate-700 font-mono text-[11px] text-cyan-300">
                          {row.event_type}
                        </span>
                      </td>
                      <td className="py-2 px-3 font-mono text-slate-400 whitespace-nowrap">
                        {row.peer_id
                          ? row.peer_id.length > 16
                            ? `${row.peer_id.slice(0, 10)}...${row.peer_id.slice(-4)}`
                            : row.peer_id
                          : "-"}
                      </td>
                      <td className="py-2 px-3 text-slate-300">{row.detail}</td>
                    </tr>
                  );
                })
              )}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
};
