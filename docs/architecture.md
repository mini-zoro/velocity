# Architecture

Velocity is a Cargo workspace of 34 crates. Almost everything below the application crate is
headless: it builds and is tested without a window, a GPU or a platform event loop, which is
what lets most behavior run in ordinary `cargo test` on both macOS and Windows CI.

```mermaid
flowchart TB
    app["velocity<br/><i>application</i>"]
    subgraph shell["Platform and presentation"]
        platform["vel-platform"] --- render["vel-render"] --- ui["vel-ui"]
    end
    subgraph lang["Language and project"]
        syntax["vel-syntax"] --- highlight["vel-highlight"] --- index["vel-index"]
        search["vel-search"] --- complete["vel-complete"]
    end
    subgraph docs["Documents and editing"]
        buffer["vel-buffer"] --- fileio["vel-fileio"] --- largefile["vel-largefile"]
    end
    subgraph res["Configuration and appearance"]
        config["vel-config"] --- theme["vel-theme"] --- scheme["vel-color-scheme"]
    end
    subgraph base["Foundations"]
        text["vel-text"] --- scope["vel-scope"] --- regex["vel-regex"]
    end
    app --> shell & lang & docs & res
    lang --> docs --> base
    lang --> base
    res --> base
```

Arrows point from a layer to the layers it builds on. The application crate is the only one
that sees all of them.

## Crates by layer

### Foundations

| Crate | Responsibility |
|---|---|
| `vel-text` | Persistent UTF-8 rope (own B-tree) with byte, char, UTF-16 and line metrics |
| `vel-scope` | Interned Sublime scope names, scope stacks and allocation-free selectors |
| `vel-regex` | Multi-pattern regex for syntax contexts: the lazy-DFA `MultiDfa` backend, with Oniguruma as reference and exact fallback |
| `vel-mailbox` | Single-slot mailbox that hands the newest worker snapshot to the UI thread |
| `vel-pathcase` | Windows path comparison with the system's ordinal case folding |
| `vel-crash` | Local crash diagnostics with a bounded log and no document contents |
| `vel-i18n` | UI translations; English source text is the fallback |

### Documents and editing

| Crate | Responsibility |
|---|---|
| `vel-buffer` | Shared document and view model: selections, edits, undo and editor operations |
| `vel-fileio` | Encoding detection (BOMs, UTF-8, UTF-16, a configurable fallback), binary detection and journaled saves |
| `vel-largefile` | Progressive loading of huge documents, long-line navigation and hex views |
| `vel-commands` | Registry of Sublime-named commands over `vel-buffer` |
| `vel-vintage` | Vim-style Vintage mode as a headless state machine |
| `vel-snippet` | `.sublime-snippet` and inline snippet expansion |
| `vel-diff` | Incremental line diffs for the diff gutter and incremental diff |

### Language and project

| Crate | Responsibility |
|---|---|
| `vel-syntax` | `.sublime-syntax` loading and line interpretation, tested against the official syntax corpus |
| `vel-highlight` | Versioned, incremental highlighting on background workers |
| `vel-index` | Background project index: definitions, references and completion statistics |
| `vel-complete` | Scope-aware completion lists over immutable view snapshots |
| `vel-search` | Find, find in files, Goto Anything and fuzzy matching |
| `vel-spell` | Hunspell-compatible spell checking and suggestions |
| `vel-build` | `.sublime-build` parsing, variable expansion and process execution |
| `vel-git` | Read-only Git status and blobs for side bar badges and the diff gutter |

### Configuration and appearance

| Crate | Responsibility |
|---|---|
| `vel-config` | Resource loading, lenient JSON, and settings layered from bundled defaults through user, project and syntax settings to per-view values |
| `vel-color-scheme` | `.sublime-color-scheme` parsing and style resolution |
| `vel-theme` | `.sublime-theme` engine |
| `vel-minihtml` | HTML/CSS subset layout for popups, phantoms and annotations |
| `vel-packages` | Package management for the data directory |
| `vel-session` | Versioned sessions, Hot Exit and atomic persistence |
| `vel-export` | Highlighted HTML export and rich clipboard flavours |
| `vel-update` | Release checks, Ed25519 signature verification and replacement |

### Platform and presentation

| Crate | Responsibility |
|---|---|
| `vel-platform` | Native shells (AppKit on macOS, Win32 on Windows): windows, menus, input methods, accessibility, the memory guard and the macOS allocator |
| `vel-render` | wgpu renderer (Metal, DX12): font discovery, glyph atlas and drawing primitives |
| `vel-ui` | Retained widgets painted with `vel-render` primitives |

### Application

`velocity` owns the workspace, panels (side bar, find, Goto Anything, command palette, output),
the settings window, sessions and the command-line client. It turns platform events into
commands and builds each frame's scene.

## Threads and data flow

- **UI thread.** Platform events become commands on the workspace. Each frame builds a CPU
  scene, and the renderer uploads it. Nothing on this thread waits for disk or parsing.
- **Highlight workers.** They take immutable text snapshots and publish styled lines through a
  mailbox. The UI paints the newest results it has and asks for a frame when more arrive.
- **Project index.** A coordinator per project folder scans and watches files. A shared worker
  pool parses them with an index-only grammar runtime, which it releases when the batch ends.
  Results are kept in compact arenas, with a cache journal on disk.
- **File IO.** Large files stream in. Saves are atomic and use a journal.

## Resources

Velocity reads Sublime package formats. Syntax definitions come from a vendored copy of
[sublimehq/Packages](https://github.com/sublimehq/Packages) in `third_party/`, compiled into a
build-time index. Velocity's own clean-room definitions live in
`third_party/velocity-packages` and are compiled into that same index from a second root, so
re-syncing the upstream corpus never removes them. Both trees merge into
`Resources/Syntaxes` in a packaged app. See [NOTICE](../NOTICE) for the pinned revision and
licenses. The default settings, key bindings, menus, theme and color schemes in
`crates/velocity/resources/Packages` are Velocity's own, written from scratch under the
[clean-room policy](../CONTRIBUTING.md).

## Rendering UI states offscreen

Use the release `velocity` binary to render real application scenes from synthetic fixtures.
This produces PNGs in `DIR` without opening or activating a window. It exercises the
renderer, not native input, window activation, or display timing.

```text
velocity --render-scenes DIR [--only a,b] [--scale N] [--appearance light|dark|both]
```

By default it renders every scene in both appearances at 2×. Use `--scale 1` for 1× or
`--scale 2` for 2×. `--only` takes exact comma-separated scene names (not globs).
The full scene list is `SCENARIOS` in [render_scenes.rs](../crates/velocity/src/render_scenes.rs).
It includes `editor`, `tabs`, `sidebar`, `find`, `command_palette`, `completion`, and
`settings_ui` (which also selects its detail scenes). To compare tab divider styles:

```sh
velocity --render-scenes /tmp/velocity-scenes \
    --only tab-dividers-rounded,tab-dividers-angled,tab-dividers-square --scale 2 --appearance both
```

Outputs are named like `tab-dividers-rounded-dark@2x.png`. Use `--first-frames N` to
capture frames before the scene settles, or `--bench-scene N` to time `App::scene`
instead of writing PNGs. See the [CLI help source](../crates/velocity/src/cli.rs) for the flags.

## Where to look

| To change… | Start in |
|---|---|
| A key binding or a default setting | `crates/velocity/resources/Packages/Default` |
| How a command edits text | `vel-buffer`, `vel-commands` |
| Highlighting of a language | `vel-syntax`, then `vel-highlight` |
| Goto Definition or completions | `vel-index`, `vel-complete` |
| Drawing or fonts | `vel-render`, `vel-ui` |
| Native window, menu or IME behavior | `vel-platform` |
| Memory or performance budgets | [performance.md](performance.md) and the CI gates in `.github/workflows` |
