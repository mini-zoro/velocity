<p align="center">
  <img src="docs/images/icon.png" width="112" alt="Velocity 图标">
</p>

<h1 align="center">Velocity</h1>

<p align="center">
  <b>用 Rust 编写的快速、原生文本编辑器，支持 macOS 和 Windows。</b><br>
  兼容 Sublime Text 的包格式，现有的语法、配色方案和快捷键可以直接使用。
</p>

<p align="center">
  <a href="https://github.com/mini-zoro/velocity/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/mini-zoro/velocity/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/mini-zoro/velocity/releases/latest"><img alt="最新版本" src="https://img.shields.io/github/v/release/mini-zoro/velocity?sort=semver"></a>
  <img alt="平台：macOS 14+ 与 Windows 10/11" src="https://img.shields.io/badge/platform-macOS%2014%2B%20%7C%20Windows%2010%2F11-6e40c9">
  <a href="LICENSE"><img alt="许可证：Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue"></a>
</p>

<p align="center">
  <a href="#安装">安装</a> ·
  <a href="#亮点">亮点</a> ·
  <a href="#性能">性能</a> ·
  <a href="docs/README.md">文档</a> ·
  <a href="CONTRIBUTING.md">参与贡献</a>
  <br>
  <a href="README.md">English</a> · 简体中文
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/velocity-dark.png">
    <img alt="Velocity 正在编辑一个 Rust 项目，侧边栏显示文件树和 Git 状态" src="docs/images/velocity-light.png" width="860">
  </picture>
</p>

## 亮点

| | |
|---|---|
| ⚡ **速度优先**<br>打字、启动、大文件和多光标编辑都有 CI 性能测试，内存占用也有单独的 CI 门禁。 | 🧩 **兼容 Sublime 格式**<br>语法、配色方案、主题、快捷键、菜单、代码片段、补全、构建系统、宏和项目文件都可以直接加载。 |
| 🖥️ **各平台原生体验**<br>通过 wgpu 进行 GPU 渲染（Metal、DX12），使用原生菜单和窗口，支持中日韩输入法。 | 🔎 **项目智能**<br>Goto Anything、跳转到定义、符号搜索和补全，由占用很小的后台索引提供。 |
| 📄 **大文件**<br>流式打开、只高亮可见区域、专门处理超长行，几百 MB 的文件也能流畅编辑。 | 🧰 **更多功能**<br>Vintage（类 Vim）模式、Git 状态与差异标记、拼写检查、导出 HTML、热退出（Hot Exit），界面支持英文和简体中文。 |

Velocity 逐项跟踪与 Sublime Text 4 的功能对照：**已完成 380 项，部分完成 55 项，缺失 1 项**，
清单见 [docs/parity.md](docs/parity.md)。1.0 版本不计划支持 Python 插件 API 和 Linux。

## 为什么选 Velocity

- **免费、开源。** Apache-2.0，没有授权费，不需要账号，不收集遥测。Sublime Text 每位用户 $99。
- **原来的 Sublime 配置直接可用。** 语法、配色方案、主题、快捷键、菜单、代码片段、补全、
  构建系统、宏和项目文件都能原样加载。
- **原生速度，不是网页套壳。** Rust 编写，GPU 渲染（macOS 用 Metal，Windows 用 DX12）。
  单窗口空闲内存 81 MiB，热启动约 53 ms，打开补全弹窗时每次按键 0.32 ms
  （测试方法见 [docs/performance.md](docs/performance.md)）。
- **真正能用的设置窗口。** 每项设置都有图形控件（macOS ⌘,，Windows Ctrl+,），JSON 文件
  一键可达。Sublime Text 只能改 JSON。
- **关掉不用保存。** Hot Exit 保留未保存的缓冲区，重新打开应用时自动恢复，退出时不会
  追问是否保存。
- **自带中文界面。** 英文与简体中文界面，支持中文、日文、韩文输入法。

## 安装

从 [GitHub Releases](https://github.com/mini-zoro/velocity/releases/latest) 或国内镜像
[CNB Releases](https://cnb.cool/mini-zoro/velocity/-/releases/latest) 下载最新版本。

<details open>
<summary><b>macOS</b> 14 Sonoma 及以上，Apple 芯片或 Intel</summary>

1. 下载 `Velocity-<版本>-universal.dmg`（或 `.app.zip`），把 Velocity 拖进“应用程序”。
2. 应用使用临时签名（ad-hoc），没有经过苹果公证。首次打开前运行一次：

   ```sh
   xattr -dr com.apple.quarantine /Applications/Velocity.app
   ```

</details>

<details>
<summary><b>Windows</b> 10（1703 或更新版本）或 11，x64</summary>

- `Velocity-<版本>-windows-x64-setup.exe`：为当前用户安装，带开始菜单项、资源管理器“打开方式”
  和可选的 PATH 设置。
- `Velocity-<版本>-windows-x64.zip`：免安装版，运行 `velocity.exe`；`vel.exe` 是命令行客户端。

不需要安装 Visual C++ 运行库。Velocity 用 DirectX 12 绘制；显卡驱动不支持时，会改用 Windows
自带的软件渲染。如果无法启动，Velocity 会弹窗说明原因，并写入
`%LOCALAPPDATA%\Velocity\Logs\startup.log`。

安装包没有代码签名，首次运行时 SmartScreen 可能会提示。

</details>

Velocity 会自己检查新版本（简体中文界面默认优先走 CNB 国内镜像，失败自动回退 GitHub；可在
**设置 › 通用 › 更新源** 切换），并用 `SHA256SUMS` 和它的 Ed25519 签名校验每个下载文件，
详见[更新说明](docs/releases.md)。

## 性能

除特别注明外，均在 Apple M1 Pro 上测量。测量方法见
[docs/performance.md](docs/performance.md)。

| 指标 | 结果 |
|---|---|
| 补全列表打开时，每次按键的 CPU 耗时（中位数） | 0.32 ms |
| 启动到第一个画面，预热后（无界面测试） | ≈ 53 ms |
| 一个空闲窗口的内存占用（CI 门禁，macOS 15） | 81 MiB |
| 索引一个约 450 个文本文件的应用包（16 MB，主要是 JavaScript） | ≈ 4.3 s |

## 文档

| | |
|---|---|
| [设置](docs/settings.md) | 编辑、输入、查找和补全相关的设置 |
| [行为](docs/behavior.md) | Velocity 在哪些地方与 Sublime Text 4 一致，哪些地方有意不同 |
| [功能对照](docs/parity.md) | 逐项功能状态 |
| [架构](docs/architecture.md) | crate 结构和数据流，面向贡献者 |
| [全部文档](docs/README.md) | 完整目录 |

文档正文目前只有英文版。

## 从源码构建

需要 `rust-toolchain.toml` 中固定的 Rust 工具链。语法包已包含在仓库中，直接 clone 即可构建、
测试和打包：

```sh
git clone https://github.com/mini-zoro/velocity
# 国内用户可使用 CNB 镜像：git clone https://cnb.cool/mini-zoro/velocity.git
cd velocity
cargo build --release
cargo test --workspace
```

- **macOS：** 需要 Xcode 命令行工具。`scripts/package-macos.sh` 生成 app、DMG 和 zip。
- **Windows：** 需要 MSVC 构建工具和 Windows SDK。`scripts/package-windows.ps1` 生成免安装版
  zip；装有 Inno Setup 时还会生成安装程序。

<details>
<summary><b>目录结构</b></summary>

| 路径 | 内容 |
|---|---|
| `crates/velocity` | 应用本体：窗口、面板、命令和设置界面 |
| `crates/vel-platform`、`vel-render`、`vel-ui` | 原生外壳（AppKit、Win32）、wgpu 渲染器和界面控件 |
| `crates/vel-text`、`vel-buffer`、`vel-fileio` | 文本存储、带撤销的编辑模型、文件读写 |
| `crates/vel-syntax`、`vel-regex`、`vel-highlight` | `.sublime-syntax` 语法引擎、多模式正则和增量高亮 |
| `crates/vel-index`、`vel-search`、`vel-complete` | 项目索引、查找与 Goto Anything、补全 |
| `crates/vel-config`、`vel-theme`、`vel-color-scheme` | 设置与资源、主题和配色方案 |
| `docs/` | 用户与贡献者文档 |
| `scripts/` | 打包、发布和 GUI 端到端测试 |

全部 34 个 crate 的说明见 [docs/architecture.md](docs/architecture.md)。

</details>

## 参与贡献

欢迎提交问题报告和 Pull Request。请先阅读 [CONTRIBUTING.md](CONTRIBUTING.md)，特别是
**clean-room（洁净室）规则**：Velocity 只依据公开信息重新实现 Sublime Text 的行为。

## 致谢

Velocity 在 `third_party/sublime-packages` 中附带 Sublime HQ Pty Ltd 的公开仓库
[sublimehq/Packages](https://github.com/sublimehq/Packages) 里的语法定义、语法测试和元数据。
该副本未经修改，并保留其原有许可；该许可允许复制、修改、出售和分发。钉定的版本和完整的
署名信息见 [NOTICE](NOTICE)。

内置的 One Dark 和 One Light 主题使用 Atom 贡献者的 One Dark / One Light 配色，MIT 许可；
详见 [NOTICE](NOTICE)。

编辑器本身是独立实现。Sublime Text、它自带的 `Default` 包、主题、配色方案、图标和美术资源
都不在本仓库中，也没有被使用。

## 许可证

采用 [Apache License 2.0](LICENSE) 授权。除非你另有明确声明，你有意提交并被纳入本项目的任何贡献
都将按同一许可证授权，不附加任何其他条款或条件。

Velocity 是独立项目，与 Sublime HQ Pty Ltd 没有关联，未获其认可，也不源自其源代码。
“Sublime Text”是其所有者的商标，此处仅用于说明兼容性。
