# RemoteDesktop 安全设计说明

## 1. 核心安全目标

本客户端所有网络与权限控制设计遵循零信任与最小权限原则：
1. **传输密码学身份认证**：使用 `iroh` 为每台设备生成独立 Ed25519 私钥，节点身份为公钥对应的 64 位十六进制 `EndpointId`。每次建连完成 TLS 1.3 / QUIC 握手后直接核验 `Connection::remote_id()`。
2. **禁用业务级 0-RTT**：杜绝早期重放攻击面，所有 `ClientHello` / `AuthRequest` 与媒体通道均须在完整握手建连后执行。
3. **V1.0 无人值守默认强制关闭**：
   - `AppConfig.security.unattended_access` 默认为 `false`；
   - `EffectivePolicy.unattended_allowed` 强制钳位为 `false`；
   - `RemoteDesktopNode::update_config` 与 `SessionPermissions::clamp_to` 均强制清零 `unattended` 标志位；
   - 入站请求即使携带凭证，也支持前端弹窗人工二次授权与逐项权限复选裁剪。

## 2. 密钥与凭据保护

- **设备 Ed25519 私钥**：在 Windows 平台上通过 `rd-security::keystore` 调用 Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`) 绑定当前系统用户凭证后加密落盘；支持用户在安全中心页主动重置身份密钥并作废既有信任配对。
- **连接口令散列**：主机连接密码采用 `argon2`（Argon2id）加随机盐哈希存储，不在本地配置文件、SQLite 明文表或内存快照中以明文保留。
- **一次性连接邀请**：包含 `version=1`、`endpoint_id`、候选直连/中继地址、`invite_id`、高熵 `invite_token` 与过期倒计时；Host 侧通过内存态 `InviteManager` 记录兑换状态，严格防重放并在兑换后立即标记作废。
- **快速会话恢复（30 秒窗口）**：连接意外闪断后可通过持有时效性 HMAC 摘要的 `SessionResume` 令牌在窗口期内平滑恢复，同时严格递增 `session_epoch`，拒绝旧代数滞留控制帧与视频分片。

## 3. 认证前零 OS 副作用与防暴力破解

- 在 `Host` 完成鉴权向两端写入 `Active` 状态之前：
  - **不启动桌面采集器**（DXGI / WGC）；
  - **不激活输入注入器**（`SendInput`）；
  - **不响应任何 `InputEvent` / `ClipboardUpdate` / `FileOffer` / `DisplaySwitch`**。
- 若未认证通道提前发送操作帧，前置状态校验立即拦截该帧，关闭会话并在 SQLite `security_audit` 表中记录 `unauthenticated_action_rejected`。
- 连续密码或邀请鉴权错误触发 `AuthRateLimiter` 指数退避限流，阻止字典猜测与暴力枚举。

## 4. 粒度权限矩阵与实时撤销

支持 9 项独立会话权限开关（第 10 项 `unattended` V1.0 强制禁用）：
- `view_desktop`、`control_mouse`、`control_keyboard`、`receive_audio`
- `clipboard_read`、`clipboard_write`
- `file_upload`、`file_download`
- `switch_display`

被控端支持在会话进行中实时下发裁剪后的权限集，或点击全局侧边栏/控制台的 **“紧急停止”**：
- 任何**权限撤销、主动断开、连接异常掉落、超时重连失败，或控制端原生视窗失焦 (`WM_KILLFOCUS`)** 时：
  - 被控端立即执行 `InputInjector::release_all_inputs()` 强制释放所有追踪中的按下键位、修饰键及鼠标按键；
  - 停止相关采集、音频与文件传输引擎，回收会话资源。

## 5. 网络隔离策略矩阵（`EffectivePolicy`）

| 网络模式 (`network.mode`) | 局域网 mDNS | 官方 DNS/Pkarr 发现 | 官方公共 Relay | 私有自建 Relay | 端口映射 (UPnP/NAT-PMP) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| `auto`（默认） | 按配置 | 按配置 | 按配置 | 按配置（须启用且 URL 非空） | 允许 |
| `lan_only` | 按配置 | **强制禁用** | **强制禁用** | **强制禁用** | **强制禁用** |
| `private` | 按配置 | **强制禁用** | **强制禁用** | 仅允许已配置私有 Relay | 允许 |
| `direct_only` | 按配置 | 按配置 | **强制禁用** | **强制禁用** | 允许 |

## 6. 诊断导出脱敏与沙箱约束

- **脱敏诊断导出**（`rd-telemetry::export_sanitized_diagnostics`）：自动过滤一切私钥材料、密码散列、邀请 Token、授权请求原文与系统绝对用户目录路径，仅保留安全配置摘要、网络绑定统计与性能时序指标。
- **文件传输沙箱**（`rd-file-transfer::sandbox`）：校验文件名安全（拦截路径穿越 `..`、盘符冒号、控制字符及 Windows 保留设备名 `CON`/`NUL`/`PRN` 等），并检测目标路径重解析点/符号链接，临时写入 `.rdpart` 文件并在完成后实施全量 `BLAKE3` 一致性核验。
