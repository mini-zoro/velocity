# Security policy

Velocity is a text editor that parses files it did not write: syntax definitions,
color schemes, regexes, minihtml popups, image data, sessions and project files.
Reports about that parsing surface, the updater and the local command-line IPC are
welcome.

## Supported versions

Security fixes land on the latest stable release and are published as a new patch
version. Older 0.x releases are not maintained.

| Version | Supported |
| --- | --- |
| Latest stable (0.1.x) | Yes |
| Older 0.x releases | No |

## Reporting a vulnerability

**Do not open a public issue.** Use GitHub's private reporting:

<https://github.com/mini-zoro/velocity/security/advisories/new>

Include:

- the affected version (`velocity --version`, or `vel --version` on Windows),
- the platform and how Velocity was installed (DMG, ZIP, installer, or from source),
- a minimal reproducer, and the impact you expect,
- if a malicious file is involved, its shape or a redacted copy. Do not include
  personal data.

We aim to acknowledge a report within 7 days, agree on a disclosure date, and
credit the reporter unless they prefer otherwise. If the report concerns the
update signing key rather than the application, say so explicitly.

## In scope

- Parsing of untrusted input: `.sublime-syntax`, `.tmLanguage`, `.tmPreferences`,
  `.sublime-color-scheme`, `.sublime-theme`, sessions and Hot Exit records,
  project files, minihtml, and image decoders.
- The update path: `releases/latest` handling, Ed25519 signature verification,
  `SHA256SUMS`/`SHA256SUMS.sig`, staging and replacement, and rollback.
- The macOS Finder extension and the local command-line client IPC.

## Out of scope

- Attacks that require an already-compromised local account or the ability to
  modify files in the user's profile.
- Reports that depend on disabling the updater's signature checks or the
  application's own checks.
- Denial of service from deliberately enormous files on a machine without the
  documented large-file limits; see `docs/performance.md` for the expected
  behavior.
