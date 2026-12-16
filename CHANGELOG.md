# Changelog

本文件记录 RemoteDesktop 的版本发布历史与每次更新内容（由 GitHub Actions 自动维护）。

## [v1.0.8] - 2026-12-16

#### ✨ 新功能
- feat: add built-in dedicated channel with embedded iroh-relay and verified cloudflared download ([`3361c7b`](https://github.com/wy32428011/remote-desktop/commit/3361c7b45fcfec5a758698b657762dbc3ac3a6ab)) — Antigravity

**完整变更对比**: https://github.com/wy32428011/remote-desktop/compare/v1.0.7...v1.0.8

## [v1.0.7] - 2026-12-13

#### ✨ 新功能
- feat: release v1.0.7 with unattended host mode, seamless reconnect, and network stability ([`9e8acc9`](https://github.com/wy32428011/remote-desktop/commit/9e8acc9aa5a867e96c807d85053a9ff9ca399893)) — wangyun
- feat(integration): wire reconnect NIC health check, preserve pre-click cursor order and update unattended docs ([`6dd77d3`](https://github.com/wy32428011/remote-desktop/commit/6dd77d3f13997ad75c5b3326b85da7f14014c7be)) — wangyun
- feat(unattended,platform,desktop): add headless rust host mode, power awake guard, autostart and background驻留 ([`0f151fa`](https://github.com/wy32428011/remote-desktop/commit/0f151fa6b6941c10d0ed533c996c2419fea0f942)) — wangyun

#### ♻️ 重构与改进
- refactor(session,security): implement seamless auto-reconnect, zombie preemption and unattended auth hardening ([`7a0828b`](https://github.com/wy32428011/remote-desktop/commit/7a0828bea4d4b369e87ff4406228d561a697bbfa)) — wangyun
- refactor(network,qos): harden iroh endpoint binding, dial resilience and path recovery ([`b4b6379`](https://github.com/wy32428011/remote-desktop/commit/b4b6379290207bd13e8ad82c820493d5c49d03d0)) — wangyun
- refactor(media,input,capture,render): harden remote control accuracy, desktop switch recovery and IDR guarantee ([`b3afd87`](https://github.com/wy32428011/remote-desktop/commit/b3afd87cf2e256c330650386519eab1317b1d1c7)) — wangyun

**完整变更对比**: https://github.com/wy32428011/remote-desktop/compare/v1.0.6...v1.0.7

## [v1.0.6] - 2026-12-04

#### ✨ 新功能
- feat: add weak-network QoS degradation, dual-track input queue, and low-bandwidth media governance (v1.0.6) ([`d17be72`](https://github.com/wy32428011/remote-desktop/commit/d17be725d72bff89a565c73f65941e7141870ae7)) — wangyun

**完整变更对比**: https://github.com/wy32428011/remote-desktop/compare/v1.0.5...v1.0.6

## [v1.0.5] - 2026-12-03

#### ✨ 新功能
- feat: add 5-platform release pipeline and Windows SYSTEM service capture/input support (v1.0.5) ([`b72fae2`](https://github.com/wy32428011/remote-desktop/commit/b72fae2721dcbbe2d641c3fb8e988eb0299859b8)) — wangyun

#### 🔧 构建与工程
- ci: split 4 independent platform build branches with incremental release updates ([`123cd1a`](https://github.com/wy32428011/remote-desktop/commit/123cd1a26f7406377d5c3ac94c5e6ffdf073144a)) — wangyun

**完整变更对比**: https://github.com/wy32428011/remote-desktop/compare/v1.0.4...v1.0.5

## [v1.0.4] - 2026-12-03

#### ✨ 新功能
- feat: add dynamic video quality controls and opt-in unattended access (v1.0.4) ([`aa8df78`](https://github.com/wy32428011/remote-desktop/commit/aa8df78246d1df6cb726dbfa3d187ec951601cd7)) — wangyun

**完整变更对比**: https://github.com/wy32428011/remote-desktop/compare/v1.0.3...v1.0.4

## [v1.0.3] - 2026-12-03

#### 🐛 问题修复
- fix(input): grant DESKTOP_JOURNALPLAYBACK on input desktop and clarify elevated SendInput errors (v1.0.3) ([`1e25ec6`](https://github.com/wy32428011/remote-desktop/commit/1e25ec62d9291c3614384089c355320d5cd114d3)) — wangyun

**完整变更对比**: https://github.com/wy32428011/remote-desktop/compare/v1.0.2...v1.0.3

## [v1.0.2] - 2026-12-03

#### ✨ 新功能
- feat: add GitHub auto-updater and improve network, input, and rendering stability (v1.0.2) ([`870ab4a`](https://github.com/wy32428011/remote-desktop/commit/870ab4ac2fa4d7a21e812d70dd1c95ee5158b703)) — wangyun

**完整变更对比**: https://github.com/wy32428011/remote-desktop/compare/v1.0.1...v1.0.2

## [v1.0.1] - 2026-12-03

#### ✨ 新功能
- feat: initial RemoteDesktop v1.0.1 with GitHub Actions auto-release ([`c1f46b3`](https://github.com/wy32428011/remote-desktop/commit/c1f46b3bff9d5ff0ef38a139622b10acf99c35d3)) — wangyun

**源码标签**: [`v1.0.1`](https://github.com/wy32428011/remote-desktop/tree/v1.0.1)

