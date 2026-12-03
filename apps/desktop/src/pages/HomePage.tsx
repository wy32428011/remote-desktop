import React, { useState } from "react";
import {
  ArrowRight,
  Check,
  Copy,
  Cpu,
  KeyRound,
  Link2,
  QrCode,
  RefreshCw,
  Shield,
  ShieldAlert,
  ShieldCheck,
  Sparkles,
  Wifi,
} from "lucide-react";
import { QrCodeSvg } from "../components/QrCodeSvg";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type { ConnectOptions } from "../types";

export const HomePage: React.FC = () => {
  const identity = useAppStore((s) => s.identity);
  const capabilities = useAppStore((s) => s.capabilities);
  const session = useAppStore((s) => s.session);
  const isElevated = useAppStore((s) => s.isElevated);
  const bootstrapped = useAppStore((s) => s.bootstrapped);
  const activeInvite = useAppStore((s) => s.activeInvite);
  const setActiveInvite = useAppStore((s) => s.setActiveInvite);
  const pushToast = useAppStore((s) => s.pushToast);
  const setTab = useAppStore((s) => s.setTab);

  const [rawTarget, setRawTarget] = useState("");
  const [authMethod, setAuthMethod] = useState<"invite" | "password" | "interactive">("invite");
  const [password, setPassword] = useState("");
  const [preset, setPreset] = useState<"view_only" | "standard" | "full">("standard");
  const [qualityPreset, setQualityPreset] = useState("hd60");
  const [connecting, setConnecting] = useState(false);
  const [relaunching, setRelaunching] = useState(false);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [showQr, setShowQr] = useState(true);

  const handleRelaunchAsAdmin = async () => {
    setRelaunching(true);
    try {
      await api.relaunchAsAdmin();
    } catch (e) {
      pushToast("warn", String(e));
      setRelaunching(false);
    }
  };

  const copyText = async (key: string, val: string) => {
    await navigator.clipboard.writeText(val);
    setCopiedKey(key);
    pushToast("success", "已复制到剪贴板");
    setTimeout(() => setCopiedKey(null), 1800);
  };

  const handleGenerateInvite = async () => {
    try {
      const res = await api.createInvite();
      setActiveInvite(res);
      pushToast("success", `已生成一次性连接邀请（${res.invite.expires_in_seconds} 秒有效）`);
    } catch (e) {
      pushToast("error", `生成邀请失败: ${String(e)}`);
    }
  };

  const handleConnect = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = rawTarget.trim();
    if (!trimmed) {
      pushToast("warn", "请输入对端 EndpointId 或粘贴连接邀请链接");
      return;
    }
    setConnecting(true);
    try {
      let opts: ConnectOptions = {
        endpoint_id: trimmed,
        relay_urls: [],
        direct_addrs: [],
        auth_method: authMethod,
        invite_id: "",
        invite_token: "",
        password,
        requested_preset: preset,
        requested_permissions: null,
        preferred_codec: null,
        quality_preset: qualityPreset,
        cas_sharpening: 0.35,
        headless_viewport: false,
      };

      if (trimmed.startsWith("rd-invite://") || trimmed.startsWith("{")) {
        const inv = await api.parseInviteInput(trimmed);
        opts = {
          ...opts,
          endpoint_id: inv.endpoint_id,
          relay_urls: inv.relay_urls,
          direct_addrs: inv.direct_addresses,
          auth_method: "invite",
          invite_id: inv.invite_id,
          invite_token: inv.invite_token,
        };
      } else if (authMethod === "invite") {
        opts.auth_method = "interactive";
      }

      await api.connectPeer(opts);
      setTab("session");
    } catch (err) {
      pushToast("error", `连接失败: ${String(err)}`);
    } finally {
      setConnecting(false);
    }
  };

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-slate-100">本机节点与快速连接</h1>
          <p className="text-xs text-slate-400 mt-1">
            所有连接均经由 Iroh QUIC 完成端到端加密，并强制在连接握手后进行应用层身份验证与权限裁剪
          </p>
        </div>
        {session?.state === "active" && (
          <button
            onClick={() => setTab("session")}
            className="px-3.5 py-2 rounded-lg bg-emerald-500/15 hover:bg-emerald-500/25 border border-emerald-500/40 text-emerald-200 text-xs font-medium flex items-center gap-2 cursor-pointer"
          >
            <Wifi className="w-4 h-4 text-emerald-400" />
            返回当前会话控制台
          </button>
        )}
      </div>

      <div className="grid grid-cols-1 xl:grid-cols-12 gap-5">
        {/* 本机被控身份与一次性邀请 */}
        <section className="xl:col-span-5 console-card rounded-2xl p-5 space-y-4">
          <div className="flex items-center justify-between">
            <div className="flex items-center gap-2">
              <Shield className="w-4 h-4 text-cyan-400" />
              <h2 className="text-sm font-semibold text-slate-100">本机节点身份</h2>
            </div>
            <span className="px-2 py-0.5 rounded bg-slate-800 border border-slate-700 text-[11px] font-mono text-slate-300">
              {identity?.platform ?? "windows"} · 无人值守已禁用
            </span>
          </div>

          <div className="rounded-xl bg-slate-950/75 border border-slate-800/90 p-3.5 space-y-2">
            <div className="text-[11px] text-slate-400 flex items-center justify-between">
              <span>本机 EndpointId（Ed25519 公钥指纹）</span>
              <span className="text-cyan-400">{identity?.device_name}</span>
            </div>
            <div className="font-mono text-xs text-cyan-200 break-all leading-relaxed">
              {identity?.endpoint_id ?? "正在初始化 DPAPI 身份密钥..."}
            </div>
            <div className="flex items-center gap-2 pt-1">
              <button
                disabled={!identity}
                onClick={() => identity && copyText("eid", identity.endpoint_id)}
                className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-xs text-slate-200 flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
              >
                {copiedKey === "eid" ? (
                  <Check className="w-3.5 h-3.5 text-emerald-400" />
                ) : (
                  <Copy className="w-3.5 h-3.5" />
                )}
                复制节点 ID
              </button>
              <button
                disabled={!identity}
                onClick={handleGenerateInvite}
                className="px-3 py-1.5 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-xs flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
              >
                <Sparkles className="w-3.5 h-3.5" />
                生成一次性邀请码
              </button>
            </div>
          </div>

          {bootstrapped &&
            (isElevated ? (
              <div className="rounded-xl bg-emerald-950/25 border border-emerald-500/30 px-3.5 py-2.5 flex items-center gap-2 text-xs text-emerald-200">
                <ShieldCheck className="w-4 h-4 text-emerald-400 shrink-0" />
                <span>当前为管理员权限运行，作为被控端时可正常控制高权限窗口与系统设置。</span>
              </div>
            ) : (
              <div className="rounded-xl bg-amber-950/25 border border-amber-500/35 px-3.5 py-2.5 space-y-2 text-xs">
                <div className="flex items-start gap-2 text-amber-200 leading-relaxed">
                  <ShieldAlert className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" />
                  <span>
                    当前为<strong>标准权限</strong>：受 Windows UIPI 保护，被控时无法点击或输入到管理员权限窗口（如任务管理器、管理员终端或提权运行的 IDE）。
                  </span>
                </div>
                <button
                  disabled={relaunching}
                  onClick={handleRelaunchAsAdmin}
                  className="px-3 py-1.5 rounded-lg bg-amber-500/20 hover:bg-amber-500/30 border border-amber-400/45 text-amber-100 font-medium text-xs flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
                >
                  <ShieldCheck className="w-3.5 h-3.5 text-amber-300" />
                  {relaunching ? "正在请求 UAC 提权重启..." : "以管理员身份重启（作为被控端推荐）"}
                </button>
              </div>
            ))}

          {activeInvite && (
            <div className="rounded-xl bg-cyan-950/20 border border-cyan-500/30 p-3.5 space-y-3">
              <div className="flex items-center justify-between text-xs">
                <span className="font-medium text-cyan-200 flex items-center gap-1.5">
                  <Link2 className="w-3.5 h-3.5" />
                  一次性邀请凭证 (仅可兑换 1 次)
                </span>
                <div className="flex items-center gap-2">
                  <button
                    onClick={() => setShowQr((v) => !v)}
                    className="text-slate-400 hover:text-cyan-200 flex items-center gap-1 cursor-pointer"
                  >
                    <QrCode className="w-3.5 h-3.5" />
                    {showQr ? "隐藏二维码" : "显示二维码"}
                  </button>
                  <button
                    onClick={handleGenerateInvite}
                    title="轮换新邀请"
                    className="text-slate-400 hover:text-cyan-200 cursor-pointer"
                  >
                    <RefreshCw className="w-3.5 h-3.5" />
                  </button>
                </div>
              </div>

              {showQr && (
                <div className="flex justify-center py-1">
                  <QrCodeSvg value={activeInvite.compact_link} size={140} />
                </div>
              )}

              <div className="font-mono text-[11px] bg-slate-950/80 border border-slate-800 rounded-lg p-2.5 text-slate-300 break-all max-h-20 overflow-y-auto">
                {activeInvite.compact_link}
              </div>

              <div className="flex items-center gap-2">
                <button
                  onClick={() => copyText("link", activeInvite.compact_link)}
                  className="flex-1 px-3 py-1.5 rounded-lg bg-cyan-500/15 hover:bg-cyan-500/25 border border-cyan-500/35 text-xs text-cyan-200 flex items-center justify-center gap-1.5 cursor-pointer"
                >
                  {copiedKey === "link" ? (
                    <Check className="w-3.5 h-3.5 text-emerald-400" />
                  ) : (
                    <Copy className="w-3.5 h-3.5" />
                  )}
                  复制邀请链接
                </button>
                <button
                  onClick={() => copyText("json", activeInvite.json_pretty)}
                  className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-xs text-slate-200 cursor-pointer"
                >
                  复制 JSON
                </button>
              </div>
            </div>
          )}
        </section>

        {/* 发起远程控制连接 */}
        <section className="xl:col-span-7 console-card rounded-2xl p-5 flex flex-col justify-between space-y-5">
          <form onSubmit={handleConnect} className="space-y-4">
            <div className="flex items-center justify-between">
              <div className="flex items-center gap-2">
                <KeyRound className="w-4 h-4 text-emerald-400" />
                <h2 className="text-sm font-semibold text-slate-100">连接远程主机</h2>
              </div>
              <span className="text-[11px] text-slate-400">
                支持 <code className="text-cyan-300">rd-invite://</code> / 邀请 JSON / 64位 EndpointId
              </span>
            </div>

            <div>
              <label className="block text-xs text-slate-300 mb-1.5">
                目标节点 EndpointId 或一次性连接邀请
              </label>
              <textarea
                rows={3}
                value={rawTarget}
                onChange={(e) => setRawTarget(e.target.value)}
                placeholder="粘贴 rd-invite://v1/... 链接，或输入对端 64 位 EndpointId..."
                className="w-full rounded-xl bg-slate-950/85 border border-slate-800 focus:border-cyan-400/60 focus:outline-none px-3.5 py-2.5 text-xs font-mono text-slate-100 placeholder:text-slate-600"
              />
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <div>
                <label className="block text-xs text-slate-400 mb-1">认证方式</label>
                <select
                  value={authMethod}
                  onChange={(e) =>
                    setAuthMethod(e.target.value as "invite" | "password" | "interactive")
                  }
                  className="w-full rounded-lg bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 focus:border-cyan-400/60 focus:outline-none"
                >
                  <option value="invite">自动识别邀请 / 弹窗审批</option>
                  <option value="interactive">被控端人工弹窗同意</option>
                  <option value="password">Argon2id 访问密码</option>
                </select>
              </div>

              <div>
                <label className="block text-xs text-slate-400 mb-1">申请权限模板</label>
                <select
                  value={preset}
                  onChange={(e) =>
                    setPreset(e.target.value as "view_only" | "standard" | "full")
                  }
                  className="w-full rounded-lg bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 focus:border-cyan-400/60 focus:outline-none"
                >
                  <option value="view_only">只读观看 (View-Only)</option>
                  <option value="standard">标准键鼠+音频 (Standard)</option>
                  <option value="full">全功能 (含剪贴板/文件)</option>
                </select>
              </div>

              <div>
                <label className="block text-xs text-slate-400 mb-1">初始画质档位</label>
                <select
                  value={qualityPreset}
                  onChange={(e) => setQualityPreset(e.target.value)}
                  className="w-full rounded-lg bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 focus:border-cyan-400/60 focus:outline-none"
                >
                  <option value="ultra_low">极低带宽 (540p15)</option>
                  <option value="smooth">流畅优先 (720p30)</option>
                  <option value="balanced">清晰均衡 (1080p30)</option>
                  <option value="hd60">标准高清高刷 (1080p60)</option>
                  <option value="2k60">2K60 超清</option>
                  <option value="2k144">2K144 电竞高刷</option>
                  <option value="4k60">4K60 原生超清</option>
                  <option value="4k120">4K120 极限实验档</option>
                </select>
              </div>
            </div>

            {authMethod === "password" && (
              <div>
                <label className="block text-xs text-slate-400 mb-1">主机访问密码</label>
                <input
                  type="password"
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                  placeholder="输入被控端设置的访问密码"
                  className="w-full rounded-lg bg-slate-950 border border-slate-800 px-3 py-2 text-xs text-slate-100 focus:border-cyan-400/60 focus:outline-none"
                />
              </div>
            )}

            <div className="flex items-center justify-between pt-2">
              <span className="text-[11px] text-slate-400">
                建立会话后将自动拉起独立 D3D11 原生零拷贝硬解视窗，不经浏览器逐帧中转
              </span>
              <button
                disabled={connecting}
                type="submit"
                className="px-5 py-2.5 rounded-xl bg-gradient-to-r from-cyan-500 to-emerald-400 hover:from-cyan-400 hover:to-emerald-300 text-slate-950 font-semibold text-xs flex items-center gap-2 shadow-[0_0_24px_rgba(34,211,238,0.28)] cursor-pointer disabled:opacity-50"
              >
                <span>{connecting ? "正在建立 QUIC 链路..." : "发起远程连接"}</span>
                <ArrowRight className="w-4 h-4" />
              </button>
            </div>
          </form>

          {/* 硬件编解码探测概览 */}
          <div className="border-t border-slate-800/80 pt-4 space-y-2.5">
            <div className="flex items-center gap-2 text-xs font-medium text-slate-300">
              <Cpu className="w-3.5 h-3.5 text-cyan-400" />
              本机真实探测的硬件媒体能力组合
            </div>
            <div className="grid grid-cols-1 md:grid-cols-2 gap-2.5">
              <div className="rounded-xl bg-slate-900/70 border border-slate-800 p-3">
                <div className="text-[11px] text-slate-400 mb-1.5">编码能力 (Host)</div>
                <div className="flex flex-wrap gap-1.5">
                  {(capabilities?.video_encode ?? []).map((p, idx) => (
                    <span
                      key={idx}
                      className={`px-2 py-0.5 rounded text-[11px] font-mono border ${
                        p.hardware
                          ? "bg-emerald-500/12 border-emerald-500/35 text-emerald-200"
                          : "bg-slate-800 border-slate-700 text-slate-300"
                      }`}
                    >
                      {p.codec.toUpperCase()} {p.width}×{p.height}@{p.fps}{" "}
                      {p.hardware ? "HW" : "SW"}
                    </span>
                  ))}
                </div>
              </div>
              <div className="rounded-xl bg-slate-900/70 border border-slate-800 p-3">
                <div className="text-[11px] text-slate-400 mb-1.5">D3D11VA 解码能力 (Viewer)</div>
                <div className="flex flex-wrap gap-1.5">
                  {(capabilities?.video_decode ?? []).map((p, idx) => (
                    <span
                      key={idx}
                      className={`px-2 py-0.5 rounded text-[11px] font-mono border ${
                        p.hardware
                          ? "bg-cyan-500/12 border-cyan-500/35 text-cyan-200"
                          : "bg-slate-800 border-slate-700 text-slate-300"
                      }`}
                    >
                      {p.codec.toUpperCase()} {p.width}×{p.height}@{p.fps}{" "}
                      {p.hardware ? "D3D11VA" : "SW"}
                    </span>
                  ))}
                </div>
              </div>
            </div>
          </div>
        </section>
      </div>
    </div>
  );
};
