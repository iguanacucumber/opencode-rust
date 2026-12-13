# R42 — PTY VT checkpoint: exact-bytes feasibility (research only)

Scope: docs only, plus scratch probes under `/tmp/opencode/r42-vt/`
(no repository dependency changes). Base HEAD `a29c5a5`; line cites
are `git show HEAD:…` (the worktree moved under concurrent rounds).
All probe builds: `flock -w 1800 /tmp/opencode/cargo-bench.lock env
CARGO_BUILD_JOBS=2 nice -n 10 cargo …`, release profile mirroring the
repo (`opt-level=3`, fat LTO, `codegen-units=1`, `panic="abort"`,
`strip=true`), rustc 1.100.0. No Zig on this host (`zig: command not
found`) — that fact is load-bearing below.

## Verdict

**Segment-equivalent adoptable; byte-identical deferred.**

- Byte-identical upstream checkpoints require the *same libghostty
  revision* (`ab0b9da…`, §2) built via Zig and driven through the
  upstream FFI formatter options. Every crates.io ghostty wrapper
  either pins a different ghostty revision, declares MSRV ≥ 1.90
  (repo floor: `rust-version = "1.89"`, `Cargo.toml:5`), or both.
  Vendoring upstream's FFI module verbatim would break
  `unsafe_code = "forbid"` (`Cargo.toml:48`) and import a
  build-time `git fetch` + Zig 0.16 build. No honest subset of
  "just add the crate" reaches byte-identical output today.
- A *semantically equivalent* checkpoint is cheap: the wire value is
  a VT byte stream that the client replays into a fresh ghostty-web
  terminal (§2), so any emitter that reproduces the visible screen,
  styles, cursor, and main modes is functionally interchangeable.
  `alacritty_terminal` 0.26.0 + a ~100-line hand-written VT repaint
  (probe-proven) does this for **+152 KiB** binary, MSRV 1.85,
  Apache-2.0, pure Rust. That closes the user-visible half of
  r36 §4 gap 4 (colors/cursor/alt-screen survive reconnect) while
  the byte-exact half stays an explicitly named waiver.
- `rio-vt` 0.5.32 (the only other pure-Rust candidate with a
  built-in VT formatter) is rejected: **+1.15 MiB**, no declared
  MSRV, weekly version churn, formatter emits no modes/tabstops/
  scroll-region, and no reflow on resize-grow (§4).

## 1. Current state at HEAD

Checkpoint minting is `base64(snapshot_text(screen))` —
`snapshot_checkpoint_base64` (`src/pty_ws.rs:3066`, empty text →
`""`), where `snapshot_text` (`src/pty_ws.rs:7055`) is lossy UTF-8 +
ANSI-strip + CR-overwrite projection of the retained 2 MiB replay
ring. There is no emulator anywhere in the hub; escape sequences are
*deleted*, so colors, cursor addressing, erase, and alt-screen have
no effect on the projected text (documented at `pty_ws.rs:6917` ff.).

Mint sites (all replaced by one emulator-backed call in §6):

| Site (HEAD) | Wire field |
|---|---|
| `PtyHandle::attach_control`, `pty_ws.rs:849` | `resized.checkpoint_base64` |
| `PtyHandle::attach_resize`, `pty_ws.rs:879` | `resized.checkpoint_base64` |
| `DaemonServer::own_snapshot`, `pty_ws.rs:3597` | protocol-9 `snapshot.checkpoint_base64`, cursor hard-coded `{0,0}` |
| `PersistentPtyHub::snapshot`, `pty_ws.rs:2835-2845` | `checkpoint` (stored override wins, else fallback), cursor hard-coded `{x:0,y:0}` |
| `persistent_daemon_snapshot`, `routes_misc.rs:6294` | same fallback re-implemented inline |
| snapshot route fallback, `routes_misc.rs:7190` | same |

Upstream assertions are shape-only, so all of this passes today:
`persistent-pty.test.ts:408-414` (string; base64-decodes to > 0
bytes with content) and `:882` (resized checkpoint is a string).
No upstream test asserts exact VT bytes anywhere.

## 2. What upstream actually sends

Upstream's daemon is the in-tree Rust crate
`packages/process-daemon` (`opencode-pty` 0.6.0, protocol 9). The
checkpoint is **not a serialized struct**: it is a VT *byte stream*
synthesized by libghostty's formatter, designed to be written into a
fresh terminal to recreate state.

- **Native build.** `build.rs` shallow-fetches ghostty at the pinned
  `ghostty-revision` (`ab0b9da9e88fcb4b0533a1854e84628f663930af`),
  verifies headers match the bindgen-0.72.1 declarations in
  `src/ghostty/ffi.rs:3`, builds with **Zig 0.16.0**
  (`zig build -Demit-lib-vt=true -Dapp-runtime=none`), and links
  `libghostty-vt.a` statically. Package declares
  `links = "ghostty-vt"`, `rust-version = "1.90"`.
- **Feed.** One actor thread per terminal owns the libghostty
  `Terminal` (`!Send` by construction, `PhantomData<Rc<()>>`,
  `src/ghostty/mod.rs:36`). Each output chunk: `replay.append()`
  then `terminal.vt_write(bytes)` (`src/service.rs:1232`); parser
  query-responses are forwarded to the PTY writer queue
  (`forward_replies`). `max_scrollback` = replay capacity, 2 MiB.
- **Format.** `format_terminal(terminal, Format::Vt)`
  (`src/service.rs:1953`) calls `ghostty_formatter_format_alloc`
  with `GHOSTTY_FORMATTER_FORMAT_VT` and these options
  (`src/ghostty/mod.rs:340-367`): `unwrap=false`, `trim=true`,
  `palette=false`, and — for a full-terminal format —
  `modes`, `scrolling_region`, `tabstops`, `pwd`, `keyboard`,
  `screen.{style,hyperlink,protection,kitty_keyboard,charsets} =
true`; `screen.cursor=false`. The result is then run through
  `String::from_utf8_lossy` and a cursor-positioning suffix is
  **appended by the daemon**:
  `\x1b[{cursor_y+1};{cursor_x+1}H` (tabstop restoration inside the
  formatter moves the cursor, hence the fix-up — see the upstream
  test `checkpoint_restores_cursor_and_tabstops`, `service.rs:3005`).
- **Wire.** `base64::STANDARD.encode(checkpoint)` for both
  `snapshot` and post-resize `resized` events
  (`src/daemon/server.rs:504-509, 692-693`), after
  `terminal.resize()` has been applied in the same actor command
  (`service.rs:1307, 1386` — resize-then-format ordering).
- **Version markers: none in the payload.** No magic header, no
  format-version byte. Compatibility epoch = the ghostty revision
  pin + protocol-9 framing (`ProtocolVersion = 9`,
  `packages/core/src/persistent-pty/daemon.ts:8`). The bytes are
  lossy-UTF-8 VT text; versioning is entirely implicit in
  libghostty's formatter behavior at that revision.
- **Consumer.** TS decodes base64 to `Uint8Array`
  (`daemon.ts:636`, `index.ts:298`; schema `Snapshot.checkpoint:
Uint8Array`, `packages/schema/src/persistent-pty.ts:47`) and the
  GUI writes it verbatim into ghostty-web:
  `atob(checkpoint)` → `writer.push(bytes)` (`connection.ts:64-67`),
  prefixed with `\x1bc` reset on the resize path. This is why
  semantic equivalence (§5) is sufficient for the client.

Snapshot sibling fields come from the same formatter:
`text = Format::Plain`, `cursor_x/cursor_y` from libghostty
(`service.rs:1906-1917`) — our hard-coded `{0,0}` diverges there too.

## 3. Candidate table

All sizes/MSRV/license via crates.io API + the downloaded crate
sources. "Size" = probe binary delta in §4 where measured, else
crate package size. Geo = format compatibility class (§5).

| Candidate | Ingests raw bytes? | VT emit? | MSRV | License | Added binary | Build needs | Class |
|---|---|---|---|---|---|---|---|
| `alacritty_terminal` 0.26.0 | yes (`Term` + vte `Processor`) | no — hand-roll repaint (probe: ~100 lines) | **1.85 ✓** | Apache-2.0 | **+152,128 B** | none (pure Rust) | semantic-equiv. (visible+styles+cursor+modes we choose to emit) |
| `vte` 0.15.0 (= alacritty_vte) | parser only (`Perform` callbacks, no grid) | no | 1.62.1 ✓ | Apache-2.0 OR MIT | tiny (parser) | none | segment work L: own grid+formatter on top |
| `rio-vt` 0.5.32 | yes (`Crosswords` + `Processor`) | yes (`contents_formatted()`) | **none declared** | MIT | **+1,152,040 B** | none (default features off; pulls regex/flate2/parking_lot/simdutf/rio-graphics…) | semantic-equiv. (visible only), see losses §4 |
| `libghostty-vt` 0.2.2 (uzaaft) | yes (libghostty) | yes (C formatter `FORMAT_VT`) | **1.90 ✗** (0.1.x: 1.93 ✗) | MIT OR Apache-2.0 | wrapper 82 KiB + native lib | Zig + native ghostty via `-sys` crate | byte-identical *only if* sys crate pins `ab0b9da…` — it pins its own release line |
| `ghostty-vt` 0.9.0+ghostty-vt.1.0.1 | yes | yes | **1.96 ✗** | Apache-2.0 | wrapper 122 KiB + native lib | Zig 0.17 + network/source | same revision caveat; gpui-cn fork |
| vendored upstream `src/ghostty/*` + `build.rs` | yes | yes, exact options | 1.90 ✗ (upstream crate) | MIT (ghostty) | full libghostty static | Zig 0.16 + `git fetch` at build time | **byte-identical** (same pin/options) |
| `wezterm-term` (upstream) | yes (`advance_bytes`) | no (screen model only) | unstated | MIT | — | git dep only; not published (maintainer: unstable API) | stale forks exist (`zeughaus-wezterm-term`, `tattoy-…`); model-equiv. + hand-roll |
| `portable-pty` 0.9 (already a dep) | PTY master/child only | no | — | MIT | 0 (in tree) | none | no emulator state to serialize |
| `vtparse`/`termwiz` parsers | parse only | no | varies | MIT/Apache | tiny | none | parser-only, same class as `vte` |

Notes:

- `alacritty_terminal` has no feature to drop its tty/event-loop
  deps (`polling`, `rustix-openpty`, `signal-hook`, `home`, `log`
  compile into the lib even with `default-features=false`); they
  tree-shake out of the binary (hence the small delta) but land in
  `Cargo.lock`. Their current MSRVs (≤ 1.88: `home` 0.5.12 wants
  1.88, `polling` 3.12 wants 1.85) fit 1.89 today — pin exact
  versions à la the existing `snow`/`ed25519-dalek` precedent.
- `rio-vt` published 30 versions since 2026-07-26; API surface used
  here (`Crosswords::contents_formatted`) is days old. Transitive
  declared MSRVs are ≤ 1.78 or absent — "absent" is not evidence of
  ≤ 1.89 compliance, and no 1.89 toolchain exists on this host to
  test with (`rustup toolchain list`: none installed).
- Serde on `alacritty_terminal::Grid` (`serde` feature) serializes
  the *internal* grid as JSON. That is screen-model state, **not**
  wire-compatible: the client expects VT bytes (§2). It must not be
  mistaken for a checkpoint format.

## 4. Scratch probes (`/tmp/opencode/r42-vt/`)

Three mini-crates, identical release profile: `baseline` (samples
only), `rio-probe` (`rio-vt = 0.5.32`, `default-features=false`),
`alac-probe` (`alacritty_terminal = 0.26.0`,
`default-features=false`, + hand-written formatter, feed via
`vte::ansi::Processor`, `scrolling_history = 0`). Outputs saved as
`{rio,alac}-probe-output.txt`.

Binary sizes (stripped, final builds):

| Binary | Bytes | Δ vs baseline |
|---|---|---|
| baseline | 291,648 | — |
| alac-probe | 443,776 | **+152,128** |
| rio-probe | 1,443,688 | **+1,152,040** |

Scenarios fed at 20×5 (fresh terminal per scenario): plain text,
ANSI colors (named/256/RGB, bold), cursor moves, alt-screen active,
alt-screen exited, empty, wide CJK, extras-loss-check
(`ESC[3g` clear tabstops, custom tabstop, scroll-region `ESC[2;4r`,
bracketed-paste `?2004h`, insert `ESC[4h`, tab), resize. Each
scenario: snapshot → feed into a fresh same-size terminal → compare
plain text + cursor.

Results (identical for both probes unless noted):

- **Roundtrip ✓** plain, colors, cursor-moves, wide, empty:
  restored plain text and cursor match the source exactly.
  Examples: colors snapshot from both emitters is byte-identical in
  spirit — `\e[0m\e[2J\e[H\e[0;31mred\e[0m plain …` +
  `\e[0m\e[{y};{x}H\e[?25h` suffix (rio's built-in suffix appends
  cursor CUP + visibility, mirroring upstream's daemon-side append).
- **Alt-screen active:** visible content roundtrips in both. Rio's
  built-in formatter does *not* emit `?1049h` (restored terminal is
  in primary mode — a later `?1049l` from the live stream would
  misbehave). The alac probe formatter emits `?1049h` from
  `TermMode::ALT_SCREEN` and restores the mode correctly.
- **Extras loss (both):** custom tabstops, scroll region lost —
  restored plain differs (`"hi\tX"` source vs `"hi\t X"` /
  `"hi\t      X"` restored; tab re-expands at default stops).
  Cursor still matches. The alac probe additionally re-emits
  insert-mode and bracketed-paste from `TermMode`; rio emits
  neither. Alacritty keeps scroll-region/tabstops in private fields
  with no getters — recovering them needs a fork or accepting the
  loss. Ghostty's formatter emits all of them (`tabstops`,
  `scrolling_region`, `keyboard`, … = true), so this is the main
  semantic gap vs upstream.
- **Resize-grow reflow** (`abcdefghij` at 4×3 → 6×4, upstream's own
  test shape): alacritty → `"abcdef\nghij"` ✓ (matches ghostty's
  expected rows); rio → `"abcdefghij"` on one logical row ✗ (no
  reflow). Resize is on the checkpoint critical path (upstream
  formats *after* resize), so this matters.
- **Resize-shrink anomaly (both):** 20×5 → 6-wide after an
  unwrapped `abcdefghij` loses the first wrapped segment
  (both show only `ghij`). Untriaged — pin actual behavior in tests
  (§7), do not claim ghostty shrink parity.
- **Empty screen:** rio emits 23 B and the alac probe 27 B of VT
  clear/home/cursor — always non-empty, like upstream's formatter
  output. Today's `""`-for-empty would change; no upstream test
  asserts empty-for-empty (§1).

## 5. Compatibility classes, honestly

1. **Byte-identical to upstream** — only same-revision libghostty +
   same formatter options + daemon CUP suffix. Reachable today
   only by vendoring upstream's FFI module + `build.rs` (Zig +
   network fetch + `unsafe` + MSRV 1.90). The crates.io wrappers
   pin different ghostty releases, so even they would produce
   *a* ghostty formatter stream, not *the* upstream stream.
   Defer until the repo's MSRV floor and build image can carry
   Zig ≥ 0.16 (or a prebuilt static lib) and a scoped `unsafe`
   exception exists.
2. **Convertible / semantically equivalent** — the client replays
   VT bytes into ghostty-web (§2), so any stream rendering the same
   visible cells + styles + cursor + emitted modes works. Both
   probes are this class for the visible screen; alacritty can
   additionally carry alt-screen/insert/bracketed-paste cheaply.
   Losses vs ghostty extras: tabstops, scrolling region, charsets,
   OSC-7 pwd, protection, kitty-keyboard stack (partially
   recoverable from `TermMode` bits), hyperlink/underline-color
   (behind `CellExtra` getters — worth checking before writing the
   formatter). Palette is *not* emitted by upstream either
   (`palette=false`) — parity there is free.
3. **Screen-model equivalent only** — serde-grid JSON etc. Not
   wire-compatible; rejects at the client. Not a checkpoint.

Also unknown from available evidence: whether ghostty's
full-terminal formatter includes scrollback rows (the daemon keeps
a separate `read_rows` API for history reads, `SPEC.md` §Row Reads).
Both probes emit visible-screen only. If ghostty includes
history, segment-equivalent snapshots lose pre-reconnect scrollback
on the client — acceptable for gap 4 (client already receives raw
replay separately), but do not claim scrollback parity.

## 6. Recommendation and integration sketch

**Adopt segment-equivalent via `alacritty_terminal` 0.26.0**
(exact pin, `default-features=false`, `scrolling_history = 0`);
**defer byte-identical** behind the MSRV/Zig/unsafe gates in §5.1.
This is a strict improvement over `base64(snapshot_text)`: colors,
cursor, and alt-screen survive snapshot/resize restore instead of
degrading to stripped text. It does *not* close gap 4's
byte-exact claim — r36 §4 item 4 should be rewritten to
"segment-equivalent; byte-exact waived pending libghostty build
substrate", not deleted. Effort: S–M (one dep, one formatter,
four mint sites, tests in §7).

Integration sketch (all in `src/pty_ws.rs` unless noted):

- **Tap point.** `OutputBuffer::append` (`pty_ws.rs:344`) — the
  single serialized entry every output byte already passes through
  (`spawn_buffer_reader` → `lock(&output).append(...)`, plus
  `PtyHandle::append_output:626` and `PersistentPtyHub::append_output:2785`).
  Add `vt: VtFeed` field to `OutputBuffer`:
  `struct VtFeed { parser: Processor, term: Term<VoidListener> }`,
  fed inside `append` after `scan_osc_titles` and ring
  extend/evict, under the same lock — lock ordering stays
  trivially consistent, and chunk-boundary escapes/UTF-8 are
  handled by the stateful `Processor` (keep one instance per
  terminal; do not recreate per chunk). Cost: parse time extends
  output-lock hold; `snapshot_text` readers wait. Measure with the
  perf ledger before optimizing (e.g. feeding outside the lock
  would need a second ordering rule).
- **Store-only sessions.** `PersistentSession` gets the same
  `VtFeed` (wrapped so the existing `#[derive(Clone)]` keeps
  compiling — `Arc<Mutex<VtFeed>>` shares the emulator across
  clones, which matches "same session" semantics), fed in
  `PersistentPtyHub::append_output`, resized in
  `PersistentSession` resize (`pty_ws.rs:2858`), checkpoint used
  as the `snapshot()` fallback when no stored checkpoint exists
  (precedence unchanged: explicit `set_checkpoint`/import wins).
- **Resize.** In `PtyHandle::set_size` (`pty_ws.rs:589`) after the
  master ioctl: `term.resize(TermSize)` *before* any checkpoint
  mint — mirrors upstream actor ordering (resize-then-format,
  `service.rs:1307`). All four `pty_ws` mint sites and both
  `routes_misc` sites collapse to one
  `handle.checkpoint_base64()` (delete
  `snapshot_checkpoint_base64(text)` and the inline copy at
  `routes_misc.rs:6294`).
- **Formatter (from probe).** `\x1b[0m\x1b[2J\x1b[H` + optional
  `?1049h`, per-row SGR-on-change (named/indexed/RGB fg+bg,
  bold/dim/italic/underline-kind/inverse/hidden/strike), cells
  trimmed of trailing default blanks, `\x1b[0m`, optional
  insert/bracketed-paste re-emit, final CUP + `?25h/l` — the
  probe's `format_vt` verbatim is the starting point. Wide-char
  spacers skipped, `\0` → space.
- **Cursor.** Wire real cursor from `term.grid().cursor.point`
  (Line(0)=top row in 0.26) into `own_snapshot` and
  `PersistentPtyHub::snapshot`, replacing hard-coded `{0,0}` —
  upstream sends real cursor; probe roundtrips match.
- **`text` field: leave unchanged.** Keep `snapshot_text` (full
  retained-history projection) for `text`; the emulator is
  visible-only and would regress scrollback text. Only
  `checkpoint` (and cursor) move to the emulator.
- **Query responses.** `VoidListener` discards DA/DSR replies —
  same as today's no-emulator behavior, but *divergent* from
  upstream's `forward_replies` to the child. Note as a residual;
  wiring replies to the stdin writer queue is separable follow-up
  (needs care on the stdio-pipe path where the "terminal" is not
  line-disciplined the same way).
- **Memory per terminal.** `Cell` = 24 B (probe `size_of`).
  Primary + alt grids, scrollback 0: 80×24 ≈ 92 KiB, 200×60 ≈
  576 KiB heap, plus small parser buffers. Bounded and
  size-proportional (unlike the 2 MiB ring cap, which is constant).
  At 100 × 80×24 terminals ≈ +9 MiB — acceptable against the
  low-memory positioning, but state it in the PR.
- **Binary size.** Probe delta +152,128 B on a 292 KiB baseline
  with the repo's release profile; expect a similar absolute delta
  in-tree (shared `serde`/`bitflags` already present; unused tty
  deps tree-shake). Re-measure on the real binary at adoption.

## 7. Test strategy

Upstream shape-only assertions (`persistent-pty.test.ts:408-414,
882`) pass under any class in §5 — keep them as the wire-shape leg
(`tests/official_pty_socket.rs:1252` checkpoint shape asserts, and
the `pty_ws` unit at `:5674` expecting `base64(snapshot_text)`
must be updated to the new semantics: decodes to VT starting
`\x1b[0m\x1b[2J`, non-empty with content).

New in-crate tests (probe pattern, §4):

1. **Roundtrip per scenario** — plain, colors (named/256/RGB),
   cursor moves, alt active (mode restored), alt exited, empty,
   wide CJK: hub `append_output` → `checkpoint_base64` → decode →
   fresh `Term` → plain grid + cursor + spot SGR cells equal.
2. **Resize ordering** — grow-reflow leg (4×3→6×4 =
   `abcdef/ghij`, alacritty ✓) minted *after* `set_size`; pin the
   observed shrink behavior as-is (documented anomaly, §4) rather
   than asserting ghostty shrink parity we don't have.
3. **Cursor fields** — snapshot/`own_snapshot` cursor equals
   emulator cursor after a `ESC[2;5H` move (replaces `{0,0}` pins).
4. **Stored-checkpoint precedence** — `set_checkpoint` still wins
   over the emulator fallback (`pty_ws.rs:5726` leg unchanged).
5. **Chunk-boundary robustness** — feed one sample byte-by-byte
   through `append_output`; checkpoint identical to whole-chunk
   feed (exercises `Processor` partial-sequence state).
6. **Extras-loss pin** — tabstop/scroll-region scenario asserts
   the *documented* loss (plain mismatch after restore), so a
   future formatter upgrade flips it deliberately.

Explicitly not claimed: byte equality with upstream checkpoint
bytes (no test may assert it), scrollback restoration, tabstop /
scroll-region / charset / pwd restoration, forwarded terminal
query responses. An optional gated cross-check — replay a Rust
checkpoint through upstream ghostty-web in the bun harness and
compare rendered text — would upgrade "semantic-equivalent" from
in-crate evidence to client evidence; it is upstream-c-shaped
work, not required for the shape-only runner legs.

## Bottom line

Gap 4 splits cleanly: the *behavioral* half (checkpoint restores a
screen) is closable now with `alacritty_terminal` at +152 KiB and
MSRV-fit; the *byte-exact* half waits on a libghostty build
substrate (Zig + MSRV ≥ 1.90 + scoped `unsafe`) that this repo
deliberately does not have. Recommend: adopt segment-equivalent,
rewrite gap 4 as waived-byte-exact, defer exact-bytes to the round
that raises the MSRV floor.
