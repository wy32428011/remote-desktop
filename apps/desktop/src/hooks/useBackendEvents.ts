import { useEffect } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import type {
  DedicatedChannelStatus,
  SessionEventPayload,
  SessionSnapshot,
  TelemetrySnapshot,
  UpdateStateSnapshot,
} from "../types";

export function useBackendEvents() {
  const loadBootstrap = useAppStore((s) => s.loadBootstrap);
  const refreshDevices = useAppStore((s) => s.refreshDevices);
  const refreshUpdateState = useAppStore((s) => s.refreshUpdateState);
  const refreshDedicatedChannelStatus = useAppStore((s) => s.refreshDedicatedChannelStatus);
  const setTelemetry = useAppStore((s) => s.setTelemetry);
  const setSession = useAppStore((s) => s.setSession);
  const setDedicatedChannel = useAppStore((s) => s.setDedicatedChannel);
  const setUpdateState = useAppStore((s) => s.setUpdateState);
  const setUpdateModalOpen = useAppStore((s) => s.setUpdateModalOpen);
  const markAutoPromptedVersion = useAppStore((s) => s.markAutoPromptedVersion);
  const addAuthPrompt = useAppStore((s) => s.addAuthPrompt);
  const addFileOffer = useAppStore((s) => s.addFileOffer);
  const upsertTransfer = useAppStore((s) => s.upsertTransfer);
  const pushToast = useAppStore((s) => s.pushToast);
  const setTab = useAppStore((s) => s.setTab);

  useEffect(() => {
    void loadBootstrap();
    void refreshDevices();
    void refreshUpdateState();

    // Only poll LAN peers / dedicated channel status when user is actively viewing those pages.
    const timer = setInterval(() => {
      const st = useAppStore.getState();
      const sessionRunning =
        st.session?.state === "active" ||
        st.session?.state === "degraded" ||
        st.session?.state === "reconnecting";
      if (st.tab === "devices" && !sessionRunning) {
        void refreshDevices();
      }
      if (st.tab === "settings" && st.dedicatedChannel?.enabled) {
        void refreshDedicatedChannelStatus();
      }
    }, 3000);

    const unlistenTelemetry = listen<TelemetrySnapshot>("telemetry:snapshot", (ev) => {
      setTelemetry(ev.payload);
    });

    const unlistenSnapshot = listen<SessionSnapshot>("session:snapshot", (ev) => {
      setSession(ev.payload);
    });

    const unlistenDedicatedChannel = listen<DedicatedChannelStatus>(
      "dedicated-channel:status",
      (ev) => {
        setDedicatedChannel(ev.payload);
      }
    );

    const unlistenUpdater = listen<UpdateStateSnapshot>("updater:state", (ev) => {
      const payload = ev.payload;
      setUpdateState(payload);
      if (
        payload.phase === "available" &&
        payload.available &&
        !payload.is_auto_prompt_suppressed &&
        useAppStore.getState().autoPromptedVersion !== payload.available.version
      ) {
        markAutoPromptedVersion(payload.available.version);
        setUpdateModalOpen(true);
      }
    });

    const unlistenEvents = listen<SessionEventPayload>("session:event", (ev) => {
      const data = ev.payload;
      switch (data.type) {
        case "node_started":
          void loadBootstrap();
          break;
        case "session_state_changed": {
          const prevState = useAppStore.getState().session?.state;
          void loadBootstrap();
          if (data.state === "active") {
            if (prevState === "reconnecting") {
              pushToast(
                "success",
                `断线自动重连成功！远程画面与键鼠操控已无缝恢复 (Epoch #${data.session_epoch})`
              );
              if (data.role === "controller") {
                setTimeout(() => {
                  void api.focusNativeViewport().catch(() => {});
                }, 220);
              }
            } else if (prevState === "degraded") {
              pushToast("success", "链路已恢复健康，已退出弱网降级保护模式");
            } else {
              pushToast(
                "success",
                `会话已激活 (${data.role === "host" ? "被控端" : "控制端"}) · Epoch ${data.session_epoch}`
              );
              setTab("session");
              if (data.role === "controller") {
                setTimeout(() => {
                  void api.focusNativeViewport().catch(() => {});
                }, 260);
              }
            }
          } else if (data.state === "degraded") {
            pushToast(
              "warn",
              "检测到带宽受限或丢包升高，已进入弱网降级保护模式（优先保障键鼠操控）"
            );
          } else if (data.state === "reconnecting") {
            pushToast(
              "warn",
              "连接闪断，正在自动指数退避重连并尝试无感恢复会话（原生视窗保持存活）..."
            );
          } else if (data.state === "closed") {
            if (prevState === "reconnecting") {
              pushToast("error", "自动重连窗口超时或对端已关闭，会话已安全断开并释放所有输入");
            } else {
              pushToast("info", "远程会话已安全断开");
            }
          }
          break;
        }
        case "auth_prompt_requested":
          addAuthPrompt(data);
          break;
        case "audio_notice":
          pushToast(data.available ? "info" : "warn", data.message);
          break;
        case "file_offer_received":
          addFileOffer(data);
          pushToast("info", `收到文件传输请求：${data.file_name}`);
          setTab("files");
          break;
        case "file_transfer_updated":
          upsertTransfer(data);
          break;
        case "emergency_stopped":
          pushToast("error", `紧急停止已执行：${data.reason}`);
          void loadBootstrap();
          break;
        case "notice":
          pushToast(
            data.level === "error" ? "error" : data.level === "warn" ? "warn" : "info",
            data.message
          );
          break;
      }
    });

    return () => {
      clearInterval(timer);
      void unlistenTelemetry.then((u) => u());
      void unlistenSnapshot.then((u) => u());
      void unlistenDedicatedChannel.then((u) => u());
      void unlistenUpdater.then((u) => u());
      void unlistenEvents.then((u) => u());
    };
  }, [
    loadBootstrap,
    refreshDevices,
    refreshUpdateState,
    refreshDedicatedChannelStatus,
    setTelemetry,
    setSession,
    setDedicatedChannel,
    setUpdateState,
    setUpdateModalOpen,
    markAutoPromptedVersion,
    addAuthPrompt,
    addFileOffer,
    upsertTransfer,
    pushToast,
    setTab,
  ]);
}
