# RemoteDesktop 传输与会话协议规范（v1）

## 1. 传输基座与 ALPN

- **传输层**：完全基于 `iroh = "1.5.0"`（底层为 QUIC，TLS 1.3 + Ed25519 身份证书绑定 `EndpointId`）。
- **ALPN 标识**：`remote-desktop/1`（常量 `rd_protocol::ALPN`）。
- **协议版本号**：`PROTOCOL_VERSION = 1`。
- **禁用业务 0-RTT**：所有控制与媒体逻辑必须等待 QUIC/TLS 握手及对端 `Connection::remote_id()` 校验完成后才能展开。

## 2. 多路 QUIC 通道分配（`ChannelId`）

每条长生命周期单向/双向 QUIC 流与 Datagram 均携带 8 字节大端头部：

- **流头部 `StreamHeader`（8 字节）**：`protocol_version:u16 | channel:u8 | flags:u8 (必须为 0) | session_epoch:u32`
- **Datagram 公共前缀 `DatagramPrefix`（8 字节）**：`version:u8 | channel:u8 | flags:u16 | session_epoch:u32`

| `ChannelId` | 编号 | 承载机制 | 业务用途 |
| :--- | :---: | :--- | :--- |
| `SessionControl` | `0` | 双向长流 | 握手鉴权、`VideoConfig`、会话控制、心跳与文件元数据信令 |
| `KeyboardButton` | `1` | 双向/单向流（可靠） | 键盘按键与鼠标按下/抬起事件，确保按键释放不丢失 |
| `PointerMotion` | `2` | QUIC Datagram（优先）/ 流回退 | 高频相对或归一化坐标鼠标移动 |
| `Video` | `3` | IDR 单向短流 + P 帧 Datagram（支持短流回退） | 编码视频帧切片与配置上下文交付 |
| `Audio` | `4` | QUIC Datagram | Opus 低延迟音频包 |
| `Clipboard` | `5` | 双向控制元数据 + 单向大数据流 | 受限大小（<= 1 MiB）剪贴板文本同步 |
| `FileTransfer` | `6` | 控制协商 + 专用单向数据流 | 64 KiB 分块文件传输、断点偏移恢复与 BLAKE3 校验 |
| `Telemetry` | `7` | 控制/指标通道 | `ReceiverReport` 及链路反馈 |
| `DisplayManagement` | `8` | 控制/事件通道 | 多显示器拓扑变更与切换请求 |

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

### `MessageType` 消息编号表（共 22 种）

| 分类 | `MessageType` | 编号 | Protobuf 定义 |
| :--- | :--- | :---: | :--- |
| 握手与鉴权 | `ClientHello` | `1001` | `protocols/auth.proto` |
| | `HostHello` | `1002` | `protocols/auth.proto` |
| | `AuthRequest` | `1003` | `protocols/auth.proto` |
| | `AuthResult` | `1004` | `protocols/auth.proto` |
| 会话生命周期 | `SessionStart` | `1101` | `protocols/session.proto` |
| | `SessionStop` | `1102` | `protocols/session.proto` |
| | `SessionResume` | `1103` | `protocols/session.proto` |
| 视频媒体协商 | `VideoConfig` | `1201` | `protocols/video.proto` |
| | `VideoConfigAck` | `1202` | `protocols/video.proto` |
| | `RequestKeyframe` | `1203` | `protocols/video.proto` |
| | `SetQuality` | `1204` | `protocols/video.proto` |
| 键鼠输入 | `InputEvent` | `1301` | `protocols/input.proto` |
| | `InputReset` | `1302` | `protocols/input.proto` |
| 保活测时 | `Ping` | `1401` | `protocols/session.proto` |
| | `Pong` | `1402` | `protocols/session.proto` |
| 剪贴板 | `ClipboardUpdate` | `1501` | `protocols/session.proto` |
| 文件传输 | `FileOffer` | `1601` | `protocols/file.proto` |
| | `FileAccept` | `1602` | `protocols/file.proto` |
| 显示器管理 | `DisplayList` | `1701` | `protocols/session.proto` |
| | `DisplaySwitch` | `1702` | `protocols/session.proto` |
| 遥测与错误 | `ReceiverReport` | `1801` | `protocols/session.proto` |
| | `Error` | `1901` | `protocols/session.proto` |

## 4. 视频混合传输与参考链恢复机制

1. **配置确认栅栏（`ConfigAckGate`）**：
   - 当分辨率、帧率或编码器变更触发新 `VideoConfig(config_id)` 时，Host 仅允许发送携带 `VIDEO_FLAG_KEYFRAME` 的关键帧，直到收到匹配 `config_id` 且 `accepted = true` 的 `VideoConfigAck` 后才放行 P 帧。
2. **36 字节视频分片头 `VideoFragmentHeader`**：
   - 字段布局：`version(1B) | channel(1B) | flags(2B) | session_epoch(4B) | frame_id(8B) | capture_timestamp(8B) | config_id(4B) | fragment_index(2B) | fragment_count(2B) | frame_size(4B)`。
   - 支持标志位：`VIDEO_FLAG_KEYFRAME (1<<0)`、`VIDEO_FLAG_STILL_REFINE (1<<1)`、`VIDEO_FLAG_FULL_RANGE (1<<2)`、`VIDEO_FLAG_HDR (1<<3)`。
3. **双通道发送策略**：
   - **IDR 关键帧**：绑定 250ms 截止超时通过独立单向短 QUIC 流发送（前置 SPS/PPS/VPS 参数集）。
   - **P 帧**：当连接协商有效 `max_datagram_size` 时分片为不大于路径 MTU 的 QUIC Datagram 发送；当 Relay 路径或配置禁用了 Datagram（`max_datagram_size == None`）时，自动通过紧截止时间（65ms）单向短流回退传输。
4. **Controller 接收端参考链恢复**（`rd-media::rx::VideoRxPipeline`）：
   - 自动丢弃过期 `session_epoch` 与未配置的数据包。
   - 若检测到某帧分片不完整过期或 `frame_id` 出现跳号中断，立即丢弃后续依赖该预测参考链的 P 帧并进入等待状态，以受冷却节流控制的方式向 Host 发送 `RequestKeyframe`。
   - 仅当新的完整 IDR 关键帧抵达后重新解锁解码管线，避免产生大面积花屏拖影。
