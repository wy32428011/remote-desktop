import React, { useEffect, useState } from "react";
import { AlertTriangle, Check, Monitor, Shield, X } from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type { SessionPermissions } from "../types";

const PERMISSION_LABELS: { key: keyof Omit<SessionPermissions, "unattended">; label: string }[] = [
  { key: "view_desktop", label: "查看屏幕画面" },
  { key: "control_mouse", label: "控制鼠标指针与点击" },
  { key: "control_keyboard", label: "控制键盘输入" },
  { key: "receive_audio", label: "接收系统音频" },
  { key: "clipboard_read", label: "读取本机剪贴板" },
  { key: "clipboard_write", label: "写入本机剪贴板" },
  { key: "file_upload", label: "向本机上传文件" },
  { key: "file_download", label: "从本机下载文件" },
  { key: "switch_display", label: "切换目标显示器" },
];

export const AuthPromptModal: React.FC = () => {
  const prompts = useAppStore((s) => s.pendingAuthPrompts);
  const removeAuthPrompt = useAppStore((s) => s.removeAuthPrompt);
  const pushToast = useAppStore((s) => s.pushToast);

  const current = prompts[0];
  const [perms, setPerms] = useState<SessionPermissions | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (current) {
      setPerms({ ...current.requested_permissions, unattended: false });
    } else {
      setPerms(null);
    }
  }, [current]);

  if (!current || !perms) {
    return null;
  }

  const toggle = (key: keyof Omit<SessionPermissions, "unattended">) => {
    setPerms((prev) => (prev ? { ...prev, [key]: !prev[key], unattended: false } : prev));
  };

  const handleApprove = async () => {
    setBusy(true);
    try {
      await api.approveAuthPrompt(current.request_id, perms);
      removeAuthPrompt(current.request_id);
      pushToast("success", `已允许 ${current.peer_device_name || current.peer_endpoint_id.slice(0, 8)} 接入`);
    } catch (e) {
      pushToast("error", `授权确认失败: ${String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  const handleReject = async () => {
    setBusy(true);
    try {
      await api.rejectAuthPrompt(current.request_id, "本地用户拒绝了接入请求");
      removeAuthPrompt(current.request_id);
      pushToast("info", "已拒绝该入站控制请求");
    } catch (e) {
      pushToast("error", String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 bg-black/75 backdrop-blur-sm flex items-center justify-center p-4">
      <div className="w-full max-w-lg rounded-2xl console-card border border-cyan-500/40 p-6 space-y-5 shadow-[0_0_60px_rgba(34,211,238,0.18)]">
        <div className="flex items-start justify-between gap-4">
          <div className="flex items-center gap-3">
            <div className="w-11 h-11 rounded-xl bg-cyan-500/15 border border-cyan-400/40 flex items-center justify-center">
              <Shield className="w-6 h-6 text-cyan-300" />
            </div>
            <div>
              <h2 className="text-base font-semibold text-slate-100">入站远程控制授权确认</h2>
              <p className="text-xs text-slate-400 mt-0.5">
                请核对请求设备身份与具体操作权限（无人值守默认关闭）
              </p>
            </div>
          </div>
          {prompts.length > 1 && (
            <span className="px-2 py-0.5 rounded bg-amber-500/20 text-amber-300 text-xs font-mono">
              队列 +{prompts.length - 1}
            </span>
          )}
        </div>

        <div className="rounded-xl bg-slate-900/90 border border-slate-800 p-3.5 space-y-2 text-xs">
          <div className="flex items-center justify-between">
            <span className="text-slate-400 flex items-center gap-1.5">
              <Monitor className="w-3.5 h-3.5" /> 对端设备
            </span>
            <span className="font-medium text-slate-100">
              {current.peer_device_name || "未命名设备"} ({current.peer_platform})
            </span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-slate-400 shrink-0">EndpointId</span>
            <span className="font-mono text-cyan-300 truncate">{current.peer_endpoint_id}</span>
          </div>
          <div className="flex items-center justify-between">
            <span className="text-slate-400">认证模式 / 申请档位</span>
            <span className="font-mono text-slate-200">
              {current.auth_method} · {current.requested_preset}
            </span>
          </div>
        </div>

        <div>
          <div className="text-xs font-medium text-slate-300 mb-2">授予以下最小必需权限：</div>
          <div className="grid grid-cols-2 gap-2">
            {PERMISSION_LABELS.map((item) => {
              const checked = perms[item.key];
              return (
                <button
                  key={item.key}
                  type="button"
                  onClick={() => toggle(item.key)}
                  className={`flex items-center justify-between px-3 py-2 rounded-lg border text-xs transition-all cursor-pointer ${
                    checked
                      ? "bg-emerald-500/12 border-emerald-500/40 text-emerald-200"
                      : "bg-slate-900/60 border-slate-800 text-slate-400 hover:border-slate-700"
                  }`}
                >
                  <span>{item.label}</span>
                  <span
                    className={`w-4 h-4 rounded flex items-center justify-center ${
                      checked ? "bg-emerald-500 text-slate-950" : "bg-slate-800"
                    }`}
                  >
                    {checked && <Check className="w-3 h-3 stroke-[3]" />}
                  </span>
                </button>
              );
            })}
          </div>
        </div>

        <div className="flex items-center gap-2 text-[11px] text-amber-300/90 bg-amber-500/10 border border-amber-500/25 rounded-lg px-3 py-2">
          <AlertTriangle className="w-4 h-4 shrink-0" />
          <span>同意后对方可在所选权限范围内操作本机，随时可点击侧边栏“紧急停止”立即终止。</span>
        </div>

        <div className="flex items-center justify-end gap-3 pt-1">
          <button
            disabled={busy}
            onClick={handleReject}
            className="px-4 py-2 rounded-lg bg-slate-800 hover:bg-rose-500/20 border border-slate-700 hover:border-rose-500/40 text-sm text-slate-200 flex items-center gap-1.5 transition-colors cursor-pointer disabled:opacity-50"
          >
            <X className="w-4 h-4" />
            拒绝请求
          </button>
          <button
            disabled={busy}
            onClick={handleApprove}
            className="px-5 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-sm flex items-center gap-1.5 transition-colors cursor-pointer disabled:opacity-50"
          >
            <Check className="w-4 h-4" />
            允许接入
          </button>
        </div>
      </div>
    </div>
  );
};
