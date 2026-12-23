# Linux (x86_64 and aarch64) port

The supported Linux targets are `x86_64-unknown-linux-gnu` (`ubuntu-24.04`) and
`aarch64-unknown-linux-gnu` (`ubuntu-24.04-arm`). Build, Clippy, headless tests
and tarball validation run on both architectures in `.github/workflows/linux.yml`.

## Architecture

- **Split responsibilities:** `crates/vel-platform` and `crates/vel-render` provide
  the native Linux windowing, Vulkan `wgpu` surface/renderer, Fontconfig catalog
  and input/IME bridge behind the existing platform-neutral public API
  (`Platform::run_with_options`, `WindowHandle`, `AppHandler`, `Renderer::new`,
  `Fonts` and `vel_platform::fonts::font_families`). `crates/velocity`,
  `crates/vel-config` and `crates/vel-update` provide the application entry
  point, XDG directories, Linux keymap/preferences, Settings window, Unix
  single-instance IPC, release verification and portable distribution.
- **Application lifecycle:** Interactive launches on `target_os = "linux"` construct
  the full `App` state, restore sessions under `safe_mode` crash-loop protection,
  prewarm the renderer cache and enter `Platform::run_with_options(window, app)`.
  macOS-specific startup branches (`NativeForwarder`, `LaunchServices` parent-PID
  and `-psn_*` heuristics, `option_held_at_launch` and Metal/CoreAnimation
  scanout benchmarks) remain macOS-only. Like Windows DX12, Linux completes its
  first-frame startup transition as soon as `present_prepared` returns rather
  than waiting for a Metal `MTLDrawable` scanout callback.
- **CLI & single-instance IPC:** Linux uses the shared `cfg(unix)` single-instance
  protocol (`crates/velocity/src/instance.rs`): a private `0700` per-UID socket
  directory (`/tmp/velocity-<uid>/<fnv1a>.sock`, falling back to `std::env::temp_dir()`)
  coordinated with `flock`. A cold terminal invocation spawns a detached GUI
  session leader (`setsid`, sanitized `GIT_*` environment, rotated GUI stderr log)
  and forwards files, `line:column`, `--wait` and piped `stdin` over the Unix
  domain socket. Both `velocity` and the companion `vel` launcher accept the same
  CLI flags; `vel` resolves `/proc/self/exe` (following symlinks such as
  `~/.local/bin/vel`) and `exec`s its sibling `velocity` binary.
- **Paths (XDG Base Directory Specification):** Pure helpers in
  `vel_config::paths` (`linux_data_dir`, `linux_config_dir`, `linux_cache_dir`,
  `linux_log_dir`) resolve Linux directories while ignoring relative `XDG_*`
  values per the specification:
  - Data / profile (`Workspace::default_data_dir`): `$VELOCITY_DATA_DIR`, then
    `$XDG_DATA_HOME/velocity`, then `~/.local/share/velocity`.
  - Configuration helper: `$XDG_CONFIG_HOME/velocity`, then `~/.config/velocity`.
  - Cache: `$XDG_CACHE_HOME/velocity`, then `~/.cache/velocity`.
  - Crash & diagnostic logs: `$VELOCITY_LOG_DIR`, then
    `$XDG_CACHE_HOME/velocity/logs`, then `~/.cache/velocity/logs`.
- **Keymap, preferences and menus:**
  - `Default (Linux).sublime-keymap` and `Preferences (Linux).sublime-settings`
    (`"font_face": "Monospace"`) ship in `Packages/Default` and sort after
    generic `Default` resources in `vel_config::resources::Resources::matching`.
  - `Keymap::linux()` and `Key::parse_linux` map physical `ctrl` (and `primary`)
    to Velocity's logical Command bit (`8`) and `super` to bit `1`, displaying
    Windows-ordered hints (`Ctrl+Shift+P`, `Ctrl+K, Ctrl+B`, `Super+...`) and
    allowing `Ctrl` to be released and re-pressed between two-stroke chords.
  - Core shortcuts match Sublime Text on Linux: `Ctrl+Q` exits, `Ctrl+,` opens
    the graphical Settings window, `Ctrl+K, Ctrl+,` opens JSON settings,
    `Ctrl+P` opens Goto Anything, `Ctrl+Shift+P` opens the Command Palette, and
    `Ctrl+F6` / `Ctrl+Shift+F6` cycle open editor windows.
  - Context menus expose `Open Containing Folder` (`platform: "Linux"`), quick
    panels display `Enter` / `Ctrl+Enter` / `Esc`, and the in-window menu bar uses
    the standard 10-menu layout (`File` with `Exit`, `View > Window`, `Help` with
    `Check for Updates…` and `About Velocity`).
  - External URLs and folder reveals invoke `xdg-open`; `Open Terminal` searches
    `PATH` for common Linux terminal emulators (`x-terminal-emulator`, `ptyxis`,
    `kgx`, `gnome-terminal`, `konsole`, `xfce4-terminal`, `alacritty`, `kitty`,
    `foot`, `wezterm`, `xterm`) when `terminal_command` is unset.
- **Settings UI:** `crates/velocity/src/settings_ui.rs` and
  `settings_ui_pages.rs` enable the full graphical Settings window on Linux,
  substituting `Ctrl`, `Alt`, `Linux` and `File Manager` in localized setting
  descriptions and routing `Key Bindings…` to `Default (Linux).sublime-keymap`.
- **Updates (`vel-update`):** `Platform::current()` distinguishes `Platform::Linux`
  (`Velocity-<version>-linux-x86_64.tar.gz`) and `Platform::LinuxArm64`
  (`Velocity-<version>-linux-aarch64.tar.gz`) instead of falling through to
  macOS's `universal.app.zip`. Release metadata and `SHA256SUMS.sig` Ed25519
  signatures are verified as on macOS and Windows; `Install::detect` returns
  `Reason::ManualInstall` so Linux installations are never overwritten in place
  and instead offer `Open Release Page`.

## System dependencies

Building and testing on Debian 12 / Ubuntu 24.04 requires the pinned Rust
toolchain in `rust-toolchain.toml` (`1.99`) and the following packages:

```sh
sudo apt-get update && sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config cmake git ca-certificates \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-dev \
  libxcursor-dev libxrandr-dev libxi-dev libxinerama-dev libxfixes-dev \
  libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxcb-xkb-dev \
  libgtk-3-dev libfontconfig1-dev libfreetype-dev libdbus-1-dev \
  libvulkan-dev mesa-vulkan-drivers libgl1-mesa-dev libegl1-mesa-dev \
  xvfb fonts-dejavu-core fonts-noto-cjk fonts-noto-color-emoji
```

Runtime systems require `glibc` (2.36+), a Vulkan 1.2+ ICD (hardware driver or
Mesa `lvp` / Lavapipe), `libfontconfig1`, `libxkbcommon0`, X11 or Wayland client
libraries, `xdg-utils` (`xdg-open`) for browser/folder handoff, and GTK 3 /
XDG Desktop Portal for native file dialogs.

## Build, test and packaging commands

Build release binaries (`velocity` and `vel`):

```sh
cargo build --workspace --locked --release
```

Run lints and headless tests (wrap with `xvfb-run` when no display server is
attached):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
xvfb-run -a -s "-screen 0 1280x800x24" cargo test --workspace --locked --release --no-fail-fast
```

Assemble and validate a portable Linux release archive:

```sh
./scripts/package-linux.sh target/linux-artifacts
# Or reuse an existing release build for an explicit architecture:
./scripts/package-linux.sh --arch x86_64 --skip-build target/linux-artifacts
./scripts/package-linux.sh --arch aarch64 --skip-build target/linux-artifacts
```

`scripts/package-linux.sh` uses `bash` and POSIX/GNU coreutils only. It verifies
64-bit little-endian ELF headers and `e_machine` (`EM_X86_64` = 62,
`EM_AARCH64` = 183), checks `velocity --version` and `vel --version` on native
hosts, copies the clean-room resource and syntax trees (rejecting symlinks),
writes `Resources/build-info.json` (`version`, `target`, `revision`,
`signed: false`), bundles `README-Linux.txt`, `velocity.desktop` and
`256`/`128`/`48`/`32` PNG icons, validates every required archive entry and
writes `SHA256SUMS` alongside `Velocity-<version>-linux-<arch>.tar.gz`.

## Continuous integration

`.github/workflows/linux.yml` runs on `pull_request`, `push` to `main` and
`workflow_dispatch` with `fail-fast: false` across two native runners:

- `ubuntu-24.04` (`x86_64`, `x86_64-unknown-linux-gnu`)
- `ubuntu-24.04-arm` (`aarch64`, `aarch64-unknown-linux-gnu`)

Each matrix leg installs the apt build/runtime dependencies and pinned Rust
toolchain, runs `cargo build --workspace --locked --release --keep-going`,
`cargo clippy --workspace --all-targets --locked -- -D warnings`, headless tests
and memory soak under `xvfb-run`, packages the release tarball with
`scripts/package-linux.sh --skip-build`, and uploads
`velocity-linux-<arch>` (`Velocity-*-linux-<arch>.tar.gz` and `SHA256SUMS`).

## Verified scope

- `vel-config`: XDG directory resolution (`VELOCITY_DATA_DIR`, `XDG_DATA_HOME`,
  `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `VELOCITY_LOG_DIR`, relative-path
  rejection), `Key::parse_linux` / `Keymap::linux()` modifier mapping and menu
  chord formatting, `(Linux)` resource sort precedence and Linux default font
  selection.
- `vel-update`: `Platform::Linux` (`x86_64`) and `Platform::LinuxArm64`
  (`aarch64`) asset selection, loopback GitHub/CNB Ed25519 signature and digest
  verification, and `Reason::ManualInstall` detection preventing in-place binary
  replacement.
- `velocity` application layer: Linux interactive `App` startup path, graphical
  Settings pages and Linux copy tokens, `Default (Linux).sublime-keymap` command
  resolution, context-menu platform filtering (`Open Containing Folder`),
  Simplified Chinese localization coverage (`0` missing / `0` orphan keys),
  `vel` symlink-safe CLI wrapper and portable `Resources/build-info.json`
  discovery.

## Known gaps and limitations

- **Manual updates only:** Linux distributions vary between `/opt`, `~/.local`,
  read-only package-manager prefixes and immutable filesystems, so `vel-update`
  notifies and links to the verified release page instead of self-replacing.
  `.deb`, `.rpm`, Flatpak and AppImage formats are not yet produced; tagging
  integration in `release-artifacts.yml` remains separate from `linux.yml`.
- **IME & Wayland/X11 parity:** Preedit positioning, dead keys and input-method
  switching depend on the native Linux backend (`vel-platform` XIM / Wayland
  `zwp_text_input_v3` / IBus / Fcitx5 integration) and compositor support.
- **Window decorations (CSD / SSD):** Wayland compositors without
  `xdg-decoration` server-side decorations (such as GNOME Mutter) rely on
  client-side decorations or fallback framing provided by `vel-platform`;
  `themed_title_bar` remains a macOS setting.
- **Accessibility:** The editor constructs its virtual accessibility tree in
  `app_a11y.rs`, but bridging it to Linux AT-SPI2 / AccessKit over D-Bus is not
  yet wired up.
- **WebP raster previews:** Inline WebP decoding still uses macOS ImageIO; PNG,
  JPEG, GIF and TGA previews use the isolated Rust codec subprocess on Linux.
- **macOS-only integrations & telemetry:** Finder Sync, LaunchServices, system
  Find pasteboard, terminal focus restoration after `--wait`, Darwin physical
  footprint (`TASK_VM_INFO`) and retired-instruction counters (`proc_pid_rusage`)
  have no Linux equivalent; Linux crash capture uses `vel-crash` panic and POSIX
  fatal-signal handlers writing to `$XDG_CACHE_HOME/velocity/logs`, and memory
  telemetry reports `/proc/self/statm` RSS.
