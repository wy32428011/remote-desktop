import React from "react";
import type { TelemetryPoint, TelemetrySnapshot } from "../types";

interface ChartSeriesProps {
  title: string;
  unit: string;
  color: string;
  data: number[];
  maxFloor?: number;
}

const MiniChart: React.FC<ChartSeriesProps> = ({
  title,
  unit,
  color,
  data,
  maxFloor = 1,
}) => {
  const w = 320;
  const h = 92;
  const pad = 8;
  const values = data.length >= 2 ? data : [0, 0];
  const peak = Math.max(maxFloor, ...values);
  const latest = data.length > 0 ? data[data.length - 1] : 0;

  const points = values.map((v, i) => {
    const x = pad + (i / (values.length - 1)) * (w - pad * 2);
    const y = h - pad - (Math.max(0, v) / peak) * (h - pad * 2);
    return `${x.toFixed(1)},${y.toFixed(1)}`;
  });
  const area = `${pad},${h - pad} ${points.join(" ")} ${w - pad},${h - pad}`;

  return (
    <div className="rounded-xl bg-slate-900/70 border border-slate-800/90 p-3.5">
      <div className="flex items-center justify-between mb-2">
        <span className="text-xs text-slate-400">{title}</span>
        <span className="font-mono text-sm font-semibold" style={{ color }}>
          {latest.toFixed(1)} {unit}
        </span>
      </div>
      <svg viewBox={`0 0 ${w} ${h}`} className="w-full h-24 overflow-visible">
        <line x1={pad} y1={h / 2} x2={w - pad} y2={h / 2} stroke="rgba(148,163,184,0.12)" strokeDasharray="3 3" />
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
  const mbpsSeries = history.map((p) => (p.bitrate_kbps || 0) / 1000);

  return (
    <div className="grid grid-cols-1 md:grid-cols-3 gap-3.5">
      <MiniChart title="渲染帧率" unit="FPS" color="#22d3ee" data={fpsSeries} maxFloor={60} />
      <MiniChart title="QUIC 链路 RTT" unit="ms" color="#10b981" data={rttSeries} maxFloor={10} />
      <MiniChart title="视频码率" unit="Mbps" color="#a78bfa" data={mbpsSeries} maxFloor={5} />
    </div>
  );
};
