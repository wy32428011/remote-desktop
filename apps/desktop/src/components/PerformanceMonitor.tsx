import React from "react";
import { AlertTriangle, Cpu, Gauge, Network, ShieldCheck } from "lucide-react";
import type { SessionRole, SessionSnapshot, TelemetrySnapshot } from "../types";
import { formatBitrateKbps } from "../utils/format";
import { resolveFileBudgetKbps } from "../utils/videoOptions";

type MetricTone = "cyan" | "emerald" | "amber" | "rose" | "slate";

const MetricBox: React.FC<{
  label: string;
  value: string;
  sub?: string;
  tone?: MetricTone;
}> = ({ label, value, sub, tone = "slate" }) => {
  const textTone =
    tone === "cyan"
      ? "text-cyan-300"
      : tone === "emerald"
        ? "text-emerald-300"
        : tone === "amber"
          ? "text-amber-300"
          : tone === "rose"
            ? "text-rose-300"
            : "text-slate-100";
  return (
    <div className="rounded-lg bg-slate-900/75 border border-slate-800/90 p-3">
      <div className="text-[11px] text-slate-400">{label}</div>
      <div className={`font-mono text-base font-semibold mt-1 ${textTone}`}>{value}</div>
      {sub && (
        <div
          className={`text-[10px] font-mono mt-0.5 truncate ${
            tone === "rose"
              ? "text-rose-300/90"
              : tone === "amber"
                ? "text-amber-300/90"
                : "text-slate-500"
          }`}
          title={sub}
        >
          {sub}
        </div>
      )}
    </div>
  );
};

export const PerformanceMonitor: React.FC<{
  telemetry: TelemetrySnapshot | null;
  role?: SessionRole;
  session?: SessionSnapshot | null;
}> = ({ telemetry, role, session }) => {
  if (!telemetry) {
    return null;
  }

  const missingText =
    telemetry.missing_fields.length > 0
      ? `当前端未产生样本字段: ${telemetry.missing_fields.join(", ")}`
      : "全链路遥测字段完整在线";

  const isController = role === "controller";
  const rxFps = telemetry.rx_fps ?? 0;
  const isDegraded = Boolean(
    telemetry.degraded || session?.degraded || session?.state === "degraded"
  );
  const isLowBw = Boolean(telemetry.low_bandwidth_mode || session?.low_bandwidth_mode);
  const isReconnecting = session?.state === "reconnecting";
  const audioPaused = Boolean(telemetry.audio_paused || session?.audio_paused);
  const fileBudgetKbps = resolveFileBudgetKbps(telemetry, session);

  const highLoss = telemetry.frame_loss_rate > 0.05 || telemetry.packet_loss_rate > 0.03;
  const severeLoss = telemetry.frame_loss_rate > 0.15 || telemetry.packet_loss_rate > 0.08;
  const queueStalled = telemetry.send_queue_age_ms > 400 || telemetry.decode_queue_depth >= 3;

  const fpsLabel = isController ? "接收 / 渲染 FPS" : "采集 / 编码 / 渲染 FPS";
  const fpsValue = isController
    ? `${rxFps.toFixed(0)} / ${telemetry.render_fps.toFixed(0)}`
    : `${telemetry.capture_fps.toFixed(0)} / ${telemetry.encode_fps.toFixed(0)} / ${telemetry.render_fps.toFixed(0)}`;

  let fpsSub: string | undefined;
  let fpsTone: MetricTone = "slate";
  if (isController && telemetry.connected) {
    if (telemetry.frames_decoded === 0) {
      fpsSub = isDegraded || highLoss ? "弱网等待首帧关键帧 (IDR)..." : "等待首帧关键帧 (IDR)...";
      fpsTone = severeLoss ? "rose" : "amber";
    } else if (telemetry.render_fps < 0.5) {
      if (isReconnecting) {
        fpsSub = "链路重连恢复中...";
        fpsTone = "rose";
      } else if (severeLoss || (rxFps >= 0.5 && (highLoss || queueStalled || isDegraded))) {
        fpsSub = "弱网卡顿 / 等待关键帧恢复";
        fpsTone = "rose";
      } else if (isDegraded || highLoss || queueStalled || rxFps >= 0.5) {
        fpsSub = "弱网降级 / 画面恢复中";
        fpsTone = "amber";
      } else if (isLowBw) {
        fpsSub = "低带宽保护（极低帧率等待刷新）";
        fpsTone = "amber";
      } else {
        fpsSub = `静态画面（已渲染 ${telemetry.frames_decoded} 帧）`;
        fpsTone = "emerald";
      }
    } else if (isDegraded) {
      fpsSub = "弱网降级渲染中（操控优先）";
      fpsTone = "amber";
    } else if (isLowBw) {
      fpsSub = "低带宽省流渲染中";
      fpsTone = "amber";
    } else {
      fpsSub = "实时画面渲染中";
      fpsTone = "cyan";
    }
  } else if (!isController && telemetry.connected && isDegraded) {
    fpsSub = "被控端 ABR 弱网降档中";
    fpsTone = "amber";
  }

  const latencySubs: string[] = [];
  if (telemetry.rtt_p95_ms != null) {
    latencySubs.push(`QUIC P95 ${telemetry.rtt_p95_ms.toFixed(1)}ms`);
  }
  if (telemetry.app_rtt_ms != null) {
    latencySubs.push(`控制RTT ${telemetry.app_rtt_ms.toFixed(0)}ms`);
  }

  const bitrateSubs: string[] = [];
  if (telemetry.bandwidth_estimate_kbps != null && telemetry.bandwidth_estimate_kbps > 0) {
    bitrateSubs.push(`估算 ${formatBitrateKbps(telemetry.bandwidth_estimate_kbps, 1)}`);
  }
  if (telemetry.cwnd_bytes != null && telemetry.cwnd_bytes > 0) {
    bitrateSubs.push(`CWND ${Math.round(telemetry.cwnd_bytes / 1024)}KiB`);
  }

  return (
    <div className="console-card rounded-2xl p-4 space-y-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Gauge className="w-4 h-4 text-cyan-400" />
          <h3 className="text-sm font-semibold text-slate-100">实时管线遥测面板</h3>
          <span className="text-[11px] font-mono text-slate-400">
            ({telemetry.sample_window_ms}ms 窗口)
          </span>
        </div>
        <div className="flex flex-wrap items-center gap-2 text-xs">
          <span className="inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full bg-slate-800 border border-slate-700 text-slate-200 font-mono">
            <Network className="w-3.5 h-3.5 text-cyan-400" />
            {telemetry.path_label}
          </span>
          {telemetry.relay_traffic_ratio > 0 && (
            <span className="px-2 py-0.5 rounded bg-amber-500/15 text-amber-300 border border-amber-500/30 font-mono text-[11px]">
              Relay占比 {(telemetry.relay_traffic_ratio * 100).toFixed(0)}%
            </span>
          )}
          {isDegraded && (
            <span className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-rose-500/15 text-rose-200 border border-rose-500/35 font-mono text-[11px]">
              <AlertTriangle className="w-3 h-3 text-rose-400" />
              弱网降级
            </span>
          )}
          {isLowBw && !isDegraded && (
            <span className="px-2 py-0.5 rounded bg-amber-500/15 text-amber-200 border border-amber-500/35 font-mono text-[11px]">
              低带宽模式
            </span>
          )}
          {audioPaused && (
            <span className="px-2 py-0.5 rounded bg-amber-500/15 text-amber-300 border border-amber-500/30 font-mono text-[11px]">
              音频已让路暂停
            </span>
          )}
          {telemetry.connected && fileBudgetKbps === 0 && (
            <span className="px-2 py-0.5 rounded bg-amber-500/15 text-amber-300 border border-amber-500/30 font-mono text-[11px]">
              文件已让路暂停
            </span>
          )}
        </div>
      </div>

      <div className="grid grid-cols-2 sm:grid-cols-4 gap-2.5">
        <MetricBox
          label="端到端合成估算延迟"
          value={
            telemetry.estimated_pipeline_latency_ms != null
              ? `${telemetry.estimated_pipeline_latency_ms.toFixed(1)} ms`
              : "未测得"
          }
          sub={latencySubs.length > 0 ? latencySubs.join(" · ") : undefined}
          tone="cyan"
        />
        <MetricBox
          label="编码耗时 (P95)"
          value={
            telemetry.encode_ms != null ? `${telemetry.encode_ms.toFixed(2)} ms` : "未测得"
          }
          sub={
            telemetry.encode_p95_ms != null
              ? `P95 ${telemetry.encode_p95_ms.toFixed(2)} ms`
              : undefined
          }
          tone="emerald"
        />
        <MetricBox
          label="D3D11 解码 / 渲染"
          value={
            telemetry.decode_ms != null
              ? `${telemetry.decode_ms.toFixed(2)} / ${(telemetry.render_ms ?? 0).toFixed(2)} ms`
              : "未测得"
          }
          sub={`队列深度 ${telemetry.decode_queue_depth}`}
          tone={telemetry.decode_queue_depth >= 3 ? "amber" : "emerald"}
        />
        <MetricBox
          label="画质与硬件通路"
          value={
            telemetry.width > 0
              ? `${telemetry.width}×${telemetry.height} · ${telemetry.codec_name.toUpperCase()}`
              : telemetry.codec_name
          }
          sub={telemetry.hardware_accelerated ? "GPU 零拷贝已启用" : "待激活或软解路径"}
          tone={telemetry.hardware_accelerated ? "cyan" : "amber"}
        />
      </div>

      <div className="grid grid-cols-2 sm:grid-cols-4 gap-2.5">
        <MetricBox label={fpsLabel} value={fpsValue} sub={fpsSub} tone={fpsTone} />
        <MetricBox
          label={isController ? "实时接收吞吐" : "实时编码码率"}
          value={formatBitrateKbps(telemetry.bitrate_kbps, 2)}
          sub={bitrateSubs.length > 0 ? bitrateSubs.join(" · ") : undefined}
          tone={isLowBw || (telemetry.connected && telemetry.bitrate_kbps > 0 && telemetry.bitrate_kbps < 500) ? "amber" : "slate"}
        />
        <MetricBox
          label="丢帧 / 丢包率"
          value={`${(telemetry.frame_loss_rate * 100).toFixed(2)}% / ${(telemetry.packet_loss_rate * 100).toFixed(2)}%`}
          sub={`已丢弃 ${telemetry.frames_dropped} 帧`}
          tone={
            severeLoss
              ? "rose"
              : telemetry.frame_loss_rate > 0.02 || telemetry.packet_loss_rate > 0.02
                ? "amber"
                : "slate"
          }
        />
        <MetricBox
          label={isController ? "累计已解帧数" : "累计已编 / 已解帧"}
          value={
            isController
              ? `${telemetry.frames_decoded}`
              : `${telemetry.frames_encoded} / ${telemetry.frames_decoded}`
          }
          sub={
            telemetry.send_queue_age_ms > 0
              ? `队列驻留 ${telemetry.send_queue_age_ms.toFixed(0)} ms`
              : undefined
          }
          tone={telemetry.send_queue_age_ms > 400 ? "amber" : "slate"}
        />
      </div>

      <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-slate-400 border-t border-slate-800/80 pt-2.5">
        <span className="flex items-center gap-1.5">
          <Cpu className="w-3.5 h-3.5 text-slate-500" />
          口径：{telemetry.estimation_method}
        </span>
        <span className="flex items-center gap-1 font-mono text-slate-500">
          <ShieldCheck className="w-3.5 h-3.5 text-emerald-500/80" />
          {missingText}
        </span>
      </div>
    </div>
  );
};
