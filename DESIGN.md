# 基于 Iroh + QUIC 的高性能远程桌面系统技术设计方案

**方案版本：V1.0 · Markdown 整理版**  
**整理日期：2026-12-02**  
**项目状态：已基于本方案完成客户端重构并开展实机测试（单机双实例及硬件编解码基线已验证，跨设备公网及长期压测仍以第 18 章口径为准）。**

Windows 优先。产品 V1.0 以 1080p60 的 LAN 硬件编解码链路为验收基线，4K60 为专项研发目标，1440p144 与 4K120 为扩展性能目标。关键验收口径见第 18 章，版本范围见第 19 章。

本方案以开发一款类似 ToDesk、RustDesk、Moonlight 的远程桌面软件为目标，重点解决跨网络连接、低延迟、高帧率、端到端加密以及无独立公网服务器部署的问题。

默认采用 Windows 优先、跨平台预留、客户端自主研发的技术路线，后续可以扩展至 macOS、Linux、Android 和 iOS。

---

## 1. 项目总体规划

### 1.1 项目核心目标

| 项目 | 设计目标 |
|--------|--------|
| 网络通信 | Iroh + QUIC |
| 网络连接 | 优先 P2P 直连，中继回退 |
| 服务端依赖 | 开发阶段无需自建服务器 |
| 默认画质 | 1080P / 60 FPS |
| 高级画质 | 2560 × 1440 / 144 FPS，扩展性能目标 |
| 极限画质 | 3840 × 2160 / 120 FPS，专项验证目标 |
| 编解码 | GPU 硬件加速 |
| 局域网端到端延迟 | 目标 20–40 ms |
| 网络切换 | 自动恢复、动态路径选择 |
| 安全性 | 端到端加密、设备身份认证、访问授权 |
| 部署方式 | Windows 原生安装包及便携版 |
| 系统架构 | 模块化、异步、多线程、低拷贝 |
| 后端服务 | 可选，非基础连接必需 |

### 1.2 核心设计原则

1. **直连优先：** 最大限度减少对公共 Relay 的依赖。
2. **低延迟优先：** 网络拥堵时宁可降低画质，也不积压过期视频帧。
3. **GPU 优先：** 屏幕采集、颜色转换、编码、解码及渲染尽可能在 GPU 上完成。
4. **安全优先：** 未经授权的连接不得获取屏幕、执行键鼠或访问文件。
5. **无中心服务器可运行：** 局域网及具备连接信息的 P2P 场景不依赖自建业务后台。
6. **模块可替换：** 网络、编解码、平台 API 与界面独立，避免后期重构整个系统。
7. **性能可观测：** 所有重要环节都需要具备耗时、吞吐量和队列积压监控。

## 2. 系统总体架构

控制端和被控端使用同一个客户端程序，依据会话角色启用对应的功能模块。

```mermaid
flowchart LR
    HostUI["被控端管理界面"] --> H["Rust 会话 · 授权 · 采集和编码"]
    H <--> HE["被控端 Iroh Endpoint"]
    CE["控制端 Iroh Endpoint"] <--> C["Rust 会话 · 解码和渲染 · 输入"]
    CtrlUI["控制端管理界面"] --> C
    HE <-->|"可达时走 QUIC 直连"| CE
    HE <-->|"端到端加密流量"| R["Iroh Relay"]
    R <-->|"Relay 转发"| CE
    B["可选业务服务 · 设备目录与短码"] -.-> HostUI
    B -.-> CtrlUI
```

## 3. 技术栈选型

- 核心开发语言：Rust + Tokio + Iroh 1.5.0 + QUIC
- 协议序列化：Protobuf + Prost + Bytes
- 桌面外壳与界面：Tauri 2 + React + TypeScript + Vite + Zustand
- Windows 平台与媒体：windows-rs + D3D11 + DXGI / WGC + Media Foundation + WASAPI + Opus (`mousiki`) + SendInput + DPAPI
- 存储与安全：SQLite (WAL) + Argon2id + BLAKE3 + tracing

**禁止通过 Tauri IPC、JSON 或 Base64 在 Rust 与 React 之间逐帧传输视频。** 远程画面由独立原生渲染模块（Win32 HWND + D3D11 SwapChain）负责。

## 4. 关键协议与模块摘要

- **网络模式**：`AUTO`、`LAN_ONLY`、`PRIVATE`、`DIRECT_ONLY`。
- **ALPN**：`b"remote-desktop/1"`，禁用业务 0-RTT。
- **通道 0–8**：SessionControl / KeyboardButton / PointerMotion / Video / Audio / Clipboard / FileTransfer / Telemetry / DisplayManagement。
- **Stream 起始头**：8B 大端 `protocol_version:u16 | channel:u8 | flags:u8 | session_epoch:u32`（V1 `flags=0`）。
- **控制消息**：4B `L` (`16 <= L <= 65536`) + 16B 固定头 + Protobuf payload（`<= 65520 B`），消息编号 `1001..=1901`。
- **视频 Datagram 帧头**：36B 网络字节序。IDR 走独立可靠单向短流（带超时取消），预测帧走 Datagram，不可用时回退单向短流。
- **安全与权限**：五层安全机制、一次性邀请原子消费、短期恢复凭证轮换、V1.0 默认关闭无人值守、断开与失焦自动释放全部输入状态。
- **配置文件**：完整对齐第 16 章 `config.toml` 与第 13 章 SQLite 9 张表。
- **工程结构**：`apps/desktop`、`crates/rd-*`、`protocols/*.proto`、`tools/*`、`tests/*`、`deploy/relay/*`、`docs/*`。
