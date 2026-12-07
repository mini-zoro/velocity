## What changed

<!-- One or two sentences. Link the issue it closes, if any. -->

## Testing

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets --locked -- -D warnings`
- [ ] `cargo test --workspace --locked --release`
- [ ] Hot-path changes include before/after numbers (`--headless-perf-*`, `scripts/bench-gui.sh`)

## Checklist

- [ ] The change follows the clean-room policy in [CONTRIBUTING.md](../CONTRIBUTING.md).
- [ ] User-visible behavior is documented (`docs/settings.md`, `docs/parity.md`, `docs/behavior.md`, `docs/architecture.md` as applicable).
- [ ] No telemetry or new network access was added without discussion.
- [ ] New tests cover the behavior, including the edges the change can break.

## Notes for reviewers

<!-- Anything that needs a decision, a native check on a real Mac, or a follow-up. -->
