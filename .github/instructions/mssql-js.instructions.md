---
description: "Use when modifying the NAPI-RS native addon or TypeScript wrapper under mssql-js/."
applyTo: "mssql-js/**"
---

# mssql-js Instructions

Crate-specific rules for `mssql-js/` (NAPI-RS addon + TypeScript wrapper). Follow repository-wide
conventions in [copilot-instructions.md](../copilot-instructions.md).

## Architecture & FFI Boundaries

- Keep TDS protocol, TLS, authentication, and token parsing in `mssql-tds`; `mssql-js` exposes
  `#[napi]` bindings (`Arc<Mutex<TdsClient>>`) and a thin TypeScript wrapper under `lib/`.
- Never block the Node.js event loop on synchronous network I/O; bridge async `mssql-tds` calls
  through NAPI-RS async tasks / Tokio runtime (`napi` `tokio_rt` feature).
- Avoid panics across the N-API boundary; convert `mssql-tds` errors cleanly into `napi::Error`.
- When native validation distinguishes an empty argument from an omitted one, can the JavaScript
  wrapper or N-API erase that distinction? Test both through the public JS API, asserting the
  rejection reason and any server state the rejected operation must preserve.
- Keep per-row / per-column conversions minimal (prefer binary/typed row transfer paths such as
  `binary_row_writer.rs` over temporary JS allocations on hot loops).
- Note package-facing READMEs under `mssql-js/npm/*/README.md` require absolute links when updated.

## Build, Lint & Test

From `mssql-js/` (package manager pinned by `packageManager` in `mssql-js/package.json`):

```powershell
yarn build          # NAPI-RS native addon + generated .d.ts (or yarn build:debug)
yarn buildapi       # TypeScript compilation (tsc)
yarn test           # tsc + AVA test suite
yarn lint           # ESLint (--max-warnings=0)
yarn format:check   # Prettier check
```

From the repository root, also run `cargo bfmt` and `cargo bclippy` to validate the Rust crate.
