# `toshi-codemode-vm`

A pure-Rust, `#![forbid(unsafe_code)]`, executor-agnostic JavaScript and TypeScript execution VM built on `oxc_parser` for AI agent Code Mode.

## Design Pillars

- **Pure Safe Rust & Daemon-Safe Budgets:** `#![forbid(unsafe_code)]`, explicit `ByteBudget` (`try_reserve`-only allocations), `FuelBudget`, and bounded stackless execution frames so untrusted scripts cannot panic, stack-overflow, or OOM-abort a multi-session host process.
- **`oxc_parser` + `oxc_semantic` Frontend:** Parses strict ES2025 JavaScript and erasable TypeScript annotations with full lexical scope analysis and clear compile-time diagnostics.
- **Stackless `StepResult` Trampoline:** Suspends cleanly on async host tool calls and long-lived human approvals (`StepResult::Suspended(WaitSet)`) with zero parked OS threads and no runtime lock-in (`tokio`-free core).
- **Structured Concurrency (`CallNursery`):** Tags every pending host call with an `EffectClass` (`PureRead`, `Mutating`, `Exec`, `Network`, `Spawn`, `Ask`), cancelling queued/read calls immediately on sibling failure while observing active mutations through a bounded quiesce barrier.
- **Zero-Copy Typed `HostObject`s:** Exposes immutable host handles (`FileView`, `BlobHandle`, and custom `HostObject` implementations) directly to scripts without copying megabytes across serialization boundaries.
- **Linear-Time `RegExp`:** Backed by Rust's BurntSushi `regex` engine by default for guaranteed $O(n)$ matching without catastrophic backtracking (ReDoS).
- **Per-Value 2-Bit Provenance Labels:** Tracks `TRUSTED_LOCAL`, `UNTRUSTED_EXTERNAL`, and `SECRET` labels per value and per container entry.

## Status

Early active development (`v0.1.0-dev`).

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
