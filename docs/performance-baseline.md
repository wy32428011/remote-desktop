# RemoteDesktop 性能目标与实机基准记录

> **声明**：本文档严格区分**「架构设计目标与弱网验收标准」**（设计阶段预期指标及待跨网/限速实测验收口径）与**「本机实测基线」**（基于可复现 Release 基准程序在本机硬件上测得的实际输出数据）。所有测量命令均可直接复现，绝不篡改或推算未测场景指标。

---

## 一、架构设计目标（Design Targets）

| 指标维度 | 设计目标说明 |
| :--- | :--- |
| 1080p60 GPU 编码耗时 | 目标 `< 6 ms`（P95 `< 8 ms`），优先使用 DXGI GPU 纹理直通 Media Foundation MFT，避免原始帧 CPU 回读 |
| 1080p60 GPU 解码与渲染 | 目标 D3D11VA 硬解 `< 4 ms` + HLSL BT.709/CAS 单 Pass 渲染 `< 2 ms` |
| 4K60 硬件编解码吞吐 | 目标硬件 MFT 能够维持 `>= 60 FPS` 实时编解码能力 |
| 本地直连端到端管线延迟 | 目标 `< 20 ms`（编码 + 本机 QUIC 直连 + D3D11VA 解码 + 渲染同步），实际物理端到端还需叠加采集与显示器刷新周期 |
| 媒体拥塞与文件隔离 | QUIC 流优先级隔离（键鼠 `+100` > 控制 `+80` > 指针回退 `+40` > 视频 `0`/IDR `+10` > 剪贴板 `-50` > 文件 `-100`），双向文件传输服从 `TransferRateLimiter` 与实时输入退让，保障键鼠操作及画面可用 |
| 极低带宽远控可用性 | 在 `100 kbps – 1 Mbps`、高丢包（`2% – 10%`）、高 RTT（`100 – 300 ms`）或 Relay 限速下，通过 80 kbps / 5 fps 生存档位、CBR 紧 VBV 码控、禁用 `still_refine`、音频降码/暂停与背景业务暂停，保持键鼠操控可用、不断连、不卡键、画面可持续刷新 |

---

## 二、弱网 / 低带宽验证矩阵与验收标准（Design Targets — 待限速/跨网实测）

> **状态标记**：下表为弱网改造后的**设计目标与自动化/人工限速验收口径**（尚未在跨公网/Clumsy/tc 实机限速环境中采集正式实测数据，不计入第三节「本机实测基线」）。

| 场景编号 | 模拟网络条件（推荐 Clumsy / tc / 私有 Relay） | 业务负载 | 关键验收标准（设计目标） |
| :--- | :--- | :--- | :--- |
| **W1 极窄操控生存** | `150 kbps` 双向限速、`RTT 150 ms`、`2%` 随机丢包 | 持续移动鼠标、点击窗口、连续打字 | 按键/点击端到端送达 P95 `< 350 ms`、0 卡键/丢点击；ABR 在 `<= 3 s` 内收敛至 `<= 160 kbps`（`640x360 @ 5–10 fps`）；音频自动暂停（`audio_paused = true`）、文件预算 `0`、`still_refine` 关闭；连续运行 5 分钟无误断连 |
| **W2 窄带办公** | `300 kbps` 限速、`RTT 100 ms`、`3%` 丢包 | 桌面滚动、编辑器打字、偶尔复制剪贴板 | ABR 稳定在 `220–300 kbps`（`360p10` / `480p12`），无 `+100 kbps` 锯齿振荡；音频降级至 `16 kbps` 单声道 VoIP+DTX；复制 200 KiB 文本不阻塞 `Ping`/`ReceiverReport`/键鼠 |
| **W3 窄带并发大文件上传** | `600 kbps` 限速、`RTT 120 ms`、`5%` 丢包 | 控制端向被控端上传 20 MiB 文件 + 连续键鼠操作 | `QosStatus.remote_file_budget_kbps` 实时抑制控制端上传（键鼠活跃与拥塞期间自动退让/暂停，4 KiB 小块分片）；`KeyboardButton(+100)` 与 `SessionControl(+80)` 不被 `FileTransfer(-100)` 饿死；键鼠延迟增量 `< 80 ms` |
| **W4 Relay 无 Datagram 回退** | 强制 Relay（或 `--no-datagram`）、`500 kbps`、`RTT 180 ms` | 视频流 + 键鼠交互 + 音频 | P 帧走 `VideoShortStreamTracker` 追踪短流，过期 P 帧自动 `reset` 取消；鼠标回退走独立 `ChannelId::PointerMotion(+40)` 不阻塞 `KeyboardButton(+100)`；连接级 `max_idle_timeout >= 30s` 无误超时断线 |
| **W5 突发抖动与路径切换** | `10 Mbps` 直连突降 `200 kbps` / Direct ↔ Relay 切换 / 8s 断流闪断重连 | 持续操作 + 画面刷新 | Direct→Relay 即刻触发 `on_path_changed_at` 与 `flush_stale_frames`；45s 滑动 `min_rtt` 基准不被持续缓冲膨胀拉偏且切路径自动重置；`SessionResume` 重连后保持上次低带宽/音频设置不回弹 60fps/6Mbps；弱网恢复后无 PLI 风暴且不永久退化软解 |

### 可复现本地弱网组件验证命令

```powershell
# 1. 验证 QUIC 流优先级隔离（并发 FileTransfer -100 下测量 SessionControl +80 RTT）与软件限速
cargo run --release -p network-benchmark -- --priority-test --pace-kbps 250

# 2. 验证禁用 Datagram（Relay/短流回退路径）与加长心跳下的连接稳定性
cargo run --release -p network-benchmark -- --no-datagram --heartbeat-ms 5000

# 3. 验证低码率生存档位（360p5@120kbps / 360p10@220kbps / 480p12@350kbps / 540p15@500kbps）CBR 编码输出
cargo run --release -p encoder-benchmark -- --low-bw

# 4. 验证操控优先预设 + 无 Datagram 短流回退的端到端延迟与零参考链丢帧
cargo run --release -p latency-test -- --preset control_first --no-datagram
```

---

## 三、可复现测试环境与编译口径

- **操作系统**：`Microsoft Windows 11 专业版 10.0.26200 (26200)`
- **处理器**：`Intel(R) Core(TM) i9-9980XE CPU @ 3.00GHz`
- **系统 DXGI 显卡适配器清单**：
  - `GPU[0]`：`NVIDIA GeForce RTX 2070 SUPER (7.8 GB VRAM)`（`D3D11CreateDevice(None, ...)` 默认主适配器，下列编码/解码/渲染/端到端基准实际运行于此 GPU）
  - `GPU[1]..GPU[3]`：`NVIDIA GeForce RTX 4060 Ti (15.7 GB VRAM)`
- **工具链版本**：`rustc 1.99.1 (58cf8f9c3 2026-10-13)`、`node v22.16.0`、`pnpm 10.34.9`
- **构建配置**：Workspace `[profile.release]`（`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true`）；桌面端 Release 产物 `target/release/rd-desktop.exe` 体积为 `29,397,504` 字节。

---

## 四、本机实测基线数据（Measured Baseline — `--release`）

### 1. Iroh QUIC 网络通道基准 (`network-benchmark`)

测试命令：`cargo run --release -p network-benchmark`（双 `NetworkEngine` 本地 `LanDirect` 回环直连，`max_datagram_size = 1414 bytes`，绑定套接字数 `2`，中继流量占比 `0.00%`，远端路径 `ip:172.30.192.1:42177`）

| 测试项 | 实测结果 |
| :--- | :--- |
| 应用层 BI-Stream Ping/Pong RTT (200 样本，剔除 20 热身) | `Mean = 0.132 ms` / `P50 = 0.137 ms` / `P95 = 0.176 ms` / `P99 = 0.197 ms` |
| QUIC 可靠流 32 MiB 持续吞吐 | `1218.02 Mbps`（总耗时 `0.220 s`） |
| QUIC Datagram 突发传输 (`1100 B x 1000`) | 发送 `1000/1000`，接收 `1000/1000`（接收率 `100.0%`），发送速率 `999.99 Mbps` |

### 2. GPU 零拷贝视频编码基准 (`encoder-benchmark`)

测试命令：`cargo run --release -p encoder-benchmark`（输入口径：VRAM 内预置动态条纹 BGRA `ID3D11Texture2D` 轮换 -> HLSL BT.709 NV12 -> Media Foundation 硬件编码；剔除前 `15` 热身帧，统计 `120` 帧）

| 分辨率 / 编解码器 | 实际调用 MFT | 硬件加速 | Mean | P50 | P95 | P99 | 实测吞吐 | 平均输出码率 |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `H.264 1920x1080@60` (目标 10 Mbps) | `NVIDIA H.264 Encoder MFT` | `true` | `4.99 ms` | `4.72 ms` | `6.14 ms` | `6.27 ms` | `200.4 FPS` | `2.61 Mbps` |
| `H.264 3840x2160@60` (目标 25 Mbps) | `NVIDIA H.264 Encoder MFT` | `true` | `16.28 ms` | `16.33 ms` | `16.96 ms` | `17.33 ms` | `61.4 FPS` | `9.49 Mbps` |
| `HEVC 1920x1080@60` (目标 10 Mbps) | `NVIDIA HEVC Encoder MFT` | `true` | `4.61 ms` | `4.70 ms` | `4.91 ms` | `5.01 ms` | `216.9 FPS` | `6.82 Mbps` |
| `HEVC 3840x2160@60` (目标 25 Mbps) | `NVIDIA HEVC Encoder MFT` | `true` | `13.05 ms` | `13.14 ms` | `13.72 ms` | `13.83 ms` | `76.6 FPS` | `24.11 Mbps` |

### 3. D3D11VA 硬解与 HLSL BT.709+CAS GPU 渲染基准 (`decoder-benchmark`)

测试命令：`cargo run --release -p decoder-benchmark`（口径：D3D11VA 硬解为 VRAM NV12 纹理 -> 零拷贝 SRV 绑定单 Pass HLSL BT.709+CAS 着色器离屏渲染 + `D3D11_QUERY_EVENT` 同步测量 GPU 完成耗时；剔除前 `15` 热身帧，统计 `120` 帧）

| 分辨率 / 编解码器 | 实际调用解码器 | D3D11VA / ZeroCopy | 解码耗时 (Mean / P50 / P95 / P99) | GPU 渲染耗时 (Mean / P50 / P95) | 总吞吐 |
| :--- | :--- | :---: | :--- | :--- | :---: |
| `H.264 1920x1080@60` | `Microsoft H264 Video Decoder MFT (D3D11VA)` | `true` / `100.0%` | `0.20 / 0.19 / 0.25 / 0.29 ms` | `1.22 / 1.19 / 1.33 ms` | `707.7 FPS` |
| `H.264 3840x2160@60` | `Microsoft H264 Video Decoder MFT (D3D11VA)` | `true` / `100.0%` | `0.38 / 0.37 / 0.45 / 0.51 ms` | `15.02 / 15.08 / 15.57 ms` | `64.9 FPS` |
| `HEVC 1920x1080@60` | `HEVCVideoExtension (D3D11VA)` | `true` / `100.0%` | `0.18 / 0.17 / 0.23 / 0.25 ms` | `0.84 / 0.82 / 0.98 ms` | `981.6 FPS` |
| `HEVC 3840x2160@60` | `HEVCVideoExtension (D3D11VA)` | `true` / `100.0%` | `0.43 / 0.42 / 0.57 / 0.64 ms` | `15.08 / 15.04 / 15.83 ms` | `64.5 FPS` |

### 4. 端到端链路与媒体管线分段延迟 (`latency-test`)

测试命令：`cargo run --release -p latency-test`
- **测试口径与边界说明**：Host 端输入已就绪 VRAM BGRA 纹理 -> HLSL BT.709 NV12 -> `NVIDIA H.264 Encoder MFT` -> 混合 TX（IDR 短流 `4` 帧 + P 帧 Datagram `131` 帧，Fallback `0` 帧）-> Iroh QUIC `LanDirect` (`192.168.50.18:32914`, `Relay=0.0%`) -> `VideoRxPipeline` 重组（`135` 帧全部完整、0 丢帧、0 参考链丢帧）-> `Microsoft H264 Video Decoder MFT (D3D11VA)` -> HLSL BT.709+CAS 离屏渲染并经 `D3D11_QUERY_EVENT` 同步等待完成（剔除前 `15` 热身帧，统计 `16..=135` 共 `120` 帧，**不含 DXGI 物理采屏等待及显示器物理扫描时间**）。

| 管线阶段 | Mean | P50 | P95 | P99 |
| :--- | :---: | :---: | :---: | :---: |
| 1. Encode (`HLSL+MFT`) | `5.93 ms` | `5.88 ms` | `6.50 ms` | `6.78 ms` |
| 2. Iroh QUIC + RX 重组 | `0.33 ms` | `0.31 ms` | `0.50 ms` | `0.51 ms` |
| 3. Decode (`D3D11VA`) | `0.28 ms` | `0.27 ms` | `0.36 ms` | `0.48 ms` |
| 4. Render (`BT.709+CAS`, 含 GPU Fence) | `1.61 ms` | `1.58 ms` | `1.74 ms` | `1.81 ms` |
| **端到端总延迟 (E2E)** | **`8.16 ms`** | **`8.12 ms`** | **`8.78 ms`** | **`9.07 ms`** |

- **D3D11VA 零拷贝 GPU 帧占比**：`100.0%`（120/120 有效统计帧均未落盘 CPU 回读）。

---

## 五、测试边界与已知限制说明

1. 当前仓库内自动化测试与基准已完整验证 **P2P Direct（`LanOnly` / 回环直连）**、**QUIC 流优先级与收紧缓冲/保活配置**、**滑动窗口丢包与 `min_rtt` 抗缓冲膨胀**、**ABR 极低带宽收敛（80 kbps / 5 fps）** 以及 **无 Datagram 回退到 QUIC 短流**（`integration_direct_e2e::relay_policy_and_stream_fallback_path`）。
2. 第二节弱网测试矩阵（`W1`–`W5`）中的广域网限速、随机丢包注入与真实跨公网 `iroh-relay` 节点实测数据需在配置 Clumsy / Linux `tc netem` 或云端 Relay 的双机环境中执行采集，待实测完成后方可归档至第四节「实测基线」。
