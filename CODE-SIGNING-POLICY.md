# Code Signing & Privacy Policy / 代码签名与隐私策略

## English

### Project Purpose & Non-Invasive Design
**MangoDPS (芒果DPS)** is an AGPL-3.0-licensed, open-source, read-only desktop DPS / local rDPS overlay for *Blue Protocol: Star Resonance* (*星痕共鸣*).

- It captures **only local network traffic** passively via **Npcap** (`wpcap.dll`).
- It **never** reads or writes game memory, injects DLLs, hooks DirectX/graphics APIs, modifies game files, or bypasses any anti-cheat or security control.
- It calculates rDPS for the **Soul Musician · Concerto** spec (*灵魂乐手·协奏流*). Starting in v1.1.0, an optional decentralized peer-to-peer sync (via `iroh`, toggleable in settings) exchanges only anonymized per-`(provider, target)` rD deltas between consenting party members in the same scene; private stat panels are never transmitted.

### Privacy Policy
MangoDPS collects **no centralized data**:

- **Zero telemetry**: no usage analytics, crash reports, or heartbeat requests are sent to any developer-controlled server.
- **Zero data collection**: no accounts, emails, credentials, or personal identifiers are collected or stored externally.
- **Optional P2P sync**: when enabled (default on, can be disabled in the UI), MangoDPS connects directly via `iroh` (using N0 public relays as fallback when NAT traversal requires it) using a scene-scoped derived key to exchange only anonymized concerto rD delta numbers.
- **Local storage only**: UI preferences (window size, position, opacity, auto-reset timeout) and local combat history stay solely on the user's machine.

### Team Roles
- **Project Maintainer / Committer / Reviewer / Approver**: [`Rachel-Pollux`](https://github.com/Rachel-Pollux)

All release binaries submitted for code signing must be manually approved by the repository maintainer.

### Build & Code Signing Policy
- All artifacts intended for signing are built **exclusively** on public **GitHub-hosted Windows runners** via [`.github/workflows/build.yml`](.github/workflows/build.yml) from tagged commits or `main` in this repository.
- Artifacts are uploaded via `actions/upload-artifact` (`MangoDPS-unsigned-windows-x64`) before any signing step so builds remain publicly auditable and reproducible.
- **Current status**: We plan to apply for free open-source Windows code signing through **SignPath Foundation** / **SignPath.io**. Code signing is **not yet approved or active**; once approved and enabled, this repository will update `README.md` with the official SignPath Foundation attribution and enable automated CI signing.

---

## 简体中文

### 项目定位与无侵入设计
**芒果DPS (MangoDPS)** 是一款基于 AGPL-3.0 协议开源的《星痕共鸣》纯被动抓包 DPS / 本机协奏流 rDPS 透明桌面悬浮窗。

- 仅通过 **Npcap**（`wpcap.dll`）只读旁路捕获**本地网络流量**；
- **绝不**读取或修改游戏内存、注入 DLL、Hook 显卡/图形接口、修改游戏文件，亦不绕过任何反作弊或安全机制；
- rDPS 仅支持 **灵魂乐手·协奏流**；自 v1.1.0 起支持可选的去中心化 P2P 协奏同步（基于 `iroh`，可在界面中一键关闭），仅在同场景队友之间交换脱敏的 rD 增量数值，绝不传输属性面板。

### 隐私策略
芒果DPS **不做任何中心化数据收集**：

- **零遥测**：不向任何开发者服务器发送使用统计、崩溃报告或联网心跳；
- **零数据收集**：不收集、不上传任何账号、邮箱、凭证或个人身份信息；
- **可选 P2P 同步**：默认开启（可在界面一键关闭），仅通过 `iroh`（必要时经 N0 公共中继协助打洞）使用场景级派生标识点对点交换脱敏的协奏 rD 增量数值；
- **仅本地存储**：界面设置（窗口大小、位置、透明度、脱战重置时间）与战斗历史仅保存在用户本地电脑。

### 团队角色
- **项目维护者 / 提交者 / 审核者 / 签发批准者**：[`Rachel-Pollux`](https://github.com/Rachel-Pollux)

所有待签名的发布产物均须由仓库维护者人工确认批准。

### 构建与代码签名策略
- 所有待签名产物均**仅通过**本仓库的 [`.github/workflows/build.yml`](.github/workflows/build.yml) 在公开的 **GitHub 官方托管 Windows Runner** 上构建生成；
- 构建产物先通过 `actions/upload-artifact`（`MangoDPS-unsigned-windows-x64`）上传，保证构建流程公开可审计、可复现；
- **当前状态**：计划申请 **SignPath Foundation** / **SignPath.io** 提供的免费开源代码签名通道。**目前尚未获批或启用签名**；待获批启用后，将在 `README.md` 中补充官方署名声明并接入自动签名。
