# R6 space events notes: `SpaceBus` + main SSE wiring spec

Round 6 subagent 15/24. Owns `src/events.rs` (append) + this note.
No `cargo` run in this pass (memory constraint) — the unit tests below
are written but unexecuted; main should run them with the R6 suite.

Predecessors: `docs/r5-space-notes.md` §3 (store design, op table,
cursor/budget rules — unchanged), `docs/r3-events-notes.md` (bus
capacity/filter semantics).

## 1. What landed in `src/events.rs`

| Item | Shape |
|---|---|
| `SpaceBus` | `pub struct SpaceBus { tx: broadcast::Sender<Value> }` (`#[derive(Clone)]`, `Default = new()`), a **separate** broadcast channel from `EventBus.tx` |
| `SpaceBus::new()` | ring capacity `SUBSCRIBER_CAPACITY` = **4096** (same constant the main bus uses in `EventBus::new`) |
| `SpaceBus::publish_space(space, change)` | sends `tag_space_change(space, change)`; see §2 |
| `SpaceBus::subscribe_space()` / `subscribe_spaces()` | `broadcast::Receiver<Value>` on that one all-spaces channel (no per-name channels; filtering is downstream, §3) |
| `SpaceBus::sender()` | clone of the raw sender (untagged sends bypass tagging) |
| `EventBus.spaces` | `pub spaces: broadcast::Sender<Value>`, created in `EventBus::new()` with capacity 4096 |
| `EventBus.space_bus` | `pub space_bus: SpaceBus` wrapping **the same channel** — `new()` builds one sender and clones it into both fields, so publishing via either field (or `sender()`) reaches subscribers of the other |
| `EventBus::publish_space` / `subscribe_space` / `subscribe_spaces` | delegate to `space_bus` |
| `matches_space(&Value, space)` | top-level string `space` tag equals `space` (routing check for the SSE handler; analogue of `matches_types`) |

Main-channel behaviour is untouched: `publish`/`subscribe`/envelopes
and the `types` filter helpers work as before, and space publishes
never reach `bus.subscribe()` receivers (pinned by
`event_bus_space_and_main_channels_are_separate`).

## 2. Tagging contract (`publish_space`)

- Object change → sent as that object plus `"space": <space arg>`;
  **the explicit argument wins** over a `space` key already in
  `change` (a caller cannot misroute into another space — same rule
  as `envelope`'s explicit `sessionID`). All other fields preserved.
- Non-object change → `{"space": <space>, "data": <change>}`
  (arrays, strings, numbers, `null` all wrap; `null` stays `null`).
- **No envelope is built.** `publish_space` ships the (tagged) value
  verbatim to subscribers. A caller wanting the V2 wire frame builds
  it first, e.g.
  `bus.publish_space(space, bus.envelope("experimental.space.updated", None, json!({"space": space, "key": k, "value": v, "revision": r})))`
  — note the broadcast then carries `data.space` **and** a duplicate
  top-level routing `space`; §3 says how main forwards each shape.
- No subscribers → dropped silently (broadcast `send` error ignored,
  never queued for later subscribers, never panics), exactly like
  `EventBus::publish`. Slow subscribers lag at 4096 like the main bus.

## 3. Main wiring spec: space subscribe on `GET /api/event`

Current handler (`src/main.rs` `event_stream`, ~:675): parses `types`,
`let mut rx = s.bus.subscribe()`, seeds `server.connected` with a
fresh `stream_id()`, then `unfold`s `rx.recv()` applying
`matches_types` to every frame. Three changes, all in main (plus the
store-side registry below); nothing else in `events.rs` changes.

### 3.1 Subscribe to both channels before seeding, register the stream

```rust
let mut rx = s.bus.subscribe();
let mut srx = s.bus.subscribe_space();
let stream = events::stream_id();
let spaces = register_stream(&stream); // Arc<Mutex<HashSet<String>>> + drop guard, §3.3
let seed = s.bus.connected_envelope(&stream);
```

Subscribing before the response (as today for `rx`) means no live
space frame published after the client reads `data.stream` can slip
between channels. Frames published before the client later POSTs
`experimental.space.subscribe` are **not** replayed by the broadcast
— that gap is the subscribe cursor catch-up's job (§4), not this bus's.

### 3.2 Merge the space channel in the unfold — bypassing `types`

State becomes `(rx, srx, types, spaces-registry handle)`. Each step,
`tokio::select!` (biased order is a choice; upstream ordering is
single-feed write order, `select!` only approximates cross-channel
races — acceptable, POSTs are awaited sequentially in tests, cf.
r5 notes §3.6):

```rust
tokio::select! {
    main = rx.recv() => match main {
        Ok(v) => {
            let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
            if !events::matches_types(ty, &types) { continue; } // unchanged
            return frame(v);
        }
        Err(Closed | Lagged(_)) => return None,                  // unchanged
    },
    space = srx.recv() => match space {
        Ok(v) => {
            // NO matches_types here: space frames bypass the `types`
            // query filter entirely (upstream attaches space delivery
            // outside the filter; a stream opened with
            // ?types=session.created still reads experimental.space.*).
            if !subscribed_spaces.iter().any(|sp| events::matches_space(&v, sp)) {
                continue; // another stream's space: drop here, this is the isolation boundary
            }
            return frame(v); // verbatim; optionally strip the duplicate
                             // top-level routing "space" first if the
                             // store published a full envelope (§2)
        }
        Err(Closed | Lagged(_)) => return None, // terminate this stream only, as today
    },
}
```

Notes:

- Keep the seed first and unfiltered, exactly as today.
- Every SSE connection receives **every** space's live frames on
  `srx` and drops non-subscribed ones — `SpaceBus` has no per-space
  channels (names are unbounded). Correctness/isolation therefore
  depends on this filter; cost is one tag check per frame per conn.
- `Lagged` on either channel ends only this stream (existing main-bus
  policy). `publish_space` itself never blocks the writer.

### 3.3 The per-stream subscribed set (the part `events.rs` cannot do)

`event_stream` alone does not know which spaces a stream follows.
Main/store must keep a registry keyed by the seed `stream` id:

- `POST experimental.space.subscribe {stream, spaces:[{space,cursor}]}`:
  store the space names in the stream's set (replace-per-space on
  re-subscribe), then run cursor catch-up (§4). Unknown/closed
  `stream` → `400 {kind:"stream_not_found", field:"stream"}` (r5 §2.2).
- `POST experimental.space.unsubscribe {stream, spaces}`: remove those
  names (absent names ignored); §3.2's filter then drops their frames.
- The unfold state must carry a drop guard `(registry, stream)` so
  disconnect removes the registration — afterwards subscribe to that
  id correctly 400s, and the `srx` receiver drops with the stream.
- The live `write` path (in the space store) publishes once per
  revision-changing change, in revision order, e.g.
  `bus.publish_space(space, envelope-built-or-bare change)` (§2);
  delivery to the right streams is §3.2's filter, so the store never
  enumerates streams for live changes.

## 4. Catch-up / resync are NOT broadcast — caveat for the integrator

`publish_space` is the **live** path only. Subscribe catch-up and
`resync` frames are addressed to *one* `stream` (chosen by cursor);
publishing them on `SpaceBus` would leak duplicates to every other
stream subscribed to the same space. So main still needs the
per-stream queue from r5 §3.1 (`Attached.tx: mpsc`, merged as a third
`select!` arm, also bypassing `types`) for catch-up/`resync`
delivery, with the cursor/`covered`/500-row bookkeeping in the store
(r5 §3.5). Ordering across the two delivery paths (per-stream queue
vs broadcast) is not guaranteed by `select!`; sequence them under the
store lock (enqueue catch-up, mark covered, only then return 204 and
let live publishes flow) and accept the approximation r5 §3.6 notes —
no extra mechanism is added by this bus.

## 5. Tests added (`src/events.rs`, `space_bus_tests`)

- `space_bus_publish_space_tags_and_preserves_change_fields`
- `space_bus_explicit_space_wins_and_envelope_fields_survive`
- `space_bus_non_object_change_wrapped_under_data`
- `space_bus_publish_with_no_subscribers_drops_without_panic`
- `event_bus_space_and_main_channels_are_separate`
- `event_bus_spaces_field_and_space_bus_share_one_channel`
- `subscribe_space_aliases_each_receive_every_change` (incl. `Default`)
- `matches_space_reads_top_level_tag_only`

All unexecuted in this pass (no-cargo constraint); main runs them
with the R6 suite before wiring §3.
