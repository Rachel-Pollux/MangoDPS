<div align="center">
  <img src="src-tauri/icons/128x128.png" width="96" height="96" alt="芒果DPS Logo" />
  <h1>芒果DPS (MangoDPS)</h1>
  <p>《星痕共鸣》纯被动抓包 DPS / 灵魂乐手·协奏流 rDPS 透明桌面悬浮窗</p>
  <p>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-AGPL--3.0-f59e0b.svg" alt="AGPL-3.0 License" /></a>
    <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-60a5fa.svg" alt="Windows" />
    <img src="https://img.shields.io/badge/Stack-Rust%20%2B%20Tauri%202%20%2B%20Vue%203-34d399.svg" alt="Tech Stack" />
  </p>
</div>

## 特性

- **纯被动旁路抓包**：基于 Npcap 只读捕获本地网络包，**不读内存、不注入进程、不修改游戏文件**。
- **本机协奏流 rDPS 拟合**：自动识别本机实时属性面板、协奏 Buff 与主属性实际额外跳变量，按技能元素精准匹配并支持主属性转攻击系数 `k` 连续自适应校准。
- **协奏三档覆盖率监控**：底部常驻「乐章覆盖」，实时统计一档（8%+）、二档（16%+）、三档（32%）覆盖率与持续秒数。
- **轻量透明桌面悬浮窗**：
  - 单文件约 `5 MB`，双击打开即**默认自动监听**，无需手动开关；
  - 默认紧凑小尺寸（`400×270`），四边八角自由拖拉缩放，自动记忆窗口尺寸、位置、透明度与脱战重置设置；
  - 无焦点智能置顶（仅在游戏窗口前景时置顶，切出其他软件自动让位，支持最小化）；
  - 独立 Win32 全局热键 **`F8`**（备用 **`Alt+F8`**）一键开启/退出鼠标点击穿透。
- **完整战斗统计**：aDPS / rDPS / 对比 / 治疗统计 / 技能均伤与暴击率明细 / 实时曲线 / 脱战自动归档历史。

## 使用环境与快速启动

1. **Windows 10 / 11（64 位）**
2. **Npcap**（如使用过其他抓包类 DPS 工具通常已安装；否则请前往 [npcap.com](https://npcap.com/) 安装并勾选 WinPcap API 兼容模式）
3. **Microsoft Edge WebView2**（Windows 10/11 默认已内置）
4. 游戏显示模式请设为 **「无边框窗口化」或「窗口化」**（本工具不做显卡 Hook，以透明桌面悬浮窗形式叠加）

前往 [Releases](https://github.com/Rachel-Pollux/MangoDPS/releases) 下载 `MangoDPS_v1.0.0_Windows_x64.zip`，解压后双击 `芒果DPS.exe` 即可使用（也可直接下载 `MangoDPS_v1.0.0.exe`）；若未抓到数据，请尝试右键「以管理员身份运行」。

## 已知边界（如实说明）

- **仅统计本机玩家 rDPS**：游戏服务端不下发队友的私密攻击/精炼面板，暂无全队拟合计划。
- **rDPS 仅支持灵魂乐手·协奏流**：不含其他职业拐力或特殊缩放技能，暂无适配其他职业计划。
- **未购置商用代码签名证书**：首次双击可能弹出 Windows SmartScreen「发布者未知」提示，点击「更多信息 → 仍要运行」即可（可核对同目录 `SHA256.txt`）。

## 从源码编译

前置要求：Node.js 18+、Rust 工具链（MSVC）、Visual Studio Build Tools（C++ 桌面开发工作负载）。

```powershell
# 1. 安装前端依赖并构建
npm install
npm run build

# 2. 运行 Rust 单元测试
cargo test --manifest-path src-tauri/Cargo.toml --lib

# 3. 编译单文件 Release（必须带 --features custom-protocol）
cargo build --release --features custom-protocol --manifest-path src-tauri/Cargo.toml
```

编译产物位于 `src-tauri/target/release/star-rdps.exe`。

## 隐私与代码签名策略

- 本工具完全在本地离线运行，**零遥测、零数据收集、零联网上传**。
- 已配置 GitHub Actions 公开可复现构建（[`.github/workflows/build.yml`](.github/workflows/build.yml)），用于后续申请免费开源 Windows 代码签名通道（当前**尚未获批或启用签名**）。
- 完整说明见 [CODE-SIGNING-POLICY.md](CODE-SIGNING-POLICY.md)。

## 社区数据致谢 & 自定义技能表

- 技能中文名称静态表整合自以下社区开源项目（均已按 AGPL-3.0 规范署名）：
  - [dmlgzs/StarResonanceDamageCounter](https://github.com/dmlgzs/StarResonanceDamageCounter)（AGPL-3.0）
  - [anying1073/StarResonanceDps](https://github.com/anying1073/StarResonanceDps)（AGPL-3.0）
- 技能倍率与固定伤害系数提取自 [PotRooms/StarResonanceData](https://github.com/PotRooms/StarResonanceData)（游戏客户端静态数据解包仓，源仓未声明独立开源协议，本项目仅用于提取客观技能倍率与固定伤害参数）。
- **外置热覆盖**：在 `芒果DPS.exe` 同级目录放置 `skill_names.json`（支持扁平 `{"2301": "琴弦撩拨"}` 或对象 `{"2301": {"name": "琴弦撩拨"}}` 格式），启动时会自动覆盖或新增技能显示名称，**不影响**内置的倍率与固定伤害系数。

## 开源协议

Copyright (C) 2026 Rachel-Pollux (MangoDPS)

本项目基于 [GNU AGPL v3.0](LICENSE) 开源发布。
