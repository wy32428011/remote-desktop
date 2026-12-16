import React, { useEffect, useState } from "react";
import {
  Activity,
  Check,
  Copy,
  Cpu,
  Download,
  FileJson,
  HardDrive,
  Network,
  RefreshCw,
  ShieldCheck,
} from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import { formatBitrateKbps } from "../utils/format";

export const DiagnosticsPage: React.FC = () => {
  const diagnostics = useAppStore((s) => s.diagnostics);
  const capabilities = useAppStore((s) => s.capabilities);
  const refreshDiagnostics = useAppStore((s) => s.refreshDiagnostics);
  const pushToast = useAppStore((s) => s.pushToast);

  const [refreshing, setRefreshing] = useState(false);
  const [sanitizedJson, setSanitizedJson] = useState<string>("");
  const [exporting, setExporting] = useState(false);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    void refreshDiagnostics();
  }, [refreshDiagnostics]);

  const handleRefresh = async () => {
    setRefreshing(true);
    await refreshDiagnostics();
    setRefreshing(false);
  };

  const handlePreviewExport = async () => {
    setExporting(true);
    try {
      const json = await api.exportSanitizedDiagnostics();
      setSanitizedJson(json);
      pushToast("success", "已生成脱敏诊断快照（已过滤敏感凭据与私钥）");
    } catch (e) {
      pushToast("error", `导出失败: ${String(e)}`);
    } finally {
      setExporting(false);
    }
  };

  const handleSaveFile = async () => {
    try {
      const path = await api.saveSanitizedDiagnosticsFile();
      if (path) {
        pushToast("success", `脱敏诊断报告已保存至: ${path}`);
      }
    } catch (e) {
      pushToast("error", `保存失败: ${String(e)}`);
    }
  };

  const handleCopyJson = async () => {
    if (!sanitizedJson) return;
    await navigator.clipboard.writeText(sanitizedJson);
    setCopied(true);
    pushToast("success", "已复制脱敏诊断 JSON 到剪贴板");
    setTimeout(() => setCopied(false), 1800);
  };

  const net = diagnostics?.network;
  const policy = diagnostics?.effective_policy;
  const tel = diagnostics?.telemetry;

  return (
    <div className="space-y-5 max-w-6xl mx-auto">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div>
          <h1 className="text-xl font-semibold text-slate-100 flex items-center gap-2.5">
            <Activity className="w-5 h-5 text-cyan-400" />
            <span>Iroh 链路诊断与硬件探测</span>
          </h1>
          <p className="text-xs text-slate-400 mt-1">
            查看底层 QUIC Endpoint 绑定地址、Home Relay 状态、实际生效网络策略以及 GPU 媒体管线能力
          </p>
        </div>

        <div className="flex items-center gap-2.5">
          <button
            onClick={handleRefresh}
            className="px-3.5 py-2 rounded-lg bg-slate-800/80 hover:bg-slate-800 border border-slate-700 text-xs font-medium text-slate-200 flex items-center gap-2 transition-colors cursor-pointer"
          >
            <RefreshCw className={`w-3.5 h-3.5 ${refreshing ? "animate-spin text-cyan-400" : ""}`} />
            <span>刷新诊断</span>
          </button>
          <button
            onClick={handlePreviewExport}
            disabled={exporting}
            className="px-3.5 py-2 rounded-lg bg-cyan-500/15 hover:bg-cyan-500/25 border border-cyan-500/40 text-xs font-medium text-cyan-200 flex items-center gap-2 transition-colors cursor-pointer"
          >
            <FileJson className="w-3.5 h-3.5" />
            <span>{exporting ? "生成中..." : "生成脱敏预览"}</span>
          </button>
          <button
            onClick={handleSaveFile}
            className="px-3.5 py-2 rounded-lg bg-emerald-500/15 hover:bg-emerald-500/25 border border-emerald-500/40 text-xs font-medium text-emerald-200 flex items-center gap-2 transition-colors cursor-pointer"
          >
            <Download className="w-3.5 h-3.5" />
            <span>另存为 JSON...</span>
          </button>
        </div>
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        <div className="console-card rounded-xl p-5 space-y-4">
          <div className="flex items-center justify-between">
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <Network className="w-4 h-4 text-cyan-400" />
              <span>Iroh 传输节点状态</span>
            </h2>
            <span
              className={`px-2 py-0.5 rounded text-[11px] font-mono border ${
                net
                  ? "bg-emerald-500/15 border-emerald-500/30 text-emerald-300"
                  : "bg-slate-800 border-slate-700 text-slate-400"
              }`}
            >
              {net ? `MODE: ${net.mode.toUpperCase()}` : "未就绪"}
            </span>
          </div>

          {net ? (
            <div className="space-y-3 text-xs">
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-3 space-y-2">
                <div className="flex items-center justify-between gap-2">
                  <span className="text-slate-400 shrink-0">EndpointId</span>
                  <span className="font-mono text-cyan-300 truncate">{net.endpoint_id}</span>
                </div>
                <div className="flex items-center justify-between gap-2">
                  <span className="text-slate-400 shrink-0">Home Relay</span>
                  <span className="font-mono text-slate-200 truncate">
                    {net.home_relay_url || "未分配"}
                  </span>
                </div>
                <div className="flex items-center justify-between">
                  <span className="text-slate-400">协议栈与 Relay 状态</span>
                  <div className="flex items-center gap-1.5 font-mono text-[11px]">
                    <span
                      className={`px-1.5 py-0.5 rounded border ${
                        net.home_relay_connected
                          ? "bg-emerald-500/15 border-emerald-500/30 text-emerald-300"
                          : "bg-slate-800 border-slate-700 text-slate-400"
                      }`}
                    >
                      Relay {net.home_relay_connected ? "已连" : "未连"}
                    </span>
                    <span
                      className={`px-1.5 py-0.5 rounded border ${
                        net.ipv4_available
                          ? "bg-cyan-500/15 border-cyan-500/30 text-cyan-300"
                          : "bg-slate-800 border-slate-700 text-slate-500"
                      }`}
                    >
                      IPv4
                    </span>
                    <span
                      className={`px-1.5 py-0.5 rounded border ${
                        net.ipv6_available
                          ? "bg-cyan-500/15 border-cyan-500/30 text-cyan-300"
                          : "bg-slate-800 border-slate-700 text-slate-500"
                      }`}
                    >
                      IPv6
                    </span>
                    <span
                      className={`px-1.5 py-0.5 rounded border ${
                        net.datagram_enabled
                          ? "bg-emerald-500/15 border-emerald-500/30 text-emerald-300"
                          : "bg-amber-500/15 border-amber-500/30 text-amber-300"
                      }`}
                    >
                      Datagram {net.datagram_enabled ? "ON" : "OFF"}
                    </span>
                  </div>
                </div>
                <div className="flex items-center justify-between gap-2">
                  <span className="text-slate-400 shrink-0">代理与直连网卡绕过</span>
                  <span
                    className={`font-mono text-[11px] truncate ${
                      net.proxy_bypass_active ? "text-emerald-300" : "text-amber-300"
                    }`}
                  >
                    {net.proxy_bypass_active
                      ? net.bound_physical_nic
                        ? `直连优先 · 已绑定 ${net.bound_physical_nic}`
                        : "直连优先 · 已跳过进程代理"
                      : "跟随系统代理环境变量"}
                  </span>
                </div>
              </div>

              {net.proxy_suspected && (
                <div className="rounded-lg bg-amber-500/10 border border-amber-500/30 p-3 space-y-1">
                  <div className="text-[11px] font-medium text-amber-300">
                    检测到本机代理或 TUN 虚拟网卡
                    {net.proxy_tun_names?.length > 0 ? ` (${net.proxy_tun_names.join(", ")})` : ""}
                  </div>
                  <div className="text-[11px] text-amber-200/90 leading-relaxed">
                    {net.proxy_bypass_active
                      ? "已自动清除进程内代理环境变量、过滤 198.18.0.0/15 虚拟地址并启用抗 Fake-IP 直连解析；如 TUN 驱动仍在系统内核层强制接管 UDP，建议在代理软件（如 Mihomo/Clash）中将 RemoteDesktop 加入进程直连白名单。"
                      : "当前代理模式为跟随系统环境变量，可能引发 P2P 打洞受阻或高延迟，建议在设置中切回「直连优先（跳过本地代理）」。"}
                  </div>
                </div>
              )}

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <div className="rounded-lg bg-slate-950/60 border border-slate-800/80 p-3">
                  <div className="text-[11px] text-slate-400 mb-1.5">
                    本地绑定套接字 ({net.bound_sockets.length})
                  </div>
                  <div className="space-y-1 max-h-28 overflow-y-auto font-mono text-[11px] text-slate-300">
                    {net.bound_sockets.length === 0 ? (
                      <span className="text-slate-600">无</span>
                    ) : (
                      net.bound_sockets.map((s) => (
                        <div key={s} className="truncate">
                          {s}
                        </div>
                      ))
                    )}
                  </div>
                </div>
                <div className="rounded-lg bg-slate-950/60 border border-slate-800/80 p-3">
                  <div className="text-[11px] text-slate-400 mb-1.5">
                    候选直连地址 ({net.direct_addresses.length})
                  </div>
                  <div className="space-y-1 max-h-28 overflow-y-auto font-mono text-[11px] text-emerald-300/90">
                    {net.direct_addresses.length === 0 ? (
                      <span className="text-slate-600">暂未探测到候选地址</span>
                    ) : (
                      net.direct_addresses.map((addr) => (
                        <div key={addr} className="truncate">
                          {addr}
                        </div>
                      ))
                    )}
                  </div>
                </div>
              </div>
            </div>
          ) : (
            <div className="text-xs text-slate-500 py-8 text-center">正在加载网络诊断快照...</div>
          )}
        </div>

        <div className="console-card rounded-xl p-5 space-y-4">
          <div className="flex items-center justify-between">
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <ShieldCheck className="w-4 h-4 text-emerald-400" />
              <span>EffectivePolicy 有效运行策略</span>
            </h2>
            {policy && (
              <span
                className={`px-2 py-0.5 rounded border text-[11px] font-mono ${
                  policy.unattended_allowed
                    ? "bg-amber-500/15 border-amber-500/40 text-amber-200"
                    : "bg-slate-800 border-slate-700 text-slate-300"
                }`}
              >
                无人值守: {policy.unattended_allowed ? "已开启" : "已关闭（默认）"}
              </span>
            )}
          </div>

          {policy ? (
            <div className="space-y-3 text-xs">
              <div className="grid grid-cols-2 gap-2">
                {[
                  { label: "官方节点发现", on: policy.official_discovery_active },
                  { label: "局域网 mDNS 发现", on: policy.lan_discovery_active },
                  { label: "官方 Relay 中继", on: policy.official_relay_active },
                  { label: "私有 Relay 中继", on: policy.custom_relay_active },
                  { label: "允许公网候选地址", on: policy.public_candidates_allowed },
                  { label: "UPnP/NAT-PMP 端口映射", on: policy.portmapper_enabled },
                ].map((item) => (
                  <div
                    key={item.label}
                    className="flex items-center justify-between px-3 py-2 rounded-lg bg-slate-950/75 border border-slate-800/90"
                  >
                    <span className="text-slate-400">{item.label}</span>
                    <span
                      className={`font-mono text-[11px] ${
                        item.on ? "text-emerald-300" : "text-slate-500"
                      }`}
                    >
                      {item.on ? "ACTIVE" : "OFF"}
                    </span>
                  </div>
                ))}
              </div>

              {policy.active_custom_relays.length > 0 && (
                <div className="rounded-lg bg-slate-950/60 border border-slate-800 p-3">
                  <div className="text-[11px] text-slate-400 mb-1">生效私有 Relay URLs</div>
                  <div className="font-mono text-[11px] text-cyan-300 space-y-1">
                    {policy.active_custom_relays.map((u) => (
                      <div key={u} className="truncate">
                        {u}
                      </div>
                    ))}
                  </div>
                </div>
              )}

              {diagnostics?.dedicated_channel?.enabled && (
                <div className="rounded-lg bg-slate-950/60 border border-cyan-500/25 p-3 space-y-1.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-[11px] font-medium text-cyan-300">
                      内置专用通道（内嵌 Relay + Tunnel）
                    </span>
                    <span className="font-mono text-[10px] text-emerald-300">
                      {diagnostics.dedicated_channel.embedded_relay.running ? "RELAY ON" : "RELAY OFF"}{" "}
                      · TUNNEL: {diagnostics.dedicated_channel.tunnel.phase.toUpperCase()}
                    </span>
                  </div>
                  <div className="font-mono text-[11px] text-slate-300 flex flex-wrap justify-between gap-2">
                    <span>
                      本地回环:{" "}
                      {diagnostics.dedicated_channel.embedded_relay.listen_addr ??
                        `127.0.0.1:${diagnostics.dedicated_channel.local_port}`}
                    </span>
                    <span>
                      放行 {diagnostics.dedicated_channel.embedded_relay.allowed_connects} / 拦截{" "}
                      {diagnostics.dedicated_channel.embedded_relay.denied_connects} / 活跃{" "}
                      {diagnostics.dedicated_channel.embedded_relay.active_clients}
                    </span>
                  </div>
                  {diagnostics.dedicated_channel.public_url && (
                    <div className="font-mono text-[11px] text-cyan-200 truncate">
                      公网入口: {diagnostics.dedicated_channel.public_url}
                    </div>
                  )}
                </div>
              )}

              {policy.notices.length > 0 && (
                <div className="rounded-lg bg-amber-500/10 border border-amber-500/30 p-3 space-y-1">
                  <div className="text-[11px] font-medium text-amber-300">策略冲突与裁剪说明</div>
                  {policy.notices.map((n, idx) => (
                    <div key={idx} className="text-[11px] text-amber-200/90 leading-relaxed">
                      · {n}
                    </div>
                  ))}
                </div>
              )}
            </div>
          ) : (
            <div className="text-xs text-slate-500 py-8 text-center">暂无策略摘要</div>
          )}
        </div>
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        <div className="console-card rounded-xl p-5 space-y-3">
          <div className="flex items-center justify-between">
            <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
              <Cpu className="w-4 h-4 text-cyan-400" />
              <span>本机 GPU 编解码能力清单</span>
            </h2>
            {capabilities && (
              <span className="text-[11px] font-mono text-slate-400">
                编码器 {capabilities.video_encode.length} · 解码器 {capabilities.video_decode.length}
              </span>
            )}
          </div>

          <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 text-xs">
            <div className="rounded-lg bg-slate-950/70 border border-slate-800 p-3 space-y-2">
              <div className="text-[11px] font-medium text-slate-300">硬件编码能力 (Host)</div>
              {(capabilities?.video_encode ?? []).map((p, i) => (
                <div
                  key={`${p.codec}-${i}`}
                  className="flex items-center justify-between border-b border-slate-800/60 pb-1.5 last:border-0 last:pb-0"
                >
                  <div>
                    <span className="font-mono font-semibold text-slate-200 uppercase">
                      {p.codec}
                    </span>
                    <span className="text-slate-500 ml-1.5 text-[11px]">
                      {p.width}x{p.height}@{p.fps}
                    </span>
                  </div>
                  <span
                    className={`px-1.5 py-0.5 rounded text-[10px] font-mono ${
                      p.hardware
                        ? "bg-emerald-500/15 text-emerald-300"
                        : "bg-slate-800 text-slate-400"
                    }`}
                  >
                    {p.hardware ? "GPU MFT" : "SW"}
                  </span>
                </div>
              ))}
            </div>

            <div className="rounded-lg bg-slate-950/70 border border-slate-800 p-3 space-y-2">
              <div className="text-[11px] font-medium text-slate-300">硬件解码能力 (Controller)</div>
              {(capabilities?.video_decode ?? []).map((p, i) => (
                <div
                  key={`${p.codec}-${i}`}
                  className="flex items-center justify-between border-b border-slate-800/60 pb-1.5 last:border-0 last:pb-0"
                >
                  <div>
                    <span className="font-mono font-semibold text-slate-200 uppercase">
                      {p.codec}
                    </span>
                    <span className="text-slate-500 ml-1.5 text-[11px]">
                      {p.width}x{p.height}@{p.fps}
                    </span>
                  </div>
                  <span
                    className={`px-1.5 py-0.5 rounded text-[10px] font-mono ${
                      p.hardware
                        ? "bg-cyan-500/15 text-cyan-300"
                        : "bg-slate-800 text-slate-400"
                    }`}
                  >
                    {p.hardware ? "D3D11VA" : "SW"}
                  </span>
                </div>
              ))}
            </div>
          </div>
        </div>

        <div className="console-card rounded-xl p-5 space-y-3">
          <h2 className="text-sm font-semibold text-slate-100 flex items-center gap-2">
            <HardDrive className="w-4 h-4 text-emerald-400" />
            <span>媒体管道与遥测采样</span>
          </h2>
          {tel ? (
            <div className="grid grid-cols-2 sm:grid-cols-3 gap-2.5 text-xs">
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">当前编码/分辨率</div>
                <div className="font-mono text-slate-200 mt-1">
                  {(tel.codec_name || "未激活").toUpperCase()}{" "}
                  {tel.width > 0 ? `${tel.width}x${tel.height}` : ""}
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">编码 / 解码 P95</div>
                <div className="font-mono text-cyan-300 mt-1">
                  {tel.encode_p95_ms != null ? `${tel.encode_p95_ms.toFixed(1)}ms` : "-"} /{" "}
                  {tel.decode_p95_ms != null ? `${tel.decode_p95_ms.toFixed(1)}ms` : "-"}
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">端到端估算管线延迟</div>
                <div className="font-mono text-emerald-300 mt-1">
                  {tel.estimated_pipeline_latency_ms != null
                    ? `${tel.estimated_pipeline_latency_ms.toFixed(1)} ms`
                    : "-"}
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">发送队列驻留 / 深度</div>
                <div className="font-mono text-slate-200 mt-1">
                  {tel.send_queue_age_ms.toFixed(1)}ms · Q:{tel.video_queue_depth}
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">Relay 流量占比</div>
                <div className="font-mono text-slate-200 mt-1">
                  {(tel.relay_traffic_ratio * 100).toFixed(1)}%
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">采集/渲染丢帧</div>
                <div className="font-mono text-slate-200 mt-1">
                  {tel.frames_dropped} ({(tel.frame_loss_rate * 100).toFixed(2)}%)
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">实时码率 / 估算带宽</div>
                <div className="font-mono text-cyan-300 mt-1">
                  {formatBitrateKbps(tel.bitrate_kbps, 1)}
                  {tel.bandwidth_estimate_kbps != null && tel.bandwidth_estimate_kbps > 0
                    ? ` / ${formatBitrateKbps(tel.bandwidth_estimate_kbps, 1)}`
                    : ""}
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">控制 RTT / QUIC CWND</div>
                <div className="font-mono text-slate-200 mt-1">
                  {tel.app_rtt_ms != null ? `${tel.app_rtt_ms.toFixed(0)}ms` : "-"} /{" "}
                  {tel.cwnd_bytes != null && tel.cwnd_bytes > 0
                    ? `${Math.round(tel.cwnd_bytes / 1024)} KiB`
                    : "-"}
                </div>
              </div>
              <div className="rounded-lg bg-slate-950/75 border border-slate-800 p-2.5">
                <div className="text-[11px] text-slate-500">弱网保护 / 文件预算</div>
                <div
                  className={`font-mono mt-1 ${
                    tel.degraded ? "text-rose-300" : tel.low_bandwidth_mode ? "text-amber-300" : "text-emerald-300"
                  }`}
                >
                  {tel.degraded ? "降级保护" : tel.low_bandwidth_mode ? "低带宽" : "正常"}
                  {tel.file_transfer_budget_kbps != null
                    ? ` · ${formatBitrateKbps(tel.file_transfer_budget_kbps, 1)}`
                    : ""}
                </div>
              </div>
            </div>
          ) : null}
          <div className="text-[11px] text-slate-500">
            注：所有遥测数据与诊断导出默认遵循安全脱敏约束，严禁包含私钥、邀请令牌、口令散列及外部私密路径。
          </div>
        </div>
      </div>

      {sanitizedJson && (
        <div className="console-card rounded-xl p-5 space-y-3">
          <div className="flex items-center justify-between">
            <h2 className="text-sm font-semibold text-slate-100">脱敏诊断 JSON 快照预览</h2>
            <button
              onClick={handleCopyJson}
              className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 text-xs text-slate-200 flex items-center gap-1.5 cursor-pointer"
            >
              {copied ? <Check className="w-3.5 h-3.5 text-emerald-400" /> : <Copy className="w-3.5 h-3.5" />}
              <span>{copied ? "已复制" : "复制全部"}</span>
            </button>
          </div>
          <pre className="rounded-lg bg-slate-950 border border-slate-800 p-4 text-[11px] font-mono text-slate-300 overflow-auto max-h-80 leading-relaxed">
            {sanitizedJson}
          </pre>
        </div>
      )}
    </div>
  );
};
