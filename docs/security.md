# RemoteDesktop 安全设计说明

## 1. 核心安全目标

本客户端所有网络与权限控制设计遵循零信任与最小权限原则：
1. **传输密码学身份认证**：使用 `iroh` 为每台设备生成独立 Ed25519 私钥，节点身份为公钥对应的 64 位十六进制 `EndpointId`。每次建连完成 TLS 1.3 / QUIC 握手后直接核验 `Connection::remote_id()`。
2. **禁用业务级 0-RTT**：杜绝早期重放攻击面，所有 `ClientHello` / `AuthRequest` 与媒体通道均须在完整握手建连后执行。
3. **无人值守默认强制关闭与强鉴权门禁**：
   - `AppConfig.security.unattended_access` 默认为 `false`；
   - 若未设置有效的本机 Argon2id 连接口令（PHC 哈希校验），后端启动与 `update_config` 均严禁开启无人值守，并将 `EffectivePolicy.unattended_allowed` 强制置为 `false`；
   - 当 `unattended_access == false` 且 `require_connection_confirmation == true` 时，一切入站连接（含携带密码的 `"password"` 模式）均必须经过被控端本地人工弹窗审批与逐项权限裁剪，在 `--headless-host` 无头模式下自动拒绝人工弹窗请求防挂起；
   - 仅当被控端显式开启无人值守且已配置有效 Argon2id 口令（以及满足可选的 `unattended_require_trusted_device` 白名单策略）时，才允许通过密码学核验的无人值守连接自动准入。

## 2. 密钥与凭据保护

- **设备 Ed25519 私钥**：在 Windows 平台上通过 `rd-security::keystore` 调用 Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`) 绑定当前系统用户凭证后加密落盘；支持用户在安全中心页主动重置身份密钥并作废既有信任配对。
- **连接口令散列**：主机连接密码限制最大长度（`<= 512 B` 防 Argon2 CPU DoS），采用 `argon2`（Argon2id）加随机盐哈希存储，SQLite `Storage::set_setting` 在底层直接拦截任何明文密码/私钥/令牌键写入。
- **一次性连接邀请**：包含 `version=1`、`endpoint_id`、候选直连/中继地址、`invite_id`、高熵 `invite_token` 与过期倒计时；Host 侧通过内存态 `InviteManager` 记录 BLAKE3 摘要与兑换状态，严格防重放并在兑换或析构时 `Zeroize` 清零。
- **无感会话恢复与 `Zeroize` 回退凭证**：连接意外闪断后优先通过旋转更新的短期 `ResumeToken`（抗第三方伪造探测 DoS）在可配置重连窗口期内平滑恢复并递增 `session_epoch`（`Storage::reserve_epoch_base` 保障跨进程重启代数单调递增）；若 `ResumeToken` 已过期，控制端仅使用 `Zeroizing` 内存保护的无人值守口令或会话内一次性重连口令（单次重鉴权消费后当场 `Zeroize` 擦除，绝不落盘）自动重鉴权恢复。
- **双向心跳看门狗与先鉴权后抢占（防 DoS）**：
  - 被控端通过双向心跳超时看门狗快速摘除断电/静默僵尸会话，当场触发 `ReleaseAllInputs` 逆序释放全部按住的键鼠状态并记录 `zombie_session_reaped`；
  - 当被控端挂载旧会话（含半开假死连接）期间收到新连接请求时，**必须先通过完整的密码学与策略鉴权**（未通过鉴权的恶意连接绝不触碰或挤掉现有合法会话）；鉴权通过后在 `host_takeover_lock` 串行保护下安全抢占旧会话，立即对旧会话执行 `ReleaseAllInputs`、吊销旧 `ResumeToken` 并下发 `SessionStop { revoke_resume: true }` 杜绝乒乓重连。

## 3. 认证前零 OS 副作用与防暴力破解

- 在 `Host` 完成鉴权向两端写入 `Active` 状态之前：
  - **不启动桌面采集器**（DXGI / WGC）；
  - **不激活输入注入器**（`SendInput`）；
  - **不响应任何 `InputEvent` / `ClipboardUpdate` / `FileOffer` / `DisplaySwitch`**。
- 若未认证通道提前发送操作帧，前置状态校验立即拦截该帧，关闭会话并在 SQLite `security_audit` 表中记录 `unauthenticated_action_rejected`。
- 连续密码或邀请鉴权错误触发 `AuthRateLimiter` 指数退避限流，阻止字典猜测与暴力枚举。

## 4. 粒度权限矩阵与实时撤销

支持 9 项独立会话操作权限开关（`unattended` 标志仅在被控端显式开启无人值守且通过口令/受信任设备鉴权时由服务端受控赋予，其余常规会话强制清零）：
- `view_desktop`、`control_mouse`、`control_keyboard`、`receive_audio`
- `clipboard_read`、`clipboard_write`
- `file_upload`、`file_download`
- `switch_display`

被控端支持在会话进行中实时下发裁剪后的权限集，或点击全局侧边栏/系统托盘/控制台的 **“紧急停止”**（无头模式支持 `Ctrl+C` 优雅退出）：
- 任何**权限撤销、主动断开、连接异常掉落、心跳看门狗超时、合法新会话抢占，或控制端原生视窗失焦 (`WM_KILLFOCUS` / `WM_ACTIVATE`)** 时：
  - 被控端立即执行 `InputInjector::release_all_inputs()` 按严格 LIFO 逆序释放所有追踪中的按下键位、扩展扫描码、修饰键及鼠标按键；
  - 停止相关采集、音频与文件传输引擎，释放或同步 `PowerAwakeGuard` 电源状态，回收全部会话资源。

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
