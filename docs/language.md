# Language & Builtins Reference

`toshi-codemode-vm` executes a strict ES2025 JavaScript subset with erasable TypeScript syntax annotations, parsed and semantically checked via `oxc_parser` and `oxc_semantic`.

## Script Compilation Modes

By default (`CompileOptions::implicit_async_body = true`), scripts are wrapped in an implicit `async` function body so top-level `await` and top-level `return` work directly without boilerplate.

Erasable TypeScript syntax (`typescript = true`) is stripped during compilation: type annotations, `as T`, `satisfies T`, `interface`, `type` aliases, generic parameters `<T>`, and non-null assertions `!`.

### Static Tool Pre-Flight

When a host provides `CompileOptions::known_tools`, compilation validates statically referenced `tools.*` / `tools.mcp.*` call targets against that allowlist before execution begins.

## Supported Syntax

- **Declarations & scopes:** `const`, `let`, `var`, block scoping, per-iteration `for (let ...)` closure capture, object and array destructuring (defaults and rest `...`), spread (`...arr`, `{ ...obj }`).
- **Functions & async:** function declarations and expressions, arrow functions, closures/upvalues, default and rest parameters, `async` functions, `await`, top-level `return`.
- **Control flow:** `if`/`else`, ternary `?:`, `switch`/`case`/`default`, `for`, `for..in`, `for..of`, `while`, `do..while`, `break`/`continue` (including labeled loops), `try`/`catch`/`finally`, `throw`.
- **Operators:** arithmetic, bitwise, logical (`&&`, `||`, `??`, `&&=`, `||=`, `??=`), optional chaining (`?.`, `?.()`, `?.[i]`), strict and loose equality (`===`, `!==`, `==`, `!=`), `typeof`, `in`, `instanceof`, unary operators, template literals.

## Frozen Standard Builtins

Intrinsic constructors, namespaces, and prototype tables are implemented in Rust and frozen — they cannot be mutated by guest scripts, preventing prototype pollution. By contrast, `globalThis` itself is a mutable per-run object holding run-scoped globals (host-injected bindings and properties assigned by the script).

| Namespace / Type | Supported APIs |
| --- | --- |
| `Object` | `assign`, `create`, `entries`, `fromEntries`, `getOwnPropertyDescriptor`, `getOwnPropertyNames`, `groupBy`, `hasOwn`, `hasOwnProperty`, `is`, `keys`, `values` |
| `Reflect` | `ownKeys` |
| `Array` | `from`, `isArray`, `of`, `at`, `concat`, `copyWithin`, `entries`, `every`, `fill`, `filter`, `find`, `findIndex`, `findLast`, `findLastIndex`, `flat`, `flatMap`, `forEach`, `includes`, `indexOf`, `join`, `keys`, `lastIndexOf`, `map`, `pop`, `push`, `reduce`, `reduceRight`, `reverse`, `shift`, `slice`, `some`, `sort`, `splice`, `toReversed`, `toSorted`, `toSpliced`, `unshift`, `values`, `with` |
| `String` | `fromCharCode`, `fromCodePoint`, `raw`, `at`, `charAt`, `charCodeAt`, `codePointAt`, `concat`, `endsWith`, `includes`, `indexOf`, `lastIndexOf`, `match`, `matchAll`, `padEnd`, `padStart`, `repeat`, `replace`, `replaceAll`, `search`, `slice`, `split`, `startsWith`, `substring`, `toLowerCase`, `toUpperCase`, `trim`, `trimEnd`, `trimStart` |
| `Number` | `isFinite`, `isInteger`, `isNaN`, `isSafeInteger`, `parseFloat`, `parseInt`, `toFixed`, `toString` |
| `Math` | `abs`, `acos`, `acosh`, `asin`, `asinh`, `atan`, `atanh`, `atan2`, `cbrt`, `ceil`, `clz32`, `cos`, `cosh`, `exp`, `expm1`, `floor`, `fround`, `hypot`, `imul`, `log`, `log1p`, `log2`, `log10`, `max`, `min`, `pow`, `random` (seeded), `round`, `sign`, `sin`, `sinh`, `sqrt`, `tan`, `tanh`, `trunc`; constants: `E`, `LN10`, `LN2`, `LOG2E`, `LOG10E`, `PI`, `SQRT1_2`, `SQRT2` |
| `Date` | `now` (host clock / replay journal), `parse`, `UTC`, `getTime`, `getTimezoneOffset`, `getUTC*`, `toISOString`, `toJSON`, `toString`, `toUTCString`, `valueOf` |
| `JSON` | `parse`, `stringify` (cycle-safe, fuel- and byte-budgeted) |
| `RegExp` | Literals and `new RegExp(pattern, flags)` with `g`, `i`, `m`, `s`, `u`, `y`; named capture groups; `.test`, `.exec`, `.source`, `.flags`. Uses BurntSushi `regex` by default; bounded lookaround requires the `lookaround-regex` feature. |
| `Promise` | `new Promise`, `resolve`, `reject`, `withResolvers`, `all`, `allSettled`, `race`, `any`, `.then`, `.catch`, `.finally` |
| `Map` / `Set` | `Map`: `get`, `set`, `has`, `delete`, `clear`, `keys`, `values`, `entries`, `forEach`. `Set`: `add`, `has`, `delete`, `clear`, `keys`, `values`, `entries`, `forEach`, `union`, `intersection`, `difference`, `symmetricDifference`, `isSubsetOf`, `isSupersetOf`, `isDisjointFrom`. |
| `Uint8Array` | Byte-budgeted typed byte arrays with `length`, `byteLength`, `byteOffset`, `slice`, `subarray`, `fill`, `set`, indexing, and iteration. |
| `URL` / `URLSearchParams` | `URL.canParse`, `toJSON`, `toString`; `URLSearchParams`: `append`, `delete`, `entries`, `forEach`, `get`, `getAll`, `has`, `keys`, `set`, `sort`, `toString`, `values`. |
| Encoding & cloning | `TextEncoder`, `TextDecoder`, `encodeURI`, `decodeURI`, `encodeURIComponent`, `decodeURIComponent`, `atob`, `btoa`, `structuredClone` (iterative and byte-budgeted). |
| Errors & diagnostics | `Error`, `TypeError`, `RangeError`, `SyntaxError`, `ReferenceError`, `URIError`, `AggregateError`, host `ToolError` (`stack` is a special non-enumerable property that is readable, writable, and deletable, while `name`, `message`, `kind`, `step`, and optional `meter` are ordinary own enumerable properties), `console.{log,info,warn,error}`. |
| Host & session globals | Mutable, isolated per-run `globalThis` (separate from frozen intrinsics), persistent JSON `state` (with per-key provenance labels), `codemode.define(name, fn)` for persistent helper functions, and `tools.*` / `tools.mcp.*` bridges. |

## Byte arrays and strings

`Uint8Array.prototype.subarray` returns a bounded view of the same bytes. Writes are visible through overlapping views, and `byteOffset` is relative to the original buffer. `ByteBudget` charges the buffer once while any view is live. `slice` makes an independent copy with `byteOffset` `0`.

The VM stores strings as valid UTF-8. Isolated UTF-16 surrogates produced by string operations become `U+FFFD` (the replacement character). Lengths and indices use UTF-16 code units, but repeated searches after an empty regex or string match advance by one Unicode scalar, never splitting an astral character's surrogate pair.

## Unsupported & Rejected Constructs

The following are intentionally excluded and rejected at compile time (or omitted from the global surface):

- `with`, `debugger`, sloppy mode (`"use strict"` semantics always apply).
- `class` declarations and expressions, private fields (`#x`), accessor properties (`get`/`set`).
- Generators (`function*`/`yield`) and `for await..of`.
- `using` declarations, decorators, `BigInt` literals.
- Non-erasable TypeScript: `enum`, `namespace`, `module`.
- Module syntax in inline scripts: `import`, `export`, `export default`, dynamic `import()`.
- `Proxy`, `Object.defineProperty`, `Object.setPrototypeOf`, `__proto__` mutation.
- `new Function`, `Intl`, `WeakMap`/`WeakSet`/`WeakRef`.
- Ambient OS, filesystem, process, network, or timer APIs (`fs`, `process`, `fetch`, `setTimeout`).

## Opt-In Indirect `eval()`

Indirect `eval()` is compiled out unless the crate is built with `--features indirect-eval`, and even then remains disabled unless the host explicitly sets `VmConfig::allow_eval = true` (default `false`). When enabled:

- Evaluated code runs inside the same arena, `ByteBudget`, `FuelBudget`, and `max_call_depth`.
- Strings carrying `Label::UNTRUSTED_EXTERNAL` or `Label::SECRET` provenance are refused.
- `new Function(...)` remains disabled regardless of `allow_eval`.
- `codemode.define(name, fn)` is the preferred way to persist reusable helpers across runs because it compiles and validates standalone helper source directly.
