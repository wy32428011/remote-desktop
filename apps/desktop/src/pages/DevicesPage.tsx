import React, { useEffect, useState } from "react";
import {
  Play,
  Plus,
  Radio,
  RefreshCw,
  Star,
  Trash2,
} from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type { SessionPermissions, TrustStatus } from "../types";
import { formatBitrateKbps } from "../utils/format";
import { getDegradationPolicyLabel, resolveDefaultVideoOptions } from "../utils/videoOptions";

const DEFAULT_PERMS: SessionPermissions = {
  view_desktop: true,
  control_mouse: true,
  control_keyboard: true,
  receive_audio: true,
  clipboard_read: false,
  clipboard_write: false,
  file_upload: false,
  file_download: false,
  switch_display: true,
  unattended: false,
};

export const DevicesPage: React.FC = () => {
  const config = useAppStore((s) => s.config);
  const lanPeers = useAppStore((s) => s.lanPeers);
  const trustedDevices = useAppStore((s) => s.trustedDevices);
  const refreshDevices = useAppStore((s) => s.refreshDevices);
  const pushToast = useAppStore((s) => s.pushToast);
  const setTab = useAppStore((s) => s.setTab);

  const [newEp, setNewEp] = useState("");
  const [newAlias, setNewAlias] = useState("");
  const [connectingId, setConnectingId] = useState<string | null>(null);

  useEffect(() => {
    void refreshDevices();
  }, [refreshDevices]);

  const videoDefaults = resolveDefaultVideoOptions(config);

  const handleConnect = async (
    endpointId: string,
    directAddrs: string[] = [],
    authMethod: "interactive" | "trusted" = "interactive"
  ) => {
    setConnectingId(endpointId);
    try {
      const defaults = resolveDefaultVideoOptions(useAppStore.getState().config);
      await api.connectPeer({
        endpoint_id: endpointId,
        relay_urls: [],
        direct_addrs: directAddrs,
        auth_method: authMethod,
        invite_id: "",
        invite_token: "",
        password: "",
        requested_preset: "standard",
        requested_permissions: null,
        preferred_codec: null,
        quality_preset: defaults.qualityPreset,
        resolution_mode: defaults.resolutionMode,
        quality_level: defaults.qualityLevel,
        target_width: defaults.targetWidth,
        target_height: defaults.targetHeight,
        target_fps: defaults.targetFps,
        target_bitrate_kbps: defaults.targetBitrateKbps,
        adaptive_bitrate: defaults.adaptiveBitrate,
        degradation_policy: defaults.degradationPolicy,
        cas_sharpening: 0.45,
        headless_viewport: false,
      });
      setTab("session");
    } catch (e) {
      pushToast("error", `连接失败: ${String(e)}`);
    } finally {
      setConnectingId(null);
    }
  };

  const handleAddDevice = async (e: React.FormEvent) => {
    e.preventDefault();
    if (newEp.trim().length < 16) {
      pushToast("warn", "请输入完整的对端 EndpointId");
      return;
    }
    try {
      await api.upsertTrustedDevice({
        endpoint_id: newEp.trim(),
        alias: newAlias.trim() || `设备-${newEp.trim().slice(0, 6)}`,
        trust_level: "ask_each_time",
        favorite: false,
        platform: "windows",
        permissions: DEFAULT_PERMS,
      });
      setNewEp("");
      setNewAlias("");
      await refreshDevices();
      pushToast("success", "已保存到设备簿");
    } catch (err) {
      pushToast("error", String(err));
    }
  };

  const toggleTrust = async (
    endpoint_id: string,
    alias: string,
    trust_level: TrustStatus,
    favorite: boolean,
    platform: string,
    permissions: SessionPermissions
  ) => {
    try {
      await api.upsertTrustedDevice({
        endpoint_id,
        alias,
        trust_level,
        favorite,
        platform,
        permissions,
      });
      await refreshDevices();
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const removeDevice = async (endpointId: string) => {
    try {
      await api.removeTrustedDevice(endpointId);
      await refreshDevices();
      pushToast("info", "已移出设备列表");
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-xl font-semibold text-slate-100">局域网发现与设备管理</h1>
          <p className="text-xs text-slate-400 mt-1">
            基于 Iroh mDNS Address Lookup 自动发现局域网在线节点，并管理已配对设备的信任等级与授权范围
          </p>
        </div>
        <div className="flex items-center gap-2.5">
          <span className="px-2.5 py-1.5 rounded-lg bg-slate-900/80 border border-slate-800 text-[11px] font-mono text-slate-300">
            默认画质：{videoDefaults.resolutionMode === "native" ? "原屏" : videoDefaults.resolutionMode} ·{" "}
            {videoDefaults.targetFps}FPS · {formatBitrateKbps(videoDefaults.targetBitrateKbps, 1)} ·{" "}
            {getDegradationPolicyLabel(videoDefaults.degradationPolicy)}
          </span>
          <button
            onClick={() => refreshDevices()}
            className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 border border-slate-700 text-xs text-slate-200 flex items-center gap-1.5 cursor-pointer"
          >
            <RefreshCw className="w-3.5 h-3.5" />
            立即刷新
          </button>
        </div>
      </div>

      {/* 局域网 mDNS 实时发现 */}
      <section className="console-card rounded-2xl p-4 space-y-3">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2 text-sm font-semibold text-slate-100">
            <Radio className="w-4 h-4 text-emerald-400" />
            局域网自动发现 ({lanPeers.length})
          </div>
          <span className="text-[11px] font-mono text-slate-400">mDNS LAN_ONLY/AUTO 直连直通</span>
        </div>

        {lanPeers.length === 0 ? (
          <div className="rounded-xl bg-slate-900/50 border border-dashed border-slate-800 py-6 text-center text-xs text-slate-500">
            暂未在局域网内探测到其他 RemoteDesktop 节点（确保对方已运行本程序且启用局域网发现）
          </div>
        ) : (
          <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-3 gap-3">
            {lanPeers.map((peer) => (
              <div
                key={peer.endpoint_id}
                className="rounded-xl bg-slate-900/80 border border-emerald-500/25 p-3.5 space-y-2.5"
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="font-medium text-sm text-slate-100 truncate">
                    {peer.device_name || "局域网节点"}
                  </span>
                  <span className="px-2 py-0.5 rounded bg-emerald-500/15 text-emerald-300 text-[10px] font-mono">
                    LAN 直达
                  </span>
                </div>
                <div className="font-mono text-[11px] text-cyan-300 truncate">
                  {peer.endpoint_id}
                </div>
                <div className="font-mono text-[10px] text-slate-400 truncate">
                  {(peer.direct_addrs ?? []).slice(0, 2).join(", ") || "自动解析中"}
                </div>
                <button
                  disabled={connectingId === peer.endpoint_id}
                  onClick={() => handleConnect(peer.endpoint_id, peer.direct_addrs ?? [])}
                  className="w-full py-1.5 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-xs flex items-center justify-center gap-1.5 cursor-pointer disabled:opacity-50"
                >
                  <Play className="w-3.5 h-3.5" />
                  {connectingId === peer.endpoint_id ? "连接中..." : "发起局域网直连"}
                </button>
              </div>
            ))}
          </div>
        )}
      </section>

      {/* 新增与管理设备簿 */}
      <section className="console-card rounded-2xl p-4 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h2 className="text-sm font-semibold text-slate-100">
            已记录设备簿 ({trustedDevices.length})
          </h2>
          <form onSubmit={handleAddDevice} className="flex flex-wrap items-center gap-2">
            <input
              value={newAlias}
              onChange={(e) => setNewAlias(e.target.value)}
              placeholder="设备别名"
              className="rounded-lg bg-slate-950 border border-slate-800 px-3 py-1.5 text-xs text-slate-100 w-32"
            />
            <input
              value={newEp}
              onChange={(e) => setNewEp(e.target.value)}
              placeholder="对端 64 位 EndpointId"
              className="rounded-lg bg-slate-950 border border-slate-800 px-3 py-1.5 text-xs font-mono text-slate-100 w-64"
            />
            <button
              type="submit"
              className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 border border-slate-700 text-xs text-slate-100 flex items-center gap-1 cursor-pointer"
            >
              <Plus className="w-3.5 h-3.5" />
              添加设备
            </button>
          </form>
        </div>

        <div className="overflow-x-auto">
          <table className="w-full text-left border-collapse text-xs">
            <thead>
              <tr className="border-b border-slate-800 text-slate-400">
                <th className="py-2 pr-3 font-medium">设备</th>
                <th className="py-2 pr-3 font-medium">EndpointId</th>
                <th className="py-2 pr-3 font-medium">信任策略</th>
                <th className="py-2 pr-3 font-medium">授权能力</th>
                <th className="py-2 text-right font-medium">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-slate-800/70">
              {trustedDevices.map((dev) => (
                <tr key={dev.endpoint_id} className="hover:bg-slate-900/40">
                  <td className="py-2.5 pr-3">
                    <div className="flex items-center gap-2">
                      <button
                        onClick={() =>
                          toggleTrust(
                            dev.endpoint_id,
                            dev.alias,
                            dev.trust_level,
                            !dev.favorite,
                            dev.platform,
                            dev.permissions
                          )
                        }
                        className="cursor-pointer"
                      >
                        <Star
                          className={`w-3.5 h-3.5 ${
                            dev.favorite ? "text-amber-400 fill-amber-400" : "text-slate-600"
                          }`}
                        />
                      </button>
                      <div>
                        <div className="font-medium text-slate-200">{dev.alias || "未命名"}</div>
                        <div className="text-[10px] text-slate-500">{dev.platform}</div>
                      </div>
                    </div>
                  </td>
                  <td className="py-2.5 pr-3 font-mono text-cyan-300/90 max-w-[180px] truncate">
                    {dev.endpoint_id}
                  </td>
                  <td className="py-2.5 pr-3">
                    <select
                      value={dev.trust_level}
                      onChange={(e) => {
                        const nextTrust = e.target.value as TrustStatus;
                        toggleTrust(
                          dev.endpoint_id,
                          dev.alias,
                          nextTrust,
                          dev.favorite,
                          dev.platform,
                          {
                            ...dev.permissions,
                            unattended: nextTrust === "trusted" ? dev.permissions.unattended : false,
                          }
                        );
                      }}
                      className="rounded bg-slate-950 border border-slate-800 px-2 py-1 text-[11px] text-slate-200"
                    >
                      <option value="ask_each_time">每次弹窗确认</option>
                      <option value="trusted">受信任设备</option>
                      <option value="untrusted">未信任</option>
                      <option value="blocked">已拉黑拒绝</option>
                    </select>
                  </td>
                  <td className="py-2.5 pr-3 text-[11px] text-slate-400 font-mono">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span>
                        {[
                          dev.permissions.control_mouse && "鼠",
                          dev.permissions.control_keyboard && "键",
                          dev.permissions.receive_audio && "音",
                          dev.permissions.clipboard_read && "剪",
                          dev.permissions.file_upload && "文",
                        ]
                          .filter(Boolean)
                          .join(" · ") || "仅观看"}
                      </span>
                      {dev.trust_level === "trusted" && (
                        <button
                          type="button"
                          onClick={() =>
                            toggleTrust(
                              dev.endpoint_id,
                              dev.alias,
                              dev.trust_level,
                              dev.favorite,
                              dev.platform,
                              {
                                ...dev.permissions,
                                unattended: !dev.permissions.unattended,
                              }
                            )
                          }
                          title="开启后，当本机启用无人值守访问时该设备可免弹窗直接接入"
                          className={`px-1.5 py-0.5 rounded border text-[10px] cursor-pointer ${
                            dev.permissions.unattended
                              ? "bg-amber-500/20 border-amber-400/50 text-amber-200"
                              : "bg-slate-900 border-slate-700 text-slate-400 hover:text-slate-200"
                          }`}
                        >
                          {dev.permissions.unattended ? "免确认无人值守: 开" : "免确认无人值守: 关"}
                        </button>
                      )}
                    </div>
                  </td>
                  <td className="py-2.5 text-right space-x-2">
                    {dev.trust_level === "trusted" && (
                      <button
                        disabled={connectingId === dev.endpoint_id}
                        onClick={() => handleConnect(dev.endpoint_id, [], "trusted")}
                        className="px-2.5 py-1 rounded bg-amber-500/15 hover:bg-amber-500/25 border border-amber-500/40 text-amber-200 text-[11px] cursor-pointer disabled:opacity-40"
                      >
                        无人值守连
                      </button>
                    )}
                    <button
                      disabled={dev.trust_level === "blocked" || connectingId === dev.endpoint_id}
                      onClick={() => handleConnect(dev.endpoint_id, [], "interactive")}
                      className="px-2.5 py-1 rounded bg-cyan-500/15 hover:bg-cyan-500/25 border border-cyan-500/35 text-cyan-200 text-[11px] cursor-pointer disabled:opacity-40"
                    >
                      连接
                    </button>
                    <button
                      onClick={() => removeDevice(dev.endpoint_id)}
                      className="p-1 rounded text-slate-500 hover:text-rose-400 cursor-pointer"
                    >
                      <Trash2 className="w-3.5 h-3.5" />
                    </button>
                  </td>
                </tr>
              ))}
              {trustedDevices.length === 0 && (
                <tr>
                  <td colSpan={5} className="py-6 text-center text-slate-500">
                    暂无历史配对或信任设备记录
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </section>
    </div>
  );
};
