Velocity for Linux (x86_64 and aarch64)
=======================================

Requirements
------------
- 64-bit Linux (x86_64 or aarch64) with glibc 2.36+ (Debian 12, Ubuntu 22.10+,
  Fedora 38+, Arch Linux, or equivalent).
- Wayland or X11 desktop session, Vulkan 1.2+ driver (or Mesa Lavapipe software
  Vulkan), Fontconfig, XKBCommon, and GTK 3 / XDG Desktop Portal for native file
  dialogs.

Quick Start (Portable)
----------------------
Extract the archive anywhere (for example, ~/Apps/Velocity or /opt/Velocity) and
keep velocity, vel, and Resources/ together in the same directory:

    tar -xzf Velocity-*-linux-*.tar.gz
    ./Velocity/velocity

User Integration (No Root Required)
-----------------------------------
Suppose you extracted Velocity to ~/.local/opt/Velocity:

1. Add the CLI and GUI symlinks to ~/.local/bin (ensure ~/.local/bin is in PATH):

    mkdir -p ~/.local/bin
    ln -sf ~/.local/opt/Velocity/velocity ~/.local/bin/velocity
    ln -sf ~/.local/opt/Velocity/vel ~/.local/bin/vel

2. Install icons and the freedesktop.org application entry:

    for size in 32 48 128 256; do
        install -Dm644 ~/.local/opt/Velocity/icons/${size}x${size}/velocity.png \
            ~/.local/share/icons/hicolor/${size}x${size}/apps/velocity.png
    done
    install -Dm644 ~/.local/opt/Velocity/velocity.desktop \
        ~/.local/share/applications/velocity.desktop
    update-desktop-database ~/.local/share/applications 2>/dev/null || true

Command Line Usage
------------------
Both `vel` and `velocity` accept the same arguments and forward to a running
Velocity instance over a private per-user Unix domain socket:

    vel file.rs:12:3
    vel --wait COMMIT_EDITMSG
    cat notes.txt | vel - > edited-notes.txt

XDG Directories
---------------
Velocity stores user data outside the application directory:
- Profile & packages: $XDG_DATA_HOME/velocity (default ~/.local/share/velocity),
  overridden by $VELOCITY_DATA_DIR.
- Cache & logs:       $XDG_CACHE_HOME/velocity (default ~/.cache/velocity),
  logs overridden by $VELOCITY_LOG_DIR.

Verification & Updates
----------------------
Verify downloaded archives against SHA256SUMS on the release page:

    sha256sum -c SHA256SUMS --ignore-missing

Linux builds check for new signed releases and notify you when an update is
available; automatic in-place binary replacement is disabled on Linux so your
package manager or local installation layout remains under your control.

Key bindings: Preferences > Key Bindings opens Default (Linux).sublime-keymap.
Release and third-party licenses are in Resources/LICENSES.
