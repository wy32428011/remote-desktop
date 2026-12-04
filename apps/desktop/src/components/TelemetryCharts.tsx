import React from "react";
import type { TelemetryPoint, TelemetrySnapshot } from "../types";

interface ChartSeriesProps {
  title: string;
  unit: string;
  color: string;
  data: number[];
  maxFloor?: number;
  decimals?: number;
}

const MiniChart: React.FC<ChartSeriesProps> = ({
  title,
  unit,
  color,
  data,
  maxFloor = 1,
  decimals = 1,
}) => {
  const w = 320;
  const h = 92;
  const pad = 8;
  const values = data.length >= 2 ? data : [0, 0];
  const rawMax = values.reduce((m, v) => Math.max(m, v), 0);
  const peak = Math.max(maxFloor, rawMax * 1.12);
  const latest = data.length > 0 ? data[data.length - 1] : 0;

  const points = values.map((v, i) => {
    const x = pad + (i / (values.length - 1)) * (w - pad * 2);
    const y = h - pad - (Math.max(0, v) / peak) * (h - pad * 2);
    return `${x.toFixed(1)},${y.toFixed(1)}`;
  });
  const area = `${pad},${h - pad} ${points.join(" ")} ${w - pad},${h - pad}`;

  return (
    <div className="rounded-xl bg-slate-900/70 border border-slate-800/90 p-3.5">
      <div className="flex items-center justify-between mb-1.5 gap-2">
        <div className="flex items-center gap-2 min-w-0">
          <span className="text-xs text-slate-400 truncate">{title}</span>
          <span className="text-[10px] font-mono text-slate-500 shrink-0">
            量程 {peak.toFixed(decimals)} {unit}
          </span>
        </div>
        <span className="font-mono text-sm font-semibold shrink-0" style={{ color }}>
          {latest.toFixed(decimals)} {unit}
        </span>
      </div>
      <svg viewBox={`0 0 ${w} ${h}`} className="w-full h-24 overflow-visible">
        <line
          x1={pad}
          y1={h / 2}
          x2={w - pad}
          y2={h / 2}
          stroke="rgba(148,163,184,0.12)"
          strokeDasharray="3 3"
        />
        <polygon points={area} fill={color} fillOpacity={0.12} />
        <polyline
          points={points.join(" ")}
          fill="none"
          stroke={color}
          strokeWidth={2}
          strokeLinejoin="round"
          strokeLinecap="round"
        />
      </svg>
    </div>
  );
};

export const TelemetryCharts: React.FC<{ telemetry: TelemetrySnapshot | null }> = ({
  telemetry,
}) => {
  const history: TelemetryPoint[] = telemetry?.history ?? [];
  const fpsSeries = history.map((p) => p.render_fps || p.capture_fps || 0);
  const rttSeries = history.map((p) => p.rtt_ms || 0);
  const kbpsSeries = history.map((p) => p.bitrate_kbps || 0);

  const maxFps = fpsSeries.reduce((m, v) => Math.max(m, v), 0);
  const fpsMaxFloor = maxFps <= 20 ? 15 : 60;

  const maxKbps = kbpsSeries.reduce((m, v) => Math.max(m, v), 0);
  const useKbpsScale = maxKbps < 1000;
  const bitrateSeries = useKbpsScale ? kbpsSeries : kbpsSeries.map((v) => v / 1000);
  const bitrateMaxFloor = useKbpsScale
    ? maxKbps > 0
      ? Math.max(120, Math.ceil((maxKbps * 1.15) / 50) * 50)
      : 200
    : 1;

  return (
    <div className="grid grid-cols-1 md:grid-cols-3 gap-3.5">
      <MiniChart
        title="渲染帧率"
        unit="FPS"
        color="#22d3ee"
        data={fpsSeries}
        maxFloor={fpsMaxFloor}
        decimals={1}
      />
      <MiniChart
        title="QUIC 链路 RTT"
        unit="ms"
        color="#10b981"
        data={rttSeries}
        maxFloor={10}
        decimals={1}
      />
      <MiniChart
        title="视频码率"
        unit={useKbpsScale ? "kbps" : "Mbps"}
        color="#a78bfa"
        data={bitrateSeries}
        maxFloor={bitrateMaxFloor}
        decimals={useKbpsScale ? 0 : 2}
      />
    </div>
  );
};
