Velocity for Windows x64
========================

Windows 10 (version 1703 or later) or Windows 11, x64, is required. No Visual
C++ Redistributable is needed. Velocity draws with DirectX 12 and falls back to
the software renderer built into Windows when the graphics driver cannot.
Extract the entire ZIP and open velocity.exe, or run the optional per-user
installer. No administrator permission is needed. Both distributions use
%APPDATA%\Velocity for your profile, not the application directory.

The installer adds "Open with Velocity" to Explorer's right-click menu for
files, folders and folder backgrounds, and offers Velocity in "Open with" for
common text formats. It does not change your default apps.

If Velocity cannot start, it shows the reason in a dialog and appends it to
%LOCALAPPDATA%\Velocity\Logs\startup.log. Include that file in a report.

These builds are unsigned. Verify the ZIP or installer against SHA256SUMS on
the release page before opening it. For example, in PowerShell:

    Get-FileHash -Algorithm SHA256 .\Velocity-*-windows-x64.zip

SmartScreen may warn about an unrecognized publisher. Continue only for an
artifact you have verified and trust, and only if permitted by your policy.
Do not disable SmartScreen system-wide.

In Command Prompt or PowerShell, use vel.exe:

    vel.exe file.txt:12:3
    vel.exe --wait file.txt
    Get-Content notes.txt | vel.exe - | Set-Content edited-notes.txt

Use the full path to vel.exe, run it from the extracted folder (PowerShell:
.\vel.exe), or add the folder to your user PATH. The installer can add it for
you; open a new terminal after changing PATH. Keep vel.exe and velocity.exe
together. Close the requested sheets to finish --wait or return edited stdin.

Key bindings: Preferences > Key Bindings opens Default (Windows).sublime-keymap.
Release and third-party licenses are in Resources.
