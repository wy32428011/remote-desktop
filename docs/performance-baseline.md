# RemoteDesktop 性能目标与实机基准记录

> **声明**：本文档严格区分**「架构设计目标」**（设计阶段预期指标）与**「本机实测基线」**（基于可复现 Release 基准程序在本机硬件上测得的实际输出数据）。所有测量命令均可直接复现，不篡改、不推算未测场景指标。

---

## 一、架构设计目标（Design Targets）

| 指标维度 | 设计目标说明 |
| :--- | :--- |
| 1080p60 GPU 编码耗时 | 目标 `< 6 ms`（P95 `< 8 ms`），优先使用 DXGI GPU 纹理直通 Media Foundation MFT，避免原始帧 CPU 回读 |
| 1080p60 GPU 解码与渲染 | 目标 D3D11VA 硬解 `< 4 ms` + HLSL BT.709/CAS 单 Pass 渲染 `< 2 ms` |
| 4K60 硬件编解码吞吐 | 目标硬件 MFT 能够维持 `>= 60 FPS` 实时编解码能力 |
| 本地直连端到端管线延迟 | 目标 `< 20 ms`（编码 + 本机 QUIC 直连 + D3D11VA 解码 + 渲染同步），实际物理端到端还需叠加采集与显示器刷新周期 |
| 媒体拥塞与文件隔离 | 文件传输服从 `TransferRateLimiter` 动态让路，保障键鼠操作与实时视频通道可用 |

---

## 二、可复现测试环境与编译口径

- **操作系统**：`Microsoft Windows 11 专业版 10.0.26200 (26200)`
- **处理器**：`Intel(R) Core(TM) i9-9980XE CPU @ 3.00GHz`
- **系统 DXGI 显卡适配器清单**：
  - `GPU[0]`：`NVIDIA GeForce RTX 2070 SUPER (7.8 GB VRAM)`（`D3D11CreateDevice(None, ...)` 默认主适配器，下列编码/解码/渲染/端到端基准实际运行于此 GPU）
  - `GPU[1]..GPU[3]`：`NVIDIA GeForce RTX 4060 Ti (15.7 GB VRAM)`
- **工具链版本**：`rustc 1.99.1 (58cf8f9c3 2026-10-13)`、`node v22.16.0`、`pnpm 10.34.9`
- **构建配置**：Workspace `[profile.release]`（`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `strip = true`）；桌面端 Release 产物 `target/release/rd-desktop.exe` 体积为 `29,397,504` 字节。

---

## 三、本机实测基线数据（Measured Baseline — `--release`）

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

## 四、测试边界与已知限制说明

1. 当前仓库内自动化测试与基准已完整验证 **P2P Direct（`LanOnly` / 回环直连）** 与 **无 Datagram 回退到 QUIC 短流**（`integration_direct_e2e::relay_policy_and_stream_fallback_path`）。
2. 公网穿透跨 NAT 与真实私有 `iroh-relay` 容器转发链路已在部署模板与策略矩阵中支持，但受限于单机本地环境，未在本机执行跨公网 NAT / 云端中继节点的广域网 RTT 实测。
