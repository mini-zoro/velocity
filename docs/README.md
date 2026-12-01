# Velocity documentation

## For users

| Document | What it covers |
|---|---|
| [Settings](settings.md) | Editing, input, find and completion settings, with their defaults |
| [Behavior](behavior.md) | How Velocity behaves where it follows Sublime Text 4, and where it deliberately differs |
| [Parity](parity.md) | Feature-by-feature status against Sublime Text 4 |
| [Localization](i18n.md) | The English and Simplified Chinese UI and how its translations are organized |
| [Release updates](releases.md) | How updates are found, verified and installed |
| [Windows port](windows-port.md) | State of the Windows x64 build |

## For contributors

| Document | What it covers |
|---|---|
| [Architecture](architecture.md) | Crate map, threads and data flow, and where to start for a change |
| [Performance](performance.md) | Measurement methods, results, and the memory and latency gates in CI |
| [Manual checks](manual-checks.md) | Checks that need a person at a real Mac |
| [Contributing](../CONTRIBUTING.md) | Clean-room policy and engineering rules |

## Design notes

| Document | What it covers |
|---|---|
| [UI audit](design/ui-audit-r1.md) | The first full UI review and how to render UI states offscreen with `velocity --render-scenes` |
| [Tab dividers](design/tab-dividers.md) | Why rounded tabs have dividers, with comparison renders |

Each crate also has a `README.md` describing its API and limits.
