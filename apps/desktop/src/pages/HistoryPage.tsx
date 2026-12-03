import React, { useEffect, useMemo, useState } from "react";
import {
  ArrowDownLeft,
  ArrowUpRight,
  Clock,
  Filter,
  History,
  RefreshCw,
  Search,
  ShieldCheck,
  Wifi,
} from "lucide-react";
import { useAppStore } from "../stores/appStore";

function formatTimestamp(raw: number): string {
  if (!raw) return "-";
  const ms = raw > 1_000_000_000_000 ? raw : raw * 1000;
  return new Date(ms).toLocaleString("zh-CN", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

function formatDuration(ms: number): string {
  if (!ms || ms < 0) return "0s";
  const totalSec = Math.floor(ms / 1000);
  const h = Math.floor(totalSec / 3600);
  const m = Math.floor((totalSec % 3600) / 60);
  const s = totalSec % 60;
  if (h > 0) return `${h}h ${m}m ${s}s`;
  if (m > 0) return `${m}m ${s}s`;
  return `${s}s`;
}

function pathLabel(kind: string): { text: string; cls: string } {
  const k = kind.toLowerCase();
  if (k.includes("direct")) {
    return {
      text: k === "direct_lan" ? "LAN 直连" : "WAN 直连",
      cls: "bg-emerald-500/15 text-emerald-300 border-emerald-500/30",
    };
  }
  if (k.includes("relay")) {
    return {
      text: "Relay 中继",
      cls: "bg-amber-500/15 text-amber-300 border-amber-500/30",
    };
  }
  return {
    text: kind || "未知",
    cls: "bg-slate-800 text-slate-300 border-slate-700",
  };
}

function resultBadge(result: string): string {
  const r = result.toLowerCase();
  if (r.includes("completed") || r.includes("normal") || r.includes("ok") || r.includes("active")) {
    return "bg-emerald-500/15 text-emerald-300 border-emerald-500/30";
  }
  if (r.includes("reject") || r.includes("denied") || r.includes("stop")) {
    return "bg-rose-500/15 text-rose-300 border-rose-500/30";
  }
  if (r.includes("reconnect") || r.includes("timeout")) {
    return "bg-amber-500/15 text-amber-300 border-amber-500/30";
  }
  return "bg-slate-800 text-slate-300 border-slate-700";
}

export const HistoryPage: React.FC = () => {
  const sessionHistory = useAppStore((s) => s.sessionHistory);
  const refreshHistoryAndAudit = useAppStore((s) => s.refreshHistoryAndAudit);

  const [directionFilter, setDirectionFilter] = useState<"all" | "outgoing" | "incoming">("all");
  const [resultFilter, setResultFilter] = useState<"all" | "success" | "rejected">("all");
  const [query, setQuery] = useState("");
  const [refreshing, setRefreshing] = useState(false);

  useEffect(() => {
    void refreshHistoryAndAudit();
  }, [refreshHistoryAndAudit]);

  const handleRefresh = async () => {
    setRefreshing(true);
    await refreshHistoryAndAudit();
    setRefreshing(false);
  };

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return sessionHistory.filter((row) => {
      if (directionFilter !== "all" && row.direction !== directionFilter) {
        return false;
      }
      const r = row.result.toLowerCase();
      if (
        resultFilter === "success" &&
        !(r.includes("completed") || r.includes("normal") || r.includes("ok"))
      ) {
        return false;
      }
      if (
        resultFilter === "rejected" &&
        !(r.includes("reject") || r.includes("denied") || r.includes("fail") || r.includes("error"))
      ) {
        return false;
      }
      if (!q) return true;
      return (
        row.peer_name.toLowerCase().includes(q) ||
        row.peer_id.toLowerCase().includes(q) ||
        row.session_id.toLowerCase().includes(q)
      );
    });
  }, [sessionHistory, directionFilter, resultFilter, query]);

  const stats = useMemo(() => {
    const total = sessionHistory.length;
    const directCount = sessionHistory.filter((r) =>
      r.path_kind.toLowerCase().includes("direct")
    ).length;
    const totalMs = sessionHistory.reduce((acc, r) => acc + (r.duration_ms || 0), 0);
    const completedCount = sessionHistory.filter((r) => {
      const res = r.result.toLowerCase();
      return res.includes("completed") || res.includes("normal") || res.includes("ok");
    }).length;
    return {
      total,
      directRate: total > 0 ? `${Math.round((directCount / total) * 100)}%` : "-",
      avgDuration: total > 0 ? formatDuration(Math.round(totalMs / total)) : "0s",
      completedCount,
    };
  }, [sessionHistory]);

  return (
    <div className="space-y-5 max-w-6xl mx-auto">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div>
          <h1 className="text-xl font-semibold text-slate-100 flex items-center gap-2.5">
            <History className="w-5 h-5 text-cyan-400" />
            <span>会话历史与路径审计</span>
          </h1>
          <p className="text-xs text-slate-400 mt-1">
            查看本地持久化 SQLite 会话记录、对端 EndpointId、P2P Direct/Relay 链路归属与持续时长
          </p>
        </div>

        <button
          onClick={handleRefresh}
          className="px-3.5 py-2 rounded-lg bg-slate-800/80 hover:bg-slate-800 border border-slate-700 text-xs font-medium text-slate-200 flex items-center gap-2 transition-colors cursor-pointer"
        >
          <RefreshCw className={`w-3.5 h-3.5 ${refreshing ? "animate-spin text-cyan-400" : ""}`} />
          <span>刷新记录</span>
        </button>
      </div>

      <div className="grid grid-cols-2 lg:grid-cols-4 gap-3.5">
        <div className="console-card rounded-xl p-4">
          <div className="text-[11px] text-slate-400">累计会话记录</div>
          <div className="text-2xl font-mono font-semibold text-slate-100 mt-1">{stats.total}</div>
        </div>
        <div className="console-card rounded-xl p-4">
          <div className="text-[11px] text-slate-400 flex items-center gap-1.5">
            <ShieldCheck className="w-3.5 h-3.5 text-emerald-400" /> 正常结束会话
          </div>
          <div className="text-2xl font-mono font-semibold text-emerald-300 mt-1">
            {stats.completedCount}
          </div>
        </div>
        <div className="console-card rounded-xl p-4">
          <div className="text-[11px] text-slate-400 flex items-center gap-1.5">
            <Wifi className="w-3.5 h-3.5 text-cyan-400" /> P2P 直连占比
          </div>
          <div className="text-2xl font-mono font-semibold text-cyan-300 mt-1">
            {stats.directRate}
          </div>
        </div>
        <div className="console-card rounded-xl p-4">
          <div className="text-[11px] text-slate-400 flex items-center gap-1.5">
            <Clock className="w-3.5 h-3.5 text-slate-400" /> 平均会话时长
          </div>
          <div className="text-2xl font-mono font-semibold text-slate-200 mt-1">
            {stats.avgDuration}
          </div>
        </div>
      </div>

      <div className="console-card rounded-xl p-4 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-xs text-slate-400 flex items-center gap-1 mr-1">
              <Filter className="w-3.5 h-3.5" /> 筛选:
            </span>
            {(
              [
                { id: "all", label: "全部方向" },
                { id: "outgoing", label: "主动控制" },
                { id: "incoming", label: "被控接入" },
              ] as const
            ).map((opt) => (
              <button
                key={opt.id}
                onClick={() => setDirectionFilter(opt.id)}
                className={`px-2.5 py-1 rounded-md text-xs border transition-colors cursor-pointer ${
                  directionFilter === opt.id
                    ? "bg-cyan-500/15 border-cyan-400/40 text-cyan-200"
                    : "bg-slate-900/80 border-slate-800 text-slate-400 hover:text-slate-200"
                }`}
              >
                {opt.label}
              </button>
            ))}

            <span className="h-4 w-px bg-slate-800 mx-1" />

            {(
              [
                { id: "all", label: "全部结果" },
                { id: "success", label: "正常完成" },
                { id: "rejected", label: "拒绝/失败" },
              ] as const
            ).map((opt) => (
              <button
                key={opt.id}
                onClick={() => setResultFilter(opt.id)}
                className={`px-2.5 py-1 rounded-md text-xs border transition-colors cursor-pointer ${
                  resultFilter === opt.id
                    ? "bg-emerald-500/15 border-emerald-400/40 text-emerald-200"
                    : "bg-slate-900/80 border-slate-800 text-slate-400 hover:text-slate-200"
                }`}
              >
                {opt.label}
              </button>
            ))}
          </div>

          <div className="relative w-full sm:w-64">
            <Search className="w-3.5 h-3.5 text-slate-500 absolute left-3 top-1/2 -translate-y-1/2" />
            <input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder="搜索设备名、EndpointId..."
              className="w-full pl-8 pr-3 py-1.5 rounded-lg bg-slate-950/90 border border-slate-800 text-xs text-slate-200 placeholder:text-slate-600 focus:outline-none focus:border-cyan-500/50"
            />
          </div>
        </div>

        <div className="overflow-x-auto">
          <table className="w-full text-left border-collapse">
            <thead>
              <tr className="border-b border-slate-800/90 text-[11px] uppercase tracking-wider text-slate-500">
                <th className="py-2.5 px-3 font-medium">方向</th>
                <th className="py-2.5 px-3 font-medium">对端设备</th>
                <th className="py-2.5 px-3 font-medium">EndpointId</th>
                <th className="py-2.5 px-3 font-medium">传输路径</th>
                <th className="py-2.5 px-3 font-medium">开始时间</th>
                <th className="py-2.5 px-3 font-medium">持续时长</th>
                <th className="py-2.5 px-3 font-medium">结果状态</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-slate-800/60 text-xs">
              {filtered.length === 0 ? (
                <tr>
                  <td colSpan={7} className="py-10 text-center text-slate-500">
                    暂无符合条件的会话历史记录
                  </td>
                </tr>
              ) : (
                filtered.map((row) => {
                  const p = pathLabel(row.path_kind);
                  const isOutgoing = row.direction === "outgoing";
                  return (
                    <tr key={row.id} className="hover:bg-slate-800/30 transition-colors">
                      <td className="py-2.5 px-3 whitespace-nowrap">
                        <span
                          className={`inline-flex items-center gap-1 px-2 py-0.5 rounded border text-[11px] ${
                            isOutgoing
                              ? "bg-cyan-500/10 border-cyan-500/30 text-cyan-300"
                              : "bg-indigo-500/10 border-indigo-500/30 text-indigo-300"
                          }`}
                        >
                          {isOutgoing ? (
                            <ArrowUpRight className="w-3 h-3" />
                          ) : (
                            <ArrowDownLeft className="w-3 h-3" />
                          )}
                          {isOutgoing ? "控制远端" : "接收控制"}
                        </span>
                      </td>
                      <td className="py-2.5 px-3 font-medium text-slate-200 whitespace-nowrap">
                        {row.peer_name || "未命名节点"}
                      </td>
                      <td className="py-2.5 px-3 font-mono text-slate-400 whitespace-nowrap">
                        {row.peer_id
                          ? `${row.peer_id.slice(0, 10)}...${row.peer_id.slice(-6)}`
                          : "-"}
                      </td>
                      <td className="py-2.5 px-3 whitespace-nowrap">
                        <span className={`px-2 py-0.5 rounded border text-[11px] ${p.cls}`}>
                          {p.text}
                        </span>
                      </td>
                      <td className="py-2.5 px-3 font-mono text-slate-400 whitespace-nowrap">
                        {formatTimestamp(row.started_at)}
                      </td>
                      <td className="py-2.5 px-3 font-mono text-slate-300 whitespace-nowrap">
                        {formatDuration(row.duration_ms)}
                      </td>
                      <td className="py-2.5 px-3 whitespace-nowrap">
                        <span
                          className={`px-2 py-0.5 rounded border text-[11px] ${resultBadge(
                            row.result
                          )}`}
                        >
                          {row.result}
                        </span>
                      </td>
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
