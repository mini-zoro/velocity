# Measuring Velocity performance

Start with a release build and the workload closest to the code you changed. A CPU
scene measures editor and layout work. It does not measure how long pixels take to
appear on a display. A live-window footprint includes allocations that a headless
process never makes. Report those results separately.

| Check | What it measures | Where it runs |
|---|---|---|
| [Strict timing](#strict-timing) | Isolated wall-clock contracts for regressions | Informational in [CI](../.github/workflows/ci.yml) |
| [Memory soaks](#memory-soaks-and-probes) | Retained heap or footprint after repeated use | Required soak step in CI; probes are local diagnostics |
| [Memory gate](#memory-gate) | Settled native footprint, one to three windows | Gate inside the macOS GUI scenario; the workflow is not a required merge check |
| [Bundle memory](#bundle-memory) | Memory recovery after a large folder closes | On-demand GUI scenario; no numeric gate |
| [Headless instructions](#comparing-headless-instructions) | Whole-process work relative to a baseline build | Local A/B check on macOS; not run by default in CI |

## Set up a reproducible run

Build both sides with the pinned toolchain, the same Cargo features and the public
syntax packages at the checked-in revision. The packages are compiled into the
binary; don't compare a build that embeds them with one that doesn't. No installed
Sublime application or profile is needed for any command here.

From the repository root, in a fresh shell:

```sh
run=$(mktemp -d "${TMPDIR:-/tmp}/velocity-perf.XXXXXX")
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$run/home" TMPDIR="$run/tmp" VELOCITY_LOG_DIR="$run/logs"
export RUSTFLAGS='-D warnings'
mkdir -p "$HOME" "$TMPDIR" "$VELOCITY_LOG_DIR" "$run/profile"

cargo build --release --locked -p velocity
bin="$PWD/target/release/velocity"
```

The examples below use `run` and `bin` from this shell. Give direct CLI runs an
isolated `--data-dir` and a distinct `--output` path. The logger does not overwrite
existing files. Keep raw samples outside version control; report the command,
revision and binary identity, fixture, toolchain, OS, hardware and sample count.
For native runs, also record the backing resolution, scale, refresh rate, window
state and whether a real display or a virtual session was used.

### Read the right metric

- **Time one boundary at a time.** Loader time to first prefix, time to a CPU
  scene, submission, return from present and actual scanout answer different
  questions. Some headless replays report both elapsed and thread CPU time. An
  elapsed interval around CPU work is still wall time, not thread CPU time.
- **Mark the cache state.** A new process can reuse a warmed syntax cache and OS
  file cache. A warm highlighting pass uses a new document highlighter but reuses
  syntax and matcher state. Neither is proof of a cold launch. Don't use caches
  from a personal profile.
- **Run serially and compare like with like.** Build first, then take at least five
  independent runs. Alternate order across A/B pairs. State whether quantiles are
  over events or process summaries. Show tails as well as a median for typing and
  scrolling; keep slow samples and record load rather than selecting the fastest
  run. An instruction comparison can help explain a noisy wall-clock result.
- **Read completion before timing.** Check the exit code and the JSONL completion
  record (`"complete": true`). Keep stderr for a failure. Unavailable counters,
  missing native timestamps and timed-out runs aren't zero-cost samples.
- **Keep the memory units explicit.** MiB is 1,048,576 bytes; MB is 1,000,000 bytes.
  On macOS the application reports RSS and `TASK_VM_INFO` physical footprint. The
  GUI harness samples another process's `ri_phys_footprint`. The Rust counting
  allocator reports live allocations, not retained malloc pages, graphics or
  all native allocations. A falling heap with a flat footprint is possible.

## Current headless results

Measured 2026-12-02 on arm64 macOS 26.1 (25B78), Rust 1.99.1, using the product
code at `3c89ecd` with the pinned public syntax packages. Each row summarizes
five serial release processes using the commands below. Entries are medians
across processes; for p95, each process computes its own event percentile first.

| Workload | Result | Boundary |
|---|---:|---|
| Empty startup | 48.2 ms, 23.1 MiB | Main to first CPU scene; settled headless footprint |
| 5,000-line startup | 54.0 ms, 28.5 MiB | Same boundaries with the bundled text sample |
| Goto Anything | 48.5 ms prepare; 1.28 ms and 0.64 ms rank | 100,000 paths; `srcmainrs` and `tokioruntime`, respectively |
| Find in Files | 5.09 ms | `pub fn` in `crates/velocity/src` (262 searched files), no result UI |
| Full highlighting | 121.6 ms first, 89.9 ms warm | `app.rs`, 7,945 lines, full parse and theme spans |
| Completion popup typing | 0.320 ms p50, 0.378 ms p95 | Keymap, edit and CPU scene; popup preparation excluded |
| Goto Definition | 0.349 ms p95 | Request through the already-open target's CPU scene |

A same-binary check of the instruction harness passed with median paired changes
of +0.12% for view features, +0.45% for 1,000 carets and -0.77% for one caret.
These are noise observations, not comparisons between revisions. Native memory
and scanout need separate runs; the values above do not estimate either.

## Headless measurements

These commands run real editor paths without opening a window. See the
[CLI help](../crates/velocity/src/cli.rs) for available modes and the `boundary`
field in each JSONL record for what the timing includes.

| Workload | Switch | Record to look at |
|---|---|---|
| Empty or file-backed first CPU scene | `--headless-perf-startup [FILE]` | `perf_startup.first_scene_ms`, startup milestones and `perf_settled` memory |
| Interactive setup before the native loop | `--headless-perf-startup-interactive [FILE]` with `--data-dir` | `interactive_startup`; compare loaded and lazy tab counts on restore |
| Streamed open and editing | `--headless-perf-file FILE` | Time to first scene, memory, typing and scroll; use `--memory-only` for fully highlighted idle memory without editing |
| One part of an editor replay | `--headless-perf-typing FILE`, `--headless-perf-scroll FILE`, `--headless-perf-large FILE` | Replay uses the application model and CPU scene, with no native event delivery or scanout |
| Full-file highlighting | `--headless-perf-highlight FILE` | `perf_highlight` first and warm passes; includes parsing, scopes, theme spans and checkpoints, not loading the file or grammar |
| Literal project search | `--headless-perf-find DIR [DIR...]` | `perf_find` from worker start through traversal, decoding and ordered accumulation; no result UI |
| Fuzzy navigation | `--headless-perf-goto` | `perf_goto` for preparation and top-50 query ranking on 100,000 synthetic paths; no disk walk |
| Typing with the completion popup | `--headless-intelligence` | `intelligence_cpu` for 500 keymap/command/scene intervals and 100 definition queries in a ten-file project with 100,000 synthetic project words |
| Parser footprint | `--headless-parse-memory` | Ten-file workload; separate parser cost from the live window's graphics costs |

For a serial sample of startup, Goto Anything and Find in Files on macOS, use
[bench-headless.py](../scripts/bench-headless.py). The harness warms an isolated
profile once and preserves per-process JSONL, stderr, uptime, `wait4` user/system
time and Darwin retired instructions and cycles. The startup fixture with
`--lines 5000` repeats the bundled text sample, not a real restored project. Windows can
run the direct headless commands, but this harness's instruction counter is Darwin-specific.

```sh
python3 -B scripts/bench-headless.py "$bin" --runs 5 \
    --only startup-empty --only startup-5k --only goto --only find \
    --find-root crates/velocity/src --output "$run/headless"

for i in 1 2 3 4 5; do
    "$bin" --headless-perf-highlight crates/velocity/src/app.rs \
        --data-dir "$run/profile" --output "$run/highlight-$i.jsonl"
    "$bin" --headless-intelligence \
        --data-dir "$run/profile" --output "$run/intelligence-$i.jsonl"
done
```

`--interactive-startup --only startup-interactive-restore10` on the harness
creates a fresh ten-tab session per run and checks that only the focused document
is eagerly loaded. Omit `--warm-syntax-cache` for a separate temporary cache per
launch; this does not flush system caches. Select `startup-interactive-empty` for
the corresponding blank case. These cases intentionally stop before the native loop.

Use the direct file modes on a fixture that represents the bug, including realistic
lines, encoding and selected grammar. For the harness cases named `hl-sqlite3.c`,
`open-generated-1m.c` and similar, [prepare-perf-corpus.py](../scripts/prepare-perf-corpus.py)
fetches checksum-pinned public inputs and builds synthetic fixtures in the ignored
`spikes/data/sublime-comparison` directory. Select cases with repeated `--only` so
you don't require unrelated local inputs. For instance:

```sh
python3 -B scripts/prepare-perf-corpus.py
python3 -B scripts/bench-headless.py "$bin" --only hl-sqlite3.c \
    --only open-generated-1m.c --output "$run/files"
```

### Focused workloads and budgets

The following release modes report their own budgets as telemetry. They are useful
targets for diagnosis, not substitutes for the tests in [CI](../.github/workflows/ci.yml).

| Workload | Examples of targets reported by the benchmark |
|---|---|
| `--headless-intelligence` | Popup typing p50 2 ms and p95 4 ms; definition 20 ms |
| `--headless-view-features` | First highlighted screen 150 ms after the default scene, highlighted scroll p95 2 ms, typing p50 2 ms and p95 4 ms, one-line rewrap 1 ms, fold/unfold 20 ms |
| `--headless-workbench` | Session save worker 20 ms, first-window restore 300 ms, four-group typing p95 4 ms and scroll p95 2 ms |
| `--headless-large-files [FILE]` | First nonempty CPU scene of a huge-file prefix 100 ms with a file argument, 50 MB line typing p95 4 ms and horizontal scroll p95 2 ms |

The view and workbench runners copy the release binary and record its identity and
raw samples along with their summaries. The workbench save interval includes
encoding, atomic write and fsync, not snapshot construction. Restore reports
selected-file readiness separately from the first scene. Neither measures native
window startup. `--headless-large-files` exercises long-line and sparse binary
paths; its optional argument should be a large text file to measure prefix open.

```sh
python3 -B crates/velocity/scripts/measure-views.py --binary "$bin" \
    --runs 5 --output-dir "$run/views"
python3 -B crates/velocity/scripts/measure-workbench.py --binary "$bin" \
    --runs 5 --output-dir "$run/workbench"
"$bin" --headless-large-files --data-dir "$run/profile" --output "$run/large.jsonl"
```

For engine-only changes, the `vel-text` and `vel-buffer` `perf` cargo benches print
JSONL, and the `vel-largefile` `budgets` example emits individual probe records.
Those results measure engine operations, not the editor round trip. See the
[text](../crates/vel-text/README.md), [buffer](../crates/vel-buffer/README.md) and
[large-file](../crates/vel-largefile/README.md) crate READMEs for boundaries.

## Comparing headless instructions

Build an optimized baseline from a separate checkout using the same toolchain and
package revision. Keep both binaries; don't rebuild in between paired runs. Supply
the same feature fixture to both sides rather than relying on a local spike file.
Run on macOS from the candidate checkout:

```sh
before=/absolute/path/to/baseline/target/release/velocity
python3 -B scripts/bench-headless.py "$bin" --before "$before" --instruction-gate \
    --features-file crates/velocity/src/app.rs --runs 5 --output "$run/instructions"
```

The gate compares `--headless-view-features`, `--headless-smoke --carets 1000`
and `--headless-smoke --carets 1`. It alternates which build runs first. For
each workload it takes the median of the paired candidate/baseline ratios. The
allowance is **at most 1% more retired instructions**, independently for each
workload. `instruction-gate.json` contains the medians, paired change and verdict.
The script fails if a run is incomplete, a count is missing, or a workload exceeds
the allowance. A comparison of the same binary with itself can help quantify the
noise; it does not demonstrate a speedup or check another revision.

The counters include setup and teardown as well as the work inside the named
operation. Compare both whole-process counts and the timing intervals for the code
you changed. An equal count does not establish equal CPU time, latency, I/O or
graphics cost. In particular, busy workers and native rendering are not explained
by a headless instruction count alone.

## Strict timing

The normal release suite checks the behavior of timing-sensitive paths but does
not enforce their millisecond bounds under parallel test load. The CI script runs
the explicit list of contracts serially on the same build with
`VELOCITY_STRICT_TIMING=1`. The tests are the source of truth for the thresholds.
The script also checks the number run, so an out-of-date test filter cannot pass
without executing its contract.

```sh
export RUSTFLAGS='-D warnings'
cargo test --workspace --locked --release --no-fail-fast
scripts/strict-timing.sh
```

Contracts cover build output and cancellation, login environment deadlines, Find
in Files while typing, long wrapping and minimap work, Hot Exit and recovery,
hover, and session-writer progress. For example, typing while Find in Files streams
results has a 16 ms p95 budget, and Hot Exit with 20 unloaded documents has a
100 ms budget. Run the contracts without other benchmarks or builds competing
for resources. A failure is an informational warning in CI, but the script
returns a nonzero exit code locally; inspect the named test and measured interval.

## Memory soaks and probes

The ignored soaks use a counting allocator or process footprint. They run
single-threaded because other tests in the same process would contaminate the
baseline. The tests exercise repeated opening and closing, large edits, pressure
relief, index switches, Find in Files, and other workloads. Warm and settle the
relevant caches before comparing baselines; the suite's heap and peak allowances
are workload-specific. For example, the repeated project-switch, Find in Files
and idle-regex-trim tests each allow 1 MiB of retained Rust heap growth.

```sh
cargo test -p velocity --bin velocity --locked --release -- \
    --ignored --test-threads=1 --nocapture memory_soak
PROBE_TIMING=1 cargo test -p velocity --bin velocity --locked --release -- \
    --ignored --test-threads=1 --nocapture memory_probe_gate_session
```

The [memory probes](../crates/velocity/src/app_memory_probe_tests.rs) report heap,
malloc-zone in-use and reserved bytes, footprint and matcher counts at different
phases. The gate-session probe runs without a native window. It uses
[behavior.md](behavior.md) in the session and, with `PROBE_TIMING=1`, also times
highlighting this page. Those timings depend on the text at the tested revision.
They aren't assertions about file size or a replacement for the GUI gate.

Interactive processes check idle syntax state on a **five-second cadence** while
there is work to trim. An unused regex machine can release its search cache on an
idle pass; inexpensive machines that stay unused can subsequently be evicted.
Cache releases can request allocator relief, which has its own quiet period and
cooldown. This is why a sample immediately after closing a tab or returning to
idle is not comparable to a settled reading. A cold recompile after idle also
needs to be accounted for when timing the next highlight.

Windows has no allocator relief equivalent, so closing a tab that released at
least 1 MiB compacts the process heap and trims the process working set. The
release is deferred until the highlight and analysis workers have dropped their
snapshots of the document (about half a second after the close; 150 ms for a
close of 8 MiB or more) and until input has been quiet for 750 ms; closes within
two seconds coalesce, and a continuous burst releases at least every two seconds.
Every cache trim the watchdog performs returns the working set as well, and the
Windows and Linux watchdogs engage above 96 MiB plus twice the loaded document
bytes (with a 30 s background cadence).
Closing a window runs the same release for its surface and frame buffers. A
document that is in no workbench group is never painted, so a trim also asks its
highlighter to drop the memoized line transitions behind the already computed
spans: nothing visible changes, and the next visit to that tab re-parses instead
of replaying the cache. The Windows build embeds a Segment Heap manifest, so the
process heap — which is what the Rust default allocator uses on Windows — keeps
many small transient allocations in size-class segments instead of one
fragmented heap. The
[Windows Desktop workflow](../scripts/windows-desktop/README.md) check 12 opens a
50 MiB document, closes its tab and requires at least 16 MiB of working set to be
released after the release settles. That check needs an interactive desktop and
is not part of the macOS footprint gate.

Windows graphical memory is dominated by the DX12 suballocator, not by document
data. wgpu's default `MemoryHints::Performance` starts the allocator at 128 MiB
device blocks and 64 MiB host blocks, which an editor never fills: an empty
window measured 279 MiB of GPU-visible memory and 316 MiB of private commit on an
integrated Intel GPU. The renderer now asks for `MemoryHints::MemoryUsage`, so
blocks start at 8 MiB and 4 MiB and grow on demand; the same empty window settles
at 99 MiB of GPU memory and 138 MiB of commit. A finer `Manual` range measured
worse because each extra block carries its own fixed cost. Apple silicon has no
equivalent to configure, so the macOS gate is unaffected.

## Memory gate

The [macOS GUI workflow](../.github/workflows/gui-e2e.yml) builds with the bundled
syntax packages and runs [memory.swift](../scripts/e2e/memory.swift) on a runner
with a graphical session. The harness copies a fixed set of repository files to
a disposable Git project. It opens ten tabs, pages and types, finds text, switches
tabs, saves and closes tabs, then opens smaller sessions in two more windows. The
standard session is driven through the CLI. For each reading it waits at least 20 s,
then looks for six samples 0.5 s apart within 512 KiB before reporting the footprint.
If samples do not settle by the deadline it reports that fact and the last reading.

| Statistic | Default limit |
|---|---:|
| Median settled physical footprint, first window | 91 MiB |
| Median additional footprint, second window | 10 MiB |
| Median additional footprint, third window | 10 MiB |

The runner normally takes two sessions, or three per build in an interleaved A/B
run. The gate checks the candidate medians, with additional windows counted as
the per-session differences. The limits were calibrated on macOS 15 at 1024×768
and 1×. They are not Retina window budgets. At the same size in points a 2× window
has four times the pixels, so its BGRA drawable takes four times the pixel storage
before any alignment or allocator overhead. Key and background windows can also
retain different numbers of drawables. Compare on the same runner and do not apply
the CI limits directly to Activity Monitor readings on another Mac.

Use `suite=memory` in the GUI workflow for a reproduction. Set `runner` to the
same macOS image when comparing results; the macOS 15 and macOS 26 runners use
different allocators. `memory_compare_ref` requests an A/B run on one runner;
`memory_diagnostics` adds attribution and is not needed for the regular gate.
Inspect the `memory` scenario summary and the uploaded `gui-e2e-artifacts`.

On a disposable macOS GUI session with the release build and isolated environment
above, the corresponding local commands are:

```sh
export RUNNER_TEMP="$run" E2E_VELOCITY="$bin"
scripts/e2e/run.sh build
scripts/e2e/run.sh scenario memory
```

These commands open native windows. Use a test session without a running personal
Velocity instance; the harness can stop existing Velocity processes. For an A/B
run use `E2E_MEMORY_LAUNCHERS="before=$before,after=$bin"` with absolute paths to
the two builds. The `--data-dir` and logs used by each session are disposable.

## Bundle memory

Use `suite=bundle` in the GUI workflow, optionally with `memory_compare_ref`.
The workflow constructs a bundle-shaped folder from pinned npm packages (React
18.3.1, React DOM 18.3.1, Moment 2.30.1, Lodash 4.17.21 and RxJS 7.8.1). This
exercises indexed files, minified JavaScript, TypeScript declarations and ordinary
text files, not the contents of an installed application. To run locally on the
same disposable GUI setup, point `E2E_BUNDLE_DIR` at a comparable test folder:

```sh
E2E_BUNDLE_DIR=/absolute/path/to/fixture.app E2E_BUNDLE_CYCLES=3 \
    scripts/e2e/run.sh scenario bundlemem
```

[bundle_memory.swift](../scripts/e2e/bundle_memory.swift) settles a first window
with unsaved text so the folder opens in a second window. After the folder window
settles, it closes that window and samples the footprint at 2, 5, 10, 30, 60 and
90 s. The report includes growth over the starting window, reclaimable memory,
malloc zone in-use and fragmented bytes, and drawable information. Compare the
open peak and the post-close trend separately. Pages that remain reserved or are
reclaimable are not the same as a growing live heap. The scenario checks that its
windows open and close but **has no footprint limit**. The separate headless
`memory_soak_project_bundle_add_close_returns_to_baseline` test does enforce
heap limits on a synthetic project: 26 MiB peak growth, 3 MiB after close and
pressure trim, and 1 MiB growth over the first close on later cycles. It does
not exercise a native window.

## Startup and presentation

Use `perf_startup` for model and first-scene work, and the GUI workflow's
`suite=startup` for actual window and content visibility. Both sides include the
vendored syntax packages. [`startup.swift`](../scripts/e2e/startup.swift)
compares the first visible pixels and first frame that matches the final frame;
read the milestones for window creation, first content, highlighting and the
end of the startup wait. Neither a window-list entry nor a rendered offscreen PNG
is evidence of a frame on the display.

On macOS the prepared launch frame is presented with the window transaction.
A drawable queued separately just after ordering in can be dropped; the first
visible display-link tick presents the frame again. After a visible present the
interactive startup wait is bounded at 250 ms, and input can end it early. A
hidden window can wait up to one second. These are fallback deadlines, not
measured scanout times. A virtual display can omit positive drawable presentation
timestamps altogether; report missing scanout as unavailable.

For more native workloads on a test Mac, `scripts/bench-gui.sh "$bin"` launches
only Velocity and summarizes startup, typing, scrolling, 5,000-line memory and
large-file exercise logs. Prepare its public fixtures with `prepare-perf-corpus.py`
first. Use the reported backing size for scroll comparisons; the script's 4K
targets apply only at 3840×2160 physical pixels. A present-return timestamp is
not a positive drawable `presentedTime`. Read the Velocity columns of the summary;
public figures from other displays or endpoints are not a regression baseline.
The script creates windows and is not part of headless verification.

For a startup comparison against a clear-only AppKit/Metal window, the native
measurement runner can interleave Velocity launches with the small Swift floor.
The floor times a clear drawable, not editor setup. Run only in the same isolated
GUI test session; `--dry-run` shows the Velocity commands without opening windows.

```sh
swiftc -O crates/velocity/scripts/native-floor.swift -o "$run/native-floor"
python3 -B crates/velocity/scripts/measure.py --binary "$bin" --skip-build \
    --only-startup --floor "$run/native-floor" --output-dir "$run/native"
```
