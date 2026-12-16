# R56 — Options file permanent waiver + port-reject process legs

Date: 2026-12-16. Base commit `1b1c4dd`.

`options.test.ts` is a pure sync schema unit
(`Schema.decodeUnknownOption(ServerOptions)`, imports only the schema;
no HTTP, no server SUT in path). Leg split:

| Leg | Rust status |
|---|---|
| port `0` accept | Done: ephemeral bind + bound port in `/api/info` (`options_schema`) |
| port `-1` / `65536` reject | Done: in-crate units (`src/options.rs`) + **new process-level legs** in `options_schema` (exit code 2 pre-bind) |
| `app{name,version,channel}` | Partial: `version` via env → `/api/info.version`; `name`/`channel` absent from Rust `/api/info` (not claimed) |
| `events.persist` | No Rust counterpart (events always stored; not claimed) |
| `cors` | Behavior covered (materialized config → preflight ACAO, `official_config`); `undefined`-vs-`[]`/string-reject decode semantics diverge (Rust tolerant) |
| embedder `fetch` identity | JS-only by definition (function identity unserializable); behavior shipped via r52 reverse bridge |

Hidden-CLI `__options-decode` mode was assessed and rejected: M
effort, adds a test-only surface to the production binary, and buys
zero wire behavior — the fetch-identity leg would still be JS-owned
(sentinel pre-classification + reattach), so "Rust-served" would
overstate it. Formalized as permanent waiver (option b, matching the
r53 waiver pattern); `scripts/official-full.sh` row updated. This
closes the last deferred NOT-RUN file: all 9 remaining NOT-RUN files
are documented permanent waivers (event-feed, sse-failure, space-store,
pty-socket, pty-socket.property, machine-link, workerd-machine-link,
workerd, options), each with its wire/unit-covered legs named.

## Verification

- `cargo test --locked --test official_experimental -- options_schema`: passes incl. new exit-2 legs.
- `cargo test --locked --tests`: **1810 passed / 0 failed / 5 ignored**
  (`/tmp/opencode/r56a-cargo-tests.log`).
- Full runners, exit 0 each: A **64/64**, B **42/42**, C **77/77**
  (`/tmp/opencode/r56a-a.log`, `r56a-b.log`, `r56a-c.log`).
- `scripts/official-full.sh --check`: OK (69 = 69).
