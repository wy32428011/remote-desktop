# RemoteDesktop 传输与会话协议规范（v1）

## 1. 传输基座与 QUIC 弱网参数

- **传输层**：完全基于 `iroh = "1.5.0"`（底层为 QUIC / `noq-proto`，TLS 1.3 + Ed25519 身份证书绑定 `EndpointId`）。
- **ALPN 标识**：`remote-desktop/1`（常量 `rd_protocol::ALPN`）。
- **协议版本号**：`PROTOCOL_VERSION = 1`。
- **禁用业务 0-RTT**：所有控制与媒体逻辑必须等待 QUIC/TLS 握手及对端 `Connection::remote_id()` 校验完成后才能展开。
- **QUIC 缓冲与保活参数**（定义于 [endpoint.rs](file:///f:/远程桌面/crates/rd-network/src/endpoint.rs)）：
  - **收紧发送缓冲防弱网膨胀**：`datagram_send_buffer_size = 64 KiB`（避免默认 1 MiB 在 200 kbps 链路积压数十秒过期帧并抢占控制流）、`datagram_receive_buffer_size = 256 KiB`、`send_window = 512 KiB`、`stream_receive_window = 512 KiB`、`receive_window = 4 MiB`。
  - **原子 Datagram 准入**：发送多片视频帧前必须校验 `datagram_send_buffer_space() >= total_bytes`，空间不足时整帧原子丢弃，绝不拆散前帧或半帧入队（[datagram.rs](file:///f:/远程桌面/crates/rd-network/src/datagram.rs)）。
  - **高丢包/Relay 容错保活与网络切换自愈**：`heartbeat_interval_ms` 夹逼 `[1000, 10000]`；连接级 `max_idle_timeout = max(30s, 5 * heartbeat)`；路径级 `default_path_keep_alive_interval = min(heartbeat, 3s)`、`default_path_max_idle_timeout = 12s`（与 Iroh 1.5 的 `RELAY_PATH_MAX_IDLE_TIMEOUT = 30s` 协同，加快失效路径切换并防止瞬时拥塞误断连）。`NetworkEngine` 内置 3 秒周期网卡拓扑巡检、双栈通配回退 + 动态反 TUN `AddrFilter`、已验证对端地址缓存（`PeerAddrCache`）辅助拨号与 `ResilientMdnsLookup` 退避自愈；控制端断线后保持原生渲染视窗存活并执行带抖动指数退避自动重连（`SessionResume` 令牌旋转 + `Zeroize` 回退重鉴权）。

## 2. 多路 QUIC 通道分配与流优先级（`ChannelId`）

每条长生命周期单向/双向 QUIC 流与 Datagram 均携带 8 字节大端头部：

- **流头部 `StreamHeader`（8 字节）**：`protocol_version:u16 | channel:u8 | flags:u8 (必须为 0) | session_epoch:u32`
- **Datagram 公共前缀 `DatagramPrefix`（8 字节）**：`version:u8 | channel:u8 | flags:u16 | session_epoch:u32`

`PeerConnection::open_channel_bi` / `open_channel_uni` / `accept_bi_with_header` 在建流与接收双向流时自动调用 `SendStream::set_priority(channel_stream_priority(channel))`（[connection.rs](file:///f:/远程桌面/crates/rd-network/src/connection.rs)），确保高优交互流量在 CWND 紧缺时严格抢占视频、剪贴板与文件传输：

| `ChannelId` | 编号 | QUIC 流优先级 | 承载机制 | 业务用途 |
| :--- | :---: | :---: | :--- | :--- |
| `KeyboardButton` | `1` | **`+100`** | 可靠单向长流（绝不被鼠标移动阻塞） | 键盘按键、鼠标按键按下/抬起、快捷键、Unicode 与 `InputReset` |
| `SessionControl` | `0` | **`+80`** | 双向长流（两端均设 `+80`） | 握手鉴权、`VideoConfig`、会话控制、心跳、`AudioControl`、`QosStatus`、`ReceiverReport` 及文件/剪贴板元数据 |
| `DisplayManagement` | `8` | `+70` | 控制消息（当前复用 `SessionControl`） | 多显示器拓扑变更与切换请求（预留独立流通道优先级） |
| `Telemetry` | `7` | `+60` | 控制消息（当前复用 `SessionControl`） | `ReceiverReport`、`QosStatus` 及链路反馈（预留独立流通道优先级） |
| `PointerMotion` | `2` | **`+40`** | QUIC Datagram 优先 / 独立可靠单向回退流 | 高频归一化鼠标移动；弱网或 Relay 回退走独立 `ChannelId::PointerMotion` 流，与 `KeyboardButton` 解耦消除队头阻塞 |
| `Audio` | `4` | `+20` | QUIC Datagram（Opus VoIP/LowDelay + DTX） | 低延迟实时音频；弱网下支持自动降码（24/16 kbps 单声道）与自动暂停 |
| `Video` | `3` | `0`（IDR **`+10`**） | IDR 追踪单向短流 + P 帧 Datagram（支持追踪短流回退） | 编码视频帧切片与配置上下文交付 |
| `Clipboard` | `5` | **`-50`** | 独立后台任务 + 分块限速单向流 | 受限大小（<= 1 MiB，弱网动态收紧上限与 4–16 KiB 分块限速）剪贴板文本同步 |
| `FileTransfer` | `6` | **`-100`** | 控制协商 + 动态分片（4/16/64 KiB）限速单向流 | 断点续传、BLAKE3 校验，双向服从 ABR 预算与实时输入退让 |

## 3. 控制帧结构与边界校验

在控制流与输入可靠流中传输的消息采用 `ControlFrame` 封装（定义于 [framing.rs](file:///f:/远程桌面/crates/rd-protocol/src/framing.rs)）：

```text
+------------------+------------------+------------------+-------------+---------------+--------------------+
| total_len (u32)  | proto_ver (u16)  | msg_type (u16)   | req_id (u64)| epoch (u32)   | Protobuf Payload   |
|  [16 .. 65536]   |       = 1        |  1001 .. 1901    |  correlation| session_epoch | (total_len - 16 B) |
+------------------+------------------+------------------+-------------+---------------+--------------------+
|<------------ 4B length ------------>|<------------------ 16B fixed header ---------->|<--- bounded alloc ->|
```

接收端执行**前置先验校验（Pre-allocation Header Validation）**：
1. 先读取 `4` 字节 `total_len`，严格限定在 `16..=65536` 字节范围内。
2. 仅读取 `16` 字节固定帧头并调用状态机校验函数，检查协议版本、`MessageType` 枚举合法性、当前 `session_epoch` 是否匹配、以及会话是否已鉴权且具备对应操作权限。
3. 上述检查全部通过后才按精确长度分配载荷缓冲区并执行 Protobuf 解码。

### `MessageType` 消息编号表（共 24 种）

| 分类 | `MessageType` | 编号 | Protobuf 定义 | 关键弱网/控制字段说明 |
| :--- | :--- | :---: | :--- | :--- |
| 握手与鉴权 | `ClientHello` | `1001` | `protocols/session.proto` | 端点身份、角色与编解码能力清单 |
| | `HostHello` | `1002` | `protocols/session.proto` | 显示器拓扑、音频支持、无人值守策略 |
| | `AuthRequest` | `1003` | `protocols/auth.proto` | 邀请/口令/受信任设备/恢复令牌鉴权 |
| | `AuthResult` | `1004` | `protocols/auth.proto` | 授权权限集、`session_epoch`、恢复令牌 |
| 会话生命周期 | `SessionStart` | `1101` | `protocols/session.proto` | 初始视频目标、音频配置、视图模式 |
| | `SessionStop` | `1102` | `protocols/session.proto` | 终止原因、是否撤销恢复令牌 |
| | `SessionResume` | `1103` | `protocols/session.proto` | 断线重连后恢复会话并重放上次生效画质与音频配置 |
| 媒体协商与控制 | `VideoConfig` | `1201` | `protocols/video.proto` | `config_id`、编解码器、宽高/FPS/码率、SPS/PPS/VPS |
| | `VideoConfigAck` | `1202` | `protocols/video.proto` | 确认新 `config_id` 解码器就绪（解除配置栅栏） |
| | `RequestKeyframe` | `1203` | `protocols/video.proto` | 接收端按 RTT 退避节流请求 IDR 恢复 |
| | `SetQuality` | `1204` | `protocols/video.proto` | 目标分辨率/FPS/码率、`adaptive`；弱网扩展：`degradation_policy`（`balanced`/`control_first`/`low_bandwidth`/`clarity`）、`min_bitrate_kbps`（下限 80）、`min_fps`（下限 5） |
| | `AudioControl` | **`1205`** | `protocols/audio.proto` | 动态开关/静音、目标码率（12–64 kbps）、声道（1/2）、`dtx`、`congestion_paused`（区分拥塞自动暂停与用户手动静音） |
| 键鼠输入 | `InputEvent` | `1301` | `protocols/input.proto` | 按键、鼠标按键/滚轮/相对位移/绝对坐标回退、文本与系统快捷键 |
| | `InputReset` | `1302` | `protocols/input.proto` | 切观摩模式/失焦/断连时安全释放全部按住键 |
| 保活测时 | `Ping` | `1401` | `protocols/session.proto` | 应用层往返测时（独立记入 `app_rtt_ms`，不污染 QUIC 底层 RTT 基准） |
| | `Pong` | `1402` | `protocols/session.proto` | 回显 `ping_timestamp_us` 与主机时间戳 |
| 剪贴板 | `ClipboardUpdate` | `1501` | `protocols/session.proto` | 剪贴板元数据与 BLAKE3 摘要（正文走低优先级分块限速 Channel 5） |
| 文件传输 | `FileOffer` | `1601` | `protocols/file.proto` | 文件名、大小、BLAKE3 与续传偏移 |
| | `FileAccept` | `1602` | `protocols/file.proto` | 接收确认与协商续传偏移 |
| 显示器管理 | `DisplayList` | `1701` | `protocols/session.proto` | 显示器列表、当前激活显示器与 `topology_epoch` |
| | `DisplaySwitch` | `1702` | `protocols/session.proto` | 远程切换活动显示器 |
| 遥测与 QoS | `ReceiverReport` | `1801` | `protocols/session.proto` | 接收帧率/渲染帧率/goodput/解码队列；弱网扩展：`window_frame_loss_rate`、`window_packet_loss_rate`、`window_frames_received`、`window_frames_dropped`、`jitter_ms`、`waiting_for_idr`、`stalled_ms` |
| | `QosStatus` | **`1802`** | `protocols/session.proto` | Host→Controller 下发实际生效分辨率/FPS/码率、`degraded`、`low_bandwidth_mode`、`remote_file_budget_kbps`（双向文件上传限速/暂停）、`audio_paused`、`audio_bitrate_kbps`、`clipboard_throttled` |
| 错误通知 | `Error` | `1901` | `protocols/session.proto` | 非致命警告与致命错误码 |

## 4. 视频混合传输、短流追踪与参考链恢复机制

1. **配置确认栅栏（`ConfigAckGate`）**：
   - 当编码器分辨率、编解码器或色彩范围变更触发新 `VideoConfig(config_id)` 时（纯 FPS 或纯码率动态调整不销毁重建编码器），Host 等待匹配 `VideoConfigAck` 才放行该配置的后续 P 帧，避免未确认期间跳过 P 帧造成 `frame_id` 断号。
2. **36 字节视频分片头 `VideoFragmentHeader`**：
   - 字段布局：`version(1B) | channel(1B) | flags(2B) | session_epoch(4B) | frame_id(8B) | capture_timestamp(8B) | config_id(4B) | fragment_index(2B) | fragment_count(2B) | frame_size(4B)`。
   - 标志位：`VIDEO_FLAG_KEYFRAME (1<<0)`、`VIDEO_FLAG_STILL_REFINE (1<<1)`、`VIDEO_FLAG_FULL_RANGE (1<<2)`、`VIDEO_FLAG_HDR (1<<3)`。
3. **双通道发送与 `VideoShortStreamTracker` 取消机制**：
   - **IDR 关键帧**：通过 `send_video_short_stream_tracked` 使用优先级 **`+10`**（高于普通视频 `0`）发送，前置 SPS/PPS/VPS，发送前自动 `reset` 取消全部在途未确认 P 帧短流，并在截止时间内等待对端确认或捕获 `STOP_SENDING` 以驱动 ABR 快速下探；接收端短流读取超时按链路码率动态放宽（`6s..=15s`）避免窄带大 IDR 误中断。
   - **P 帧**：当路径支持 Datagram 且分片数不超过 ABR 动态上限 `max_datagram_frags_per_pframe`（正常 24 片、中低带宽 6 片、弱网/高丢包 `<= 3` 片）且发送缓冲能原子容纳整帧时走 Datagram；否则回退到追踪短流，截止时间动态计算（`max(250ms, 2*rtt + frame_bits/bitrate)`），超时或被新帧覆盖时立即 `SendStream::reset` 停止重传并通知发送端进入 `drop_pframes_until_idr` 止损。
4. **自适应分片重组与参考链恢复**：
   - `VideoReassembler` 支持运行时 `set_max_wait`（默认 120ms，按 `recommended_max_wait(rtt_ms, bitrate_kbps, frame_bytes)` 动态调整至 `120ms..=650ms`，夹逼 `50ms..=2000ms`），杜绝 100–300 kbps 下多分片帧尚未发完即被误超时。
   - 重组总缓冲或活跃帧达上限时优先淘汰最旧**非关键帧**腾空间，保护正在接收的 IDR。
   - 检测到分片过期或 `frame_id` 断号时立即进入 `waiting_for_idr = true` 丢弃依赖已断参考链的 P 帧；期间不再于每个 P 帧上重复触发 PLI，而是统一由定时 `tick()` 按 RTT 指数退避发送 `RequestKeyframe` 防止弱网 PLI 风暴。

## 5. 弱网优雅降级与带宽治理策略（`rd-qos` / `rd-network` / `rd-telemetry`）

- **精准链路感知**：
  - `PathWatcherHandle` 仅统计当前选中路径的 2 秒滑动窗口增量丢包率 `(Δlost - Δlost_plpmtud) / (Δsent - Δsent_plpmtud)`、发送速率 `tx_kbps`、`congestion_events_delta`、`cwnd_bytes` 及拥塞校准的 `bandwidth_estimate_kbps`（[metrics.rs](file:///f:/远程桌面/crates/rd-network/src/metrics.rs)）。
  - `TelemetryHub` 维护 45 秒滑动窗口 `min_rtt` 作为 `rtt_baseline_ms`（路径切换时自动重置），并与控制流 `app_rtt_ms` 隔离，避免持续缓冲膨胀拉高基线导致拥塞检测失效（[metrics.rs](file:///f:/远程桌面/crates/rd-telemetry/src/metrics.rs)）。
- **低带宽生存档位与快速收敛**：
  - 全链路下限降至 **`80 kbps` / `5 fps`**，前端新增 `640x360@5fps (80–160 kbps)`、`640x360@10fps (150–300 kbps)`、`854x480@12fps (250–450 kbps)` 生存档位；用户自定义覆盖（含 4K）同样支持逐级下探至 `640x360@5fps`。
  - 拥塞时融合 `goodput_kbps` 与 `bandwidth_estimate_kbps` 单步快速收敛；低码率（`< 2500 kbps`）或弱网/Relay 下强制关闭 `still_refine`；恢复期按小步长（低码率 `+25 kbps` / `+10%`）防振荡，并取消文件预算 `512 kbps` 反向下限。
- **非核心业务自动让路**：
  - **音频**：`< 900 kbps` 降至 24 kbps 单声道 VoIP+DTX，`< 450 kbps` 降至 16 kbps 单声道 VoIP+DTX，`< 200 kbps`（或操控优先策略 `< 300 kbps`）自动暂停音频（`audio_paused = true`），且与用户手动静音状态独立。
  - **文件与剪贴板**：拥塞或 `< 500 kbps` 时 `file_transfer_budget_kbps = 0`（即使 `adaptive_bitrate = false` 锁画质仍执行背景让路），通过 `QosStatus` 双向同步至控制端限制上传，并结合 `4/16/64 KiB` 动态分块与实时输入活跃退让保障键鼠响应。
