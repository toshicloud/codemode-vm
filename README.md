# `toshi-codemode-vm`

A pure-Rust, `#![forbid(unsafe_code)]`, executor-agnostic JavaScript and TypeScript execution VM built on `oxc_parser` for AI agent Code Mode.

## Design Pillars

- **Pure Safe Rust & Daemon-Safe Budgets:** `#![forbid(unsafe_code)]`, explicit `ByteBudget` (`try_reserve`-only allocations), `FuelBudget`, active `cpu_budget`, pre-parse syntax depth/complexity bounds, and stackless execution frames so untrusted scripts cannot panic, stack-overflow, or OOM-abort a multi-session host process.
- **`oxc_parser` + `oxc_semantic` Frontend:** Parses strict ES2025 JavaScript and erasable TypeScript annotations with full lexical scope analysis, optional static `known_tools` pre-flight validation, and clear compile-time diagnostics.
- **Stackless `StepResult` Trampoline:** Suspends cleanly on async host tool calls and long-lived human approvals (`StepResult::Suspended(WaitSet)`) with zero parked OS threads and no runtime lock-in (`tokio`-free core).
- **Structured Concurrency (`CallNursery`):** Tags every pending host call with an `EffectClass` (`PureRead`, `Mutating`, `Exec`, `Network`, `Spawn`, `Ask`), cancelling queued and side-effect-free read calls immediately on sibling failure while observing active mutations through a bounded quiesce barrier.
- **Zero-Copy Typed `HostObject`s:** Exposes immutable host handles (`FileView`, `SearchHits`, `DiffResult`, `BlobHandle`, and custom `HostObject` implementations) directly to scripts without copying megabytes across serialization boundaries.
- **Linear-Time `RegExp`:** Backed by Rust's BurntSushi `regex` engine by default for guaranteed $O(n)$ matching without catastrophic backtracking (ReDoS), with optional bounded lookaround via `fancy-regex`.
- **Raw Heredoc Preprocessor (`heredoc`):** Expands `// @input: <ident> <<'TAG'` blocks into mutable `let` bindings. A bare `TAG` line takes precedence; `// TAG` closes the block only if no bare tag follows. Separate `inputs` maps still produce `const` bindings. Both forms use JSON escaping and hoist top-level bindings while preserving line numbers.
- **Per-Value 2-Bit Provenance Labels:** Tracks `TRUSTED_LOCAL`, `UNTRUSTED_EXTERNAL`, and `SECRET` labels per value and per container entry, with a monotonic `has_read_secret()` latch and host `CallPolicy` / `LabelPolicy` hooks.

## Quickstart

```rust
use serde_json::json;
use toshi_codemode_vm::{StepResult, Vm, VmConfig, compile_script};

let config = VmConfig::default();
let program = compile_script("const xs = [1, 2, 3]; return xs.map(x => x * 2);", &config.compile)?;
let mut vm = Vm::new(config);
vm.load(program);
let out = loop {
    match vm.step()? {
        StepResult::Yielded => continue,
        StepResult::Completed(out) => break out,
        other => panic!("unexpected step result: {other:?}"),
    }
};
assert_eq!(out.value, json!([2, 4, 6]));
```

Reuse a [`BaseImage`] across calls to share immutable realm configuration and policy hooks while keeping every run's heap and session state isolated.

## Cargo Features

| Feature | Default | Description |
| --- | --- | --- |
| `snapshots` | Yes | Enables versioned replay checkpoints via `minicbor`. Set `VmConfig::record_snapshots = true` to retain the reply journal required to snapshot suspended runs. |
| `lookaround-regex` | No | Adds bounded lookahead/lookbehind fallback via `fancy-regex` for patterns outside the linear-time `regex` subset, with a 256 KiB input limit. |
| `indirect-eval` | No | Compiles in sandboxed indirect `eval()`. Still disabled at runtime until the host sets `VmConfig::allow_eval = true`; `UNTRUSTED_EXTERNAL` and `SECRET`-tainted strings are always refused. |

## Documentation

- [Architecture & Embedding Guide](docs/architecture.md) — module map, budgets, `StepResult` lifecycle, `CallNursery`, zero-copy `HostObject`s, provenance labels, snapshots, and dependency policy.
- [Language & Builtins Reference](docs/language.md) — supported ES2025/TypeScript subset, frozen standard builtins, compile-time rejections, static tool checking, and `eval()` semantics.

## Development & Verification

```sh
cargo nextest run --workspace --no-tests=pass
cargo nextest run -p toshi-codemode-vm --all-features --no-tests=pass
cargo nextest run -p toshi-codemode-vm --no-default-features --no-tests=pass
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check all
cargo test --doc
RUSTDOCFLAGS="-D warnings" cargo doc -p toshi-codemode-vm --all-features --no-deps
cargo check --manifest-path fuzz/Cargo.toml --all-targets
cargo test --manifest-path fuzz/Cargo.toml --test budget_conservation
cargo bench -p toshi-codemode-vm-conformance
```

`tests/conformance/` contains the conformance suite, synthetic regression corpus, and Criterion benchmarks (`vm`). `fuzz/` is excluded from the root workspace so libFuzzer dependencies and the counting-allocator test (`budget_conservation`) stay isolated from `#![forbid(unsafe_code)]` on the library crate.

## Status

Early active development (`v0.1.0-dev`).

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
