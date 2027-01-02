# Architecture & Embedding Guide

`toshi-codemode-vm` is a standalone, pure-Rust (`#![forbid(unsafe_code)]`) JavaScript/TypeScript execution engine designed to run inside multi-session host daemons without C FFI, ambient OS access, or executor lock-in.

## Repository Layout

```text
crates/toshi-codemode-vm/   # Public library crate (#![forbid(unsafe_code)])
├── src/
│   ├── lib.rs              # Public API facade & crate-level #![forbid(unsafe_code)]
│   ├── budget.rs           # ByteBudget (try_reserve), FuelBudget, default resource caps
│   ├── error.rs            # CompileError, RuntimeError, VmError
│   ├── compiler.rs         # Pre-parse syntax guard + oxc_parser / oxc_semantic frontend
│   ├── compiler/           # Static known_tools check & AST-to-bytecode lowering
│   ├── bytecode.rs         # Compact bytecode chunk, constants, opcodes, source locations
│   ├── bytecode/link.rs    # Linking compiled helpers and dynamically evaluated snippets
│   ├── arena.rs            # u32-indexed arena + mark-sweep GC under ByteBudget
│   ├── value.rs            # Internal VM value representation
│   ├── host.rs             # Public Value, Label, LabeledValue, HostObject, BlobHandle
│   ├── host/               # FileView, SearchHits, SearchHit, DiffResult
│   ├── nursery.rs          # CallNursery, EffectClass, CallDisposition, WaitSet, DrainReport
│   ├── regex_engine.rs     # Linear-time BurntSushi regex + optional bounded lookaround
│   ├── regex_engine/       # Budgeted matcher, search meter, JS pattern normalizer, lookaround fallback
│   ├── vm.rs               # VmConfig, StepResult trampoline, host API
│   └── vm/                 # Builtins, promises, tasks, session, snapshot, diagnostics, IO bridging
└── tests/
    └── integration.rs      # Single integration test binary organized by subsystem module

tests/conformance/          # Conformance, Test262 subset, synthetic corpus, Criterion benches
fuzz/                       # Standalone cargo-fuzz targets & counting-allocator conservation test
```

## Daemon-Safety & Resource Guarantees

Every untrusted script runs inside hard, caller-configurable bounds:

1. **Zero `unsafe`:** `#![forbid(unsafe_code)]` is enforced at both workspace and crate level. The counting-allocator test (`fuzz/tests/budget_conservation.rs`) lives outside the root workspace so its `#[global_allocator]` never relaxes that guarantee.
2. **Pre-parse syntax bounds:** Before invoking `oxc_parser`, `compiler.rs` scans nesting depth, flat left-associative expression chains, and non-string structural complexity so adversarial inputs cannot overflow the embedding thread's stack.
3. **Byte-budgeted allocations (`ByteBudget`):** Dynamic allocations inside the arena, strings, collections, `Uint8Array`, `JSON.stringify`, regexes, and snapshot encoder charge `ByteBudget` (default `64 MiB`) and fail cleanly with `VmError::OutOfMemory` instead of aborting the host process.
4. **Deterministic CPU bounds (`FuelBudget` & `cpu_budget`):** Loops, call frames, and linear builtins (`repeat`, `join`, `JSON.stringify`, string/regex scans) consume `FuelBudget` (default `50_000_000`). A regex search pays for all the text left. Repeated searches over large text (`/g`, `split`, an `exec` loop) can pay less: an estimate from the text each one reads and the size of the pattern. Optional `VmConfig::cpu_budget` bounds elapsed time across active execution slices while excluding host waits.
5. **Stackless execution:** JS calls, `async`/`await` suspensions, array/string callbacks, and `structuredClone`/`JSON.stringify` traversals run on explicit VM stacks bounded by `max_call_depth` (default `128`), never via unbounded native Rust recursion.
6. **Bounded console capture:** `console.*` output is capped at `max_console_bytes` (default `64 KiB`) and stops formatting nested containers past depth 64 to prevent stack overflows and runaway output.
7. **Deterministic replay hooks & suspension limit:** Hosts control `rng_seed` and `clock_ms` via `VmConfig`. `Date.now()` defaults to `SystemTime::now()` unless a deterministic `clock_ms` callback is configured. Optional `VmConfig::max_suspensions` bounds the number of host-work suspensions per run.

## Execution Lifecycle

Hosts typically construct a reusable `BaseImage` holding immutable `VmConfig` and optional policy hooks, then call `image.spawn()` per run. Each `Vm` owns an isolated arena, `ByteBudget`, and `CallNursery`; mutable session data is never shared across clones.

Driving `vm.step()` yields one of four `StepResult` variants:

- `StepResult::Yielded` — cooperative fuel slice boundary; call `step()` again.
- `StepResult::Suspended(WaitSet)` — the script is awaiting host work (`to_dispatch`, `to_cancel`, `draining`), holding zero parked OS threads. Reply with resolved or rejected call results and continue stepping.
- `StepResult::Completed(Outcome)` — normal completion with JSON return value, captured console entries, updated per-key `state` entries, provenance labels, and `DrainReport`.
- `StepResult::Failed(FailureReport)` — uncaught runtime failure (or resource stop once a host call has been registered, with `resource_error: Some(...)` so `CallNursery` can finish draining) with typed error, stack trace (when available), console output, and `DrainReport`. Compile errors from `compile_script` and budget/resource errors before any host call is registered may return `Err(VmError)` directly rather than `StepResult::Failed(FailureReport)`.

## Structured Concurrency (`CallNursery`)

Every pending host invocation is registered in `CallNursery` with an authoritative `EffectClass` provided by the host:

| `EffectClass` | Meaning | On sibling failure / exit |
| --- | --- | --- |
| `PureRead` | Side-effect-free read, search, or stat | Cancelled immediately (`Cancelled`) |
| `Ask` | Interactive human confirmation or prompt | Cancelled immediately (`Cancelled`) |
| `Mutating` | Local filesystem or state mutation | Bounded quiesce drain (`Completed`, `Failed`, or `OutcomeUnknown`) |
| `Exec` | Shell or subprocess execution | Bounded quiesce drain |
| `Network` | Outbound network or remote MCP call | Bounded quiesce drain |
| `Spawn` | Subagent or background task creation | Bounded quiesce drain |

Calls that have not yet been dispatched when a run aborts are discarded immediately as `CallDisposition::NeverDispatched`. Every exit path returns a `DrainReport` detailing final dispositions so hosts never silently lose track of in-flight mutations.

## Zero-Copy `HostObject` Handles

`host::Value::HostObject(Arc<dyn HostObject>)` exposes large read-only host data to scripts without copying megabytes into the JS heap or double-encoding JSON:

- `FileView` — shared `Arc<str>` backing with budgeted `.slice()`, `.lines()`, `.numbered()`, `.grep()`, and raw text access.
- `SearchHits` — immutable slice of `SearchHit` entries with `.len()`, `.get()`, `.take()`, and budgeted `.files()`.
- `DiffResult` — structured path, `changed` flag, hunks, and diagnostics.
- `BlobHandle` — opaque session-scoped binary handle.

Plain JSON types (`Undefined`, `Null`, `Bool`, `Number`, `String`, `Array`, `Object`) convert directly at host boundaries.

## Provenance Labels & Policy Hooks

Every `LabeledValue` carries a compact 2-bit `Label` bitmask:

- `Label::TRUSTED_LOCAL` (`0b00`) — local trusted data (workspace files, local diagnostics, trusted metadata).
- `Label::UNTRUSTED_EXTERNAL` (`0b01`) — external or untrusted inputs (web content, remote APIs).
- `Label::SECRET` (`0b10`) — credentials or sensitive secret material.

Labels propagate monotonically via bitwise OR across primitive operations (concatenation, slicing, template interpolation, `JSON.stringify`), while container properties, array elements, and per-key `StateEntry` values keep independent labels so mixing local and external data does not needlessly taint unrelated fields.

Once a run observes secret data, `Session` latches `has_read_secret`. Hosts can attach either:

- `LabelPolicy` (`fn(&str, EffectClass, Label) -> bool`) for lightweight label-only checks, or
- `CallPolicy` (receiving `ToolCallPolicyRequest { tool, effect, args, args_label, has_read_secret }`) to veto sensitive dispatches before a call enters the nursery.

## Optional Features & Snapshots

- **`snapshots` (default):** Encodes versioned, portable replay checkpoints using `minicbor` when `VmConfig::record_snapshots` is enabled. Snapshots store validated source code, saved `state`/global entries (with their provenance labels), and the ordered external reply journal rather than raw PCs or arena pointers. Replay never re-dispatches host calls. Treat snapshot blobs as confidential and integrity-sensitive data, matching the source code and host replies they contain.
- **`lookaround-regex`:** Adds bounded lookahead/lookbehind support via `fancy-regex` while keeping BurntSushi `regex` as the default $O(n)$ engine.
- **`indirect-eval`:** Compiles in sandboxed indirect `eval()`. Still disabled unless the host explicitly sets `VmConfig::allow_eval = true`.

## Dependency Policy

`deny.toml` enforces the core isolation boundaries across all features:

- Pure safe Rust only: C/C++ JS/Lua engines (`rquickjs`, `rquickjs-sys`, `v8`, `mlua`) and `tree-sitter` are denied.
- Executor-agnostic core: `tokio` and `async-std` are denied so callers can drive `StepResult` on any runtime.
- No direct network I/O inside the VM: `reqwest` and `hyper` are denied.
- Allowed registries: crates.io only; wildcard versions denied.
