<p align="center">
  <img src="docs/images/icon.png" width="112" alt="Velocity icon">
</p>

<h1 align="center">Velocity</h1>

<p align="center">
  <b>A fast, native text editor for macOS and Windows, written in Rust.</b><br>
  It reads Sublime Text's package formats, so your syntaxes, color schemes and key bindings keep working.
</p>

<p align="center">
  <a href="https://github.com/mini-zoro/velocity/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/mini-zoro/velocity/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/mini-zoro/velocity/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/mini-zoro/velocity?sort=semver"></a>
  <img alt="Platforms: macOS 14+ and Windows 10/11" src="https://img.shields.io/badge/platform-macOS%2014%2B%20%7C%20Windows%2010%2F11-6e40c9">
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#highlights">Highlights</a> ·
  <a href="#performance">Performance</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
  <br>
  English · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/velocity-dark.png">
    <img alt="Velocity editing a Rust project, with the folder tree and Git status in the side bar" src="docs/images/velocity-light.png" width="860">
  </picture>
</p>

## Highlights

| | |
|---|---|
| ⚡ **Speed first**<br>Typing, startup, large files and multi-cursor editing are covered by performance tests in CI, and memory has a CI gate of its own. | 🧩 **Sublime-format compatible**<br>Syntaxes, color schemes, themes, key bindings, menus, snippets, completions, build systems, macros and projects load unchanged. |
| 🖥️ **Native on each platform**<br>GPU rendering through wgpu (Metal, DX12), native menus and windows, and input-method support for Chinese, Japanese and Korean. | 🔎 **Project intelligence**<br>Goto Anything, Goto Definition, symbol search and completions, served by a compact background index. |
| 📄 **Large files**<br>Streamed opening, viewport highlighting and long-line handling keep files of hundreds of megabytes responsive. | 🧰 **And more**<br>Vintage (Vim-style) mode, Git status and a diff gutter, spell checking, HTML export, Hot Exit, and an English or Simplified Chinese UI. |

Velocity tracks its parity with Sublime Text 4 feature by feature: **380 done, 55 partial and
1 missing**, listed in [docs/parity.md](docs/parity.md). The Python plugin API and Linux are not
planned for 1.0.

## Why Velocity

- **Free and open source.** Apache-2.0, no license fee, no account, no telemetry.
  Sublime Text is $99 per user.
- **Your Sublime setup keeps working.** Syntaxes, color schemes, themes, key bindings,
  menus, snippets, completions, build systems, macros and projects load unchanged.
- **Native speed, not a web app.** Rust with GPU rendering (Metal on macOS, DX12 on
  Windows). One idle window settles at 81 MiB, a warm headless start is about 53 ms,
  and a keystroke with the completion popup open costs 0.32 ms (methods in
  [docs/performance.md](docs/performance.md)).
- **A real Settings window.** Every setting has a graphical control (⌘, on macOS,
  Ctrl+, on Windows), and the JSON files stay one click away. Sublime Text only edits
  JSON.
- **Close without saving.** Hot Exit keeps unsaved buffers and brings them back when
  the app reopens, so quitting never asks you to save.
- **Chinese included.** English and Simplified Chinese interfaces, with IME support for
  Chinese, Japanese and Korean.

## Install

Download the latest build from [GitHub Releases](https://github.com/mini-zoro/velocity/releases/latest)
(or the [CNB mirror](https://cnb.cool/mini-zoro/velocity/-/releases/latest) for faster downloads in
China).

<details open>
<summary><b>macOS</b> 14 Sonoma or later, Apple silicon or Intel</summary>

1. Download `Velocity-<version>-universal.dmg` (or the `.app.zip`) and drag Velocity into
   Applications.
2. The app is ad-hoc signed and not notarized. Before the first launch, run once:

   ```sh
   xattr -dr com.apple.quarantine /Applications/Velocity.app
   ```

</details>

<details>
<summary><b>Windows</b> 10 (version 1703 or later) or 11, x64</summary>

- `Velocity-<version>-windows-x64-setup.exe` installs for the current user, with a Start menu
  entry, Explorer "Open with" and "Open with Velocity" context-menu entries, and an optional
  PATH entry.
- `Velocity-<version>-windows-x64.zip` is portable: run `velocity.exe`; `vel.exe` is the
  command-line client.

No Visual C++ Redistributable is needed. Velocity draws with DirectX 12; if the graphics
driver cannot, it falls back to Windows' built-in software renderer. If Velocity cannot
start, it says why in a dialog and in `%LOCALAPPDATA%\Velocity\Logs\startup.log`.

The builds are not code-signed, so SmartScreen may warn on the first launch.

</details>

Velocity checks for new releases itself and verifies every download against `SHA256SUMS` and
its Ed25519 signature; see [release updates](docs/releases.md).

## Performance

Measured on an Apple M1 Pro unless noted. Methods are in
[docs/performance.md](docs/performance.md).

| Measure | Result |
|---|---|
| CPU time per keystroke with the completion popup open (median) | 0.32 ms |
| Startup to the first scene, warm (headless) | ≈ 53 ms |
| Memory with one idle window (CI gate, macOS 15) | 81 MiB |
| Indexing an app bundle with about 450 text files (16 MB, mostly JavaScript) | ≈ 4.3 s |

## Documentation

| | |
|---|---|
| [Settings](docs/settings.md) | Editing, input, find and completion settings |
| [Behavior](docs/behavior.md) | Where Velocity follows Sublime Text 4, and where it differs on purpose |
| [Parity](docs/parity.md) | Feature-by-feature status |
| [Architecture](docs/architecture.md) | Crate map and data flow, for contributors |
| [All documents](docs/README.md) | The full index |

## Building from source

You need the Rust toolchain pinned in `rust-toolchain.toml`. The syntax packages are part of the
repository, so a plain clone builds, tests and packages:

```sh
git clone https://github.com/mini-zoro/velocity
cd velocity
cargo build --release
cargo test --workspace
```

- **macOS:** the Xcode command line tools. `scripts/package-macos.sh` builds the app bundle,
  DMG and zip.
- **Windows:** the MSVC build tools and the Windows SDK. `scripts/package-windows.ps1` builds
  the portable zip and, with Inno Setup installed, the installer.

<details>
<summary><b>Repository layout</b></summary>

| Path | Contents |
|---|---|
| `crates/velocity` | The application: windows, panels, commands and the settings UI |
| `crates/vel-platform`, `vel-render`, `vel-ui` | Native shells (AppKit, Win32), the wgpu renderer and widgets |
| `crates/vel-text`, `vel-buffer`, `vel-fileio` | Rope storage, the editing model with undo, and file IO |
| `crates/vel-syntax`, `vel-regex`, `vel-highlight` | The `.sublime-syntax` engine, its multi-pattern regex and incremental highlighting |
| `crates/vel-index`, `vel-search`, `vel-complete` | Project index, find and Goto Anything, completions |
| `crates/vel-config`, `vel-theme`, `vel-color-scheme` | Settings and resources, themes and color schemes |
| `docs/` | User and contributor documentation |
| `scripts/` | Packaging, releases and GUI end-to-end tests |

All 34 crates are described in [docs/architecture.md](docs/architecture.md).

</details>

## Contributing

Bug reports and pull requests are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) first,
in particular the **clean-room policy**: Velocity re-implements Sublime Text's behavior from
public information only. Security reports go through the private channel in
[SECURITY.md](SECURITY.md), not a public issue.

## Credits

Velocity ships syntax definitions, syntax tests and metadata from
[sublimehq/Packages](https://github.com/sublimehq/Packages), a public repository by Sublime HQ Pty
Ltd, in `third_party/sublime-packages`. That copy is unmodified and keeps its own license, which
permits copying, modification, sale and distribution. See [NOTICE](NOTICE) for the pinned
revision and the full attribution.

The bundled One Dark and One Light themes use the One Dark and One Light color palettes by the
Atom contributors, under the MIT license; see [NOTICE](NOTICE).

The editor itself is an independent reimplementation. Sublime Text, its bundled `Default` package,
themes, color schemes, icons and artwork are not part of this repository and are not used.

## License

Licensed under the [Apache License, Version 2.0](LICENSE). Unless you explicitly state
otherwise, any contribution intentionally submitted for inclusion in the work by you shall be
licensed as above, without any additional terms or conditions.

Velocity is an independent project. It is not affiliated with, endorsed by, or derived from the
source code of Sublime HQ Pty Ltd. "Sublime Text" is a trademark of its owner and is used here
only to describe compatibility.
