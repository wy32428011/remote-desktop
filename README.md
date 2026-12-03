# RemoteDesktop

基于 **Rust Cargo Workspace + Iroh QUIC (`1.5.0`) + Windows 原生 GPU 媒体管线 + Tauri 2 (React 19 + TypeScript)** 构建的高性能、安全导向跨平台（Windows 优先）远程桌面客户端。

## 核心架构与特性

- **Iroh + QUIC NAT 穿透与路径调度**：
  - 复用 Iroh `ALPN = remote-desktop/1`，支持局域网 mDNS 发现、IPv4/IPv6 双栈、P2P UDP 打洞直连与官方/私有自建 Relay 自动降级。
  - 支持 `auto` / `lan_only` / `private` / `direct_only` 四种网络隔离模式并受 `EffectivePolicy` 严格约束。
- **全链路 GPU 媒体与原生视窗（零 IPC 视频帧）**：
  - 被控端优先使用 DXGI Desktop Duplication（含 WGC 回退），经过 GPU HLSL BT.709 色彩转换与 Media Foundation 硬件 MFT（H.264 / HEVC / AV1）编码。
  - 混合视频传送：IDR 关键帧走高优先级单向短 QUIC 流；P 帧通过 QUIC Datagram 分片发送，当处于 Relay 路径时自动回退至短流并具备参考链缺口检测与 IDR 恢复能力。
  - 控制端通过独立 Win32 原生窗口（D3D11VA 零拷贝解码 + HLSL BT.709 还原 + FidelityFX CAS 锐化 + Waitable Flip-Discard SwapChain + Raw Input）渲染画面，视频帧全程不经过 WebView2 / JSON / Base64 / Tauri IPC。
- **强安全基线与细粒度会话控制**：
  - 禁用业务级 0-RTT；完成 TLS/QUIC 握手与 `EndpointId` 验证后再行鉴权。
  - 默认关闭无人值守访问，提供一次性高熵连接邀请（含二维码）、Argon2id 连接口令（DPAPI 存储私钥）、9 项实时可撤回权限裁剪与紧急停止机制，并在断连/失焦时自动释放所有远程按键输入（`ReleaseAllInputs`）。
- **多通道辅助能力**：
  - WASAPI + Opus 低延迟系统音频流；
  - 1 MiB 限额 + BLAKE3 防回环剪贴板文本同步；
  - 沙箱路径校验 + SQLite `.rdpart` 断点续传 + BLAKE3 一致性核验 + 服务实时 QoS 限速让路的文件传输。

## 目录结构

```text
├── apps/
│   └── desktop/             # Tauri 2 + React 19 + Tailwind v4 控制端/被控端桌面控制台
├── crates/
│   ├── rd-core/             # 配置模型、策略裁剪、权限模型、错误与能力定义
│   ├── rd-protocol/         # Protobuf v1 协议、帧定界与视频分片重组
│   ├── rd-platform-windows/ # Windows 高精度定时器与 D3D/系统能力适配
│   ├── rd-security/         # Ed25519 + DPAPI、一次性邀请、Argon2id、限流与会话恢复
│   ├── rd-storage/          # SQLite (WAL) 本地持久化
│   ├── rd-telemetry/        # 遥测指标采样与脱敏诊断导出
│   ├── rd-qos/              # 动态拥塞探测与码率/文件限速反馈
│   ├── rd-network/          # Iroh QUIC Endpoint、mDNS 发现、路径监控与有界调度
│   ├── rd-capture/          # DXGI / WGC 多显示器采集后端及合成测试源
│   ├── rd-codec/            # HLSL BT.709 NV12 与 Media Foundation MFT 编码
│   ├── rd-render/           # D3D11VA 硬件解码、SwapChain CAS 渲染与 Win32 Raw Input 视窗
│   ├── rd-input/            # SendInput 注入与多显示器归一化坐标映射
│   ├── rd-media/            # 采集编码线程组、ConfigAckGate、混合发送与参考链接收
│   ├── rd-audio/            # WASAPI 与 Opus 实时音频流及抖动缓冲
│   ├── rd-clipboard/        # 剪贴板监听与 BLAKE3 防回环同步
│   ├── rd-file-transfer/    # 安全文件沙箱传输与断点续传引擎
│   └── rd-session/          # 会话 7 状态 FSM 与 RemoteDesktopNode 协调器
├── tools/
│   ├── network-benchmark/   # Iroh QUIC Direct 流吞吐、Datagram 与 RTT 基准
│   ├── encoder-benchmark/   # GPU VRAM -> HLSL -> MF 硬件编码基准
│   ├── decoder-benchmark/   # D3D11VA 硬解与 BT.709+CAS 渲染基准
│   └── latency-test/        # 端到端分段与总延迟实时分解基准
├── deploy/relay/            # 自建 Iroh Relay Docker Compose 与 config.toml 模板
├── protocols/               # Protobuf v1 协议定义文件
└── docs/                    # 系统架构、协议规范、安全模型与实测性能基线文档
```

## 快速构建与测试

### 环境要求

- Windows 10/11 (x64)，安装支持 D3D11/Media Foundation 的显卡驱动
- Rust 工具链（Workspace MSRV / 已验证 `rustc 1.99.1`）
- Node.js `>= 20` 与 `pnpm >= 9`

### 常用命令

```powershell
# 1. 构建前端控制台资源
pnpm --dir apps/desktop install
pnpm --dir apps/desktop run build

# 2. 运行全量 Workspace 单元测试与跨 crate E2E 集成测试
cargo test --workspace

# 3. 执行代码静态检查
cargo clippy --workspace --all-targets

# 4. 启动开发环境 / 构建 Release 桌面客户端
cargo run -p rd-desktop
cargo build --release -p rd-desktop --features custom-protocol
```

## 性能基准工具运行（Release 模式）

```powershell
cargo run --release -p network-benchmark
cargo run --release -p encoder-benchmark
cargo run --release -p decoder-benchmark
cargo run --release -p latency-test
```

> 以下为 Windows 11 (`Intel Core i9-9980XE` + `NVIDIA GeForce RTX 2070 SUPER` 主适配器 / 另配 `RTX 4060 Ti`) 在 `--release` 模式下实测结果摘要，详细统计口径、各档位 P95/P99 与硬件说明见 [性能目标与实测基线文档](docs/performance-baseline.md)：
> - **Iroh QUIC Direct 通道 (`network-benchmark`)**：BI-Stream Ping/Pong RTT `P50 = 0.137 ms` (`P99 = 0.197 ms`)；QUIC 流 32 MiB 吞吐 `1218.02 Mbps`；Datagram (`1100 B x 1000`) 100.0% 送达 (`999.99 Mbps`)。
> - **GPU 硬件编码 (`encoder-benchmark`)**：H.264 1080p60 `Mean = 4.99 ms` (`200.4 FPS`)，4K60 `Mean = 16.28 ms` (`61.4 FPS`)；HEVC 1080p60 `Mean = 4.61 ms` (`216.9 FPS`)，4K60 `Mean = 13.05 ms` (`76.6 FPS`)。
> - **D3D11VA 解码 + CAS 渲染 (`decoder-benchmark`)**：1080p60 H.264 解码 `0.20 ms` + 渲染 `1.22 ms`（`707.7 FPS`, `100% ZeroCopy`）；HEVC 解码 `0.18 ms` + 渲染 `0.84 ms`（`981.6 FPS`）。
> - **端到端管线 (`latency-test`, 1080p60 H.264 / Iroh `LanDirect`, 120 帧样本)**：编码 -> QUIC 传输重组 -> D3D11VA 解码 -> D3D11 渲染完成 `Mean = 8.16 ms`、`P50 = 8.12 ms`、`P95 = 8.78 ms`、`P99 = 9.07 ms`（`100% ZeroCopy`，不含物理采屏等待与显示器扫描周期）。

## 自建私有 Iroh Relay 部署

项目已在 [deploy/relay/](deploy/relay/) 提供适配 `iroh-relay 1.5.0` 的配置模板（[config.toml](deploy/relay/config.toml) 与 [docker-compose.yml](deploy/relay/docker-compose.yml)）：

```bash
cd deploy/relay
# 编辑 config.toml 中的 hostname / contact 并开放防火墙 TCP 80/443 与 UDP/TCP 7842
docker compose up -d
```

随后可在客户端「系统设置 -> 网络模式」选择 `private` 或 `auto`，填入 `https://<你的域名>` 即可启用自建 Relay。

## 延伸技术文档

- [系统架构设计 (docs/architecture.md)](docs/architecture.md)
- [传输与会话协议规范 (docs/protocol.md)](docs/protocol.md)
- [安全基线与权责边界 (docs/security.md)](docs/security.md)
- [性能目标与实机基线数据 (docs/performance-baseline.md)](docs/performance-baseline.md)
