//! Event bus plus the V2 wire envelope.
//!
//! Matched schema: `V2Event` in the live server's
//! `GET /openapi.json` (`components/schemas/V2Event`), a discriminated
//! `anyOf` union of 107 variants. Every variant requires top-level
//! `id` (`Event.ID`, pattern `^evt_`), `type` (enum literal) and
//! `data` (object); 106 of 107 also require `created` (number), and
//! 50 durable variants additionally require
//! `durable: {aggregateID, seq, version}`. There is no top-level
//! `seq` on any variant — `seq` exists only inside `durable`.
//!
//! [`EventBus::envelope`] emits the common core `id` + `created` +
//! `type` + `data` (with `sessionID` inside `data` for session-scoped
//! events) and, for the 50 durable variants, `durable:
//! {aggregateID, seq, version}` with a persisted per-aggregate sequence
//! (`event_sequences`, allocated through an attached `Db`; standalone
//! buses keep an in-memory per-aggregate counter for unit tests). The
//! `metadata` and `location` optional envelope fields are still omitted
//! unless callers insert them explicitly (e.g. plugin RPC location).

use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};

static EVENT_CTR: AtomicU64 = AtomicU64::new(0);
static STREAM_CTR: AtomicU64 = AtomicU64::new(0);

/// Broadcast ring capacity per [`EventBus`]. Mirrors upstream
/// `SubscriberCapacity` (`packages/server/src/event-feed.ts`): a
/// subscriber that falls more than this many events behind overflows
/// and its stream fails alone (see `docs/r3-events-notes.md`).
pub const SUBSCRIBER_CAPACITY: usize = 4096;

/// Whether a broadcast `Lagged` error is terminal for that subscriber.
///
/// Always `true`: upstream fails only the slow subscriber with
/// `SubscriberOverflowError{capacity}` and deletes it, while other
/// subscribers keep receiving (`event-feed.ts:66-70`; a lagging
/// receiver in main's SSE loop maps every `Err(_)` — `Lagged` and
/// `Closed` alike — to ending that one stream, `return None`).
/// There is therefore deliberately no `overflow_frame()` helper here:
/// upstream sends no `{"type":"error",…}` V2 frame on overflow — the
/// slow stream simply ends, so inventing such a frame would fabricate
/// wire shape. Callers branch on this constant rather than re-deriving
/// the policy per handler.
#[allow(dead_code)]
pub const LAGGED_IS_TERMINAL: bool = true;

/// Constant-valued accessor for [`LAGGED_IS_TERMINAL`]; see its docs.
#[must_use]
#[allow(dead_code)]
pub fn lagged_is_terminal() -> bool {
    LAGGED_IS_TERMINAL
}

/// Serialize one bus event to its SSE JSON text.
///
/// `serde_json::to_string` of the `Value`, falling back to `"{}"` —
/// the same bare-object fallback main's SSE handler already uses when
/// `json_data` fails, so a (practically unreachable, for a `Value`)
/// serialization error degrades to an empty frame instead of dropping
/// or panicking. Main wiring (later) should call this per outgoing
/// frame instead of open-coding the fallback at each site.
///
/// Scope: this centralizes serialization + fallback. Since the
/// encode-once round, [`EventBus::publish`] also uses it as the
/// single encode for the filtered (SSE) fanout: encoding happens
/// lazily on the first matching filtered subscriber and the
/// resulting `Arc<str>` is shared by every matching subscriber
/// (upstream `event-feed.ts` encodes each published event once for
/// all subscribers and offers the same string; its test asserts an
/// internal `encodes == 1` counter). That counter is internal, not
/// black-box observable on the wire (see the ignored
/// `event_encode_once_per_publish` in `tests/official_events.rs`,
/// which stays ignored: deterministic encoding makes 1 vs N encodes
/// byte-identical on the wire), but the sharing is provable
/// in-crate via `Arc::ptr_eq` across two filtered subscribers. The
/// global broadcast behind [`EventBus::subscribe`] deliberately
/// stays `Value` for non-SSE consumers
/// (`session_event` publishers/observers), so only the filtered
/// payload changed type.
#[must_use]
#[allow(dead_code)]
pub fn encode_event(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "{}".to_string())
}

/// Alias for [`encode_event`]: serialize `v` to JSON text, `"{}"` on
/// (unreachable for `Value`) failure. Kept as the shorter spelling for
/// callers that think in terms of a best-effort serialization attempt;
/// semantics are identical, including the encode-once caveat above.
#[must_use]
#[allow(dead_code)]
pub fn try_serialize(v: &Value) -> String {
    encode_event(v)
}

/// Parse the `types` filter from `GET /api/event` query pairs.
///
/// Upstream's query schema (`packages/protocol/src/groups/event.ts`)
/// is `types?: ArrayEnsure<Union<105 event-type literals, rpc.*>>`:
/// the parameter is `types` (plural — a singular `type=` is ignored),
/// a single value means a one-element filter, and repeated parameters
/// (`?types=a&types=b`) collect in order. Comma-separated values
/// (`?types=a,b`) are also split, matching this crate's `?types=`
/// handling for models. Values are trimmed, empty segments dropped,
/// duplicates removed keeping first-seen order, and case preserved
/// (event types are case-sensitive literals — unlike model types).
///
/// Returns `None` when no usable `types` value is present (parameter
/// absent or all segments empty), meaning "send all events" — the
/// same reading upstream's `EventFeed.subscribe` gives an omitted or
/// empty filter. No validation against the literal set happens here:
/// unknown values (including `rpc.*` plugin types) pass through and
/// simply never match a bus event; upstream rejects out-of-set values
/// with a schema `400` at the HTTP layer, which is main's job if
/// wanted. `server.connected` is not part of the upstream enum, so it
/// cannot be requested this way — the seed frame is always sent.
#[must_use]
pub fn parse_event_types(query: &[(String, String)]) -> Option<Vec<String>> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for (key, value) in query {
        if key != "types" {
            continue;
        }
        for part in value.split(',') {
            let part = part.trim();
            if !part.is_empty() && seen.insert(part) {
                out.push(part.to_string());
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Reject structurally unusable `types` filter values — and nothing else.
///
/// A value is rejected only when it is empty after trimming, or when
/// it contains a control character (`char::is_control`: U+0000–U+001F,
/// U+007F–U+009F, including interior tab/newline and DEL). Unknown
/// literals, `rpc.*` plugin types, `server.connected`, mixed case and
/// interior spaces all pass: this helper deliberately does **not**
/// check membership of a literal set. There is consequently no
/// `VALID_EVENT_TYPES: &[&str]` constant here — embedding the 110
/// `V2Event` variant literals would drift from the upstream schema
/// and duplicate the OpenAPI enum for no behavioural gain at this
/// layer.
///
/// Upstream rejects out-of-set values at the HTTP schema layer
/// instead: the query schema
/// (`protocol/src/groups/event.ts`) is
/// `ArrayEnsure<Union<Literals(ServerDefinitions types), rpc.*>>`,
/// so an unknown literal fails schema decode with a `400` before
/// `EventFeed.subscribe` ever sees it. Per the main wiring spec in
/// `docs/r4-events-notes.md`, `main.rs` mirrors that at the HTTP
/// edge: an unknown `types` value yields
/// `400 InvalidRequestError{field: "types"}` — that check lives in
/// main, not here. This helper covers the value hygiene main still
/// needs before that point (empty segments slipped in by direct
/// callers, control characters smuggled through query decoding);
/// note [`parse_event_types`] already trims, drops empties and
/// dedupes, so only interior control characters can survive it.
///
/// An empty slice is `Ok` — upstream treats an omitted or empty
/// filter as unfiltered. The `Err` string is a human-readable
/// reason suitable for the `message` of the `400` above.
pub fn validate_event_type_values(types: &[String]) -> Result<(), String> {
    for ty in types {
        if ty.trim().is_empty() {
            return Err("event type must not be empty".to_string());
        }
        if let Some(ch) = ty.chars().find(|c| c.is_control()) {
            return Err(format!("event type {ty:?} contains control character U+{:04X}", ch as u32));
        }
    }
    Ok(())
}

/// Event types a `GET /api/event` subscriber may request via `?types=`:
/// the 105 `ServerDefinitions` literals of upstream's query schema
/// (`packages/protocol/src/groups/event.ts`, snapshot enum in
/// `docs/spec/openapi.json` `paths./api/event.parameters[0]`), plus the
/// `rpc.*` pattern alternative handled by [`is_subscribe_event_type`].
/// `server.connected` is deliberately absent (always sent, never
/// requestable) and the `experimental.space.*` extension types are
/// absent too (extension frames bypass the filter; they are not
/// queryable). Source snapshot: upstream v2.5.1 shim checkout.
pub const SUBSCRIBE_EVENT_TYPES: &[&str] = &[
    "location.shutdown",
    "models-dev.refreshed",
    "credential.updated",
    "credential.switched",
    "integration.updated",
    "provider.updated",
    "model.updated",
    "agent.updated",
    "session.created",
    "session.agent.selected",
    "session.model.selected",
    "session.moved",
    "session.renamed",
    "session.metadata.updated",
    "session.permissions",
    "session.viewed",
    "session.archived",
    "session.unarchived",
    "session.usage.updated",
    "session.deleted",
    "session.forked",
    "session.inbox.delivered",
    "session.inbox.enqueued",
    "session.inbox.cancelled",
    "session.inbox.delivery.changed",
    "session.execution.started",
    "session.execution.succeeded",
    "session.execution.failed",
    "session.execution.interrupted",
    "session.instructions.updated",
    "session.synthetic",
    "session.skill.activated",
    "session.shell.started",
    "session.shell.ended",
    "session.step.started",
    "session.step.first-token",
    "session.step.streamed",
    "session.step.ended",
    "session.step.failed",
    "session.text.started",
    "session.text.delta",
    "session.text.ended",
    "session.reasoning.started",
    "session.reasoning.delta",
    "session.reasoning.ended",
    "session.tool.input.started",
    "session.tool.input.delta",
    "session.tool.input.ended",
    "session.tool.called",
    "session.tool.durable",
    "session.tool.progress",
    "session.tool.success",
    "session.tool.failed",
    "session.retry.scheduled",
    "session.compaction.started",
    "session.compaction.delta",
    "session.compaction.ended",
    "session.compaction.failed",
    "session.revert.staged",
    "session.revert.cleared",
    "session.revert.committed",
    "filesystem.changed",
    "reference.updated",
    "permission.asked",
    "permission.replied",
    "plugin.updated",
    "project.updated",
    "worktree.updated",
    "worktree.resolved",
    "command.updated",
    "config.updated",
    "skill.updated",
    "pty.created",
    "pty.updated",
    "pty.exited",
    "pty.deleted",
    "persistent-pty.added",
    "persistent-pty.removed",
    "persistent-pty.updated",
    "shell.created",
    "shell.exited",
    "shell.deleted",
    "experimental.job.updated",
    "form.created",
    "form.replied",
    "form.cancelled",
    "websearch.updated",
    "experimental.push.updated",
    "artifact.updated",
    "session.asset.added",
    "session.asset.updated",
    "session.asset.removed",
    "env_secret.updated",
    "session.status",
    "session.idle",
    "tui.prompt.append",
    "tui.command.execute",
    "tui.toast.show",
    "tui.session.select",
    "installation.updated",
    "installation.update-available",
    "vcs.branch.updated",
    "mcp.status.changed",
    "mcp.resources.changed",
    "experimental.mcp.event",
];

/// Whether `ty` is a valid `?types=` value upstream: one of the 105
/// [`SUBSCRIBE_EVENT_TYPES`] literals, or matching the query schema's
/// `rpc.*` alternative (pattern `^rpc\.[\s\S]*?$` — any suffix,
/// including empty). Exact and case-sensitive, like the schema.
#[must_use]
pub fn is_subscribe_event_type(ty: &str) -> bool {
    SUBSCRIBE_EVENT_TYPES.contains(&ty) || ty.starts_with("rpc.")
}

/// Schema-level validation of parsed `?types=` values, mirroring
/// upstream's Effect query decode (`protocol/src/groups/event.ts`
/// `query()` schema): a value outside the 105 literals + `rpc.*`
/// fails request decoding with a `400` before the handler subscribes.
/// The handler maps the `Err` message to its `400 InvalidRequestError`
/// body. Complements (does not replace) the structural hygiene of
/// [`validate_event_type_values`]; an empty slice is `Ok` (unfiltered).
pub fn validate_subscribe_event_types(types: &[String]) -> Result<(), String> {
    for ty in types {
        if !is_subscribe_event_type(ty) {
            return Err(format!("invalid event type {ty:?} in \"types\" query parameter"));
        }
    }
    Ok(())
}

/// Whether a bus `event` is public — deliverable on `GET /api/event`:
/// upstream `EventFeed.publish` forwards only `isOpenCodeEvent(event)`
/// (`event-feed.ts:73`; `protocol/src/groups/event.ts`:
/// `server.connected`, a `ServerDefinitions` type, or `rpc.*`) and
/// drops everything else before queueing. Local-only bus types with
/// no upstream V2 definition (e.g. `session.updated`,
/// `session.compaction`) therefore never reach SSE subscribers, and
/// `experimental.space.*` frames are not public on this channel either
/// (they travel only as per-stream extension frames, bypassing this
/// gate in the handler). Missing/non-string top-level `type` and
/// non-objects are not public.
#[must_use]
pub fn is_public_event(event: &Value) -> bool {
    event
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|ty| ty == "server.connected" || is_subscribe_event_type(ty))
}

/// Whether an event of `event_type` passes a `types` filter.
///
/// Mirrors upstream `EventFeed.subscribe` + publish
/// (`event-feed.ts`): subscribing with no types — or an empty list —
/// stores `undefined`, meaning unfiltered; otherwise the filter is a
/// set of exact, case-sensitive type strings and only events whose
/// `type` is in the set are delivered (`event-feed.ts:76,103`;
/// `event-feed.test.ts:72-95` — a subscriber filtered to
/// `credential.switched` receives only that event, an unfiltered one
/// receives everything). Hence `None` and `Some(vec![])` both match
/// every event type, and unknown values in the filter simply never
/// match a real bus event. No trimming happens here: exact equality
/// against the (already trimmed) values produced by
/// [`parse_event_types`].
///
/// This is the per-bus-event check only. The initial
/// `server.connected` seed frame is prepended by the handler ahead
/// of any filtering upstream, so callers must send it unfiltered
/// rather than running it through this helper.
#[must_use]
#[allow(dead_code)]
pub fn matches_types(event_type: &str, filter: &Option<Vec<String>>) -> bool {
    match filter {
        None => true,
        Some(types) if types.is_empty() => true,
        Some(types) => types.iter().any(|ty| ty == event_type),
    }
}

/// Whether bus `event` passes a `types` filter — the [`Value`]-taking
/// form of [`matches_types`], with upstream `EventFeed` semantics
/// (`event-feed.ts:76,103`): no filter (`None`) or an empty filter
/// stores `undefined` upstream, so **every** event passes; otherwise
/// the filter is a set of exact, case-sensitive strings and only
/// events whose **top-level** `type` is in the set pass
/// (`if (types && !types.has(event.type)) continue`).
///
/// The type is read from the envelope's top-level `type` field only
/// — the shape every frame in this crate uses ([`EventBus::envelope`],
/// [`EventBus::connected_envelope`], `space.rs::frame` all emit
/// `{id, created, type, data}`). There is no fallback to
/// `data.type`/payload `type`: a `type` key inside `data` is payload
/// (e.g. a session-status object), never the event type. An event
/// with a missing or non-string top-level `type` (or a non-object
/// event) therefore never matches a non-empty filter, though it
/// still passes an absent/empty one.
///
/// No prefix or wildcard patterns exist upstream — membership is
/// `Set.has`, not `starts_with`: the filter value `"space.*"` (or
/// `"experimental.space.*"`, `"session.*"`) matches nothing, only the
/// literal `"experimental.space.updated"` matches an
/// `experimental.space.updated` event. Values are compared exact,
/// with no trimming (callers pass the already-trimmed output of
/// [`parse_event_types`]); unknown values simply never match.
///
/// Scope: main-channel bus frames only. Two producers bypass this
/// check by design and must not be run through it: the initial
/// `server.connected` seed (prepended ahead of filtering,
/// `handlers/event.ts:18-24`) and per-stream extension frames —
/// upstream `EventFeed.Extension.send` reaches its stream "whatever
/// its `types`" (`event-feed.ts:31-33,112`), which is how
/// `experimental.space.*` catch-up frames (the space store's
/// extension, `space-store.ts:296`) reach a `?types=session.created`
/// stream that subscribed to a space; in main.rs that is the
/// space-store `store_rx` branch of `event_stream`, left unfiltered.
#[must_use]
pub fn event_matches_filter(event: &Value, types: Option<&[String]>) -> bool {
    match types {
        None => true,
        Some([]) => true,
        Some(types) => event
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|ty| types.iter().any(|filter| filter == ty)),
    }
}

/// Fresh per-connection stream ID for the `server.connected` seed
/// frame (`data.stream`), in upstream's format: `crypto.randomUUID()`
/// lowercase hyphenated UUIDv4 (`8-4-4-4-12`, version nibble `4`,
/// variant `[89ab]`). The ID addresses the stream for later
/// subscriptions (upstream `experimental.space.subscribe`); main.rs
/// must call this once per `GET /api/event` connection — never a
/// shared constant. Entropy comes from `/dev/urandom` when readable,
/// falling back to a splitmix64 mix of time, pid and a counter.
#[must_use]
pub fn stream_id() -> String {
    let mut bytes = [0u8; 16];
    let filled = crate::types::read_urandom(&mut bytes);
    if !filled {
        let ctr = STREAM_CTR.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let mut state = nanos ^ u64::from(std::process::id()).rotate_left(32) ^ ctr.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for chunk in bytes.chunks_mut(8) {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
        }
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    let mut out = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// `(last_timestamp_ms, counter)` behind [`event_id`]; see there.
static EVENT_ID_STATE: Mutex<(u64, u64)> = Mutex::new((0, 0));

/// 14-char random suffix alphabet of upstream's `ascending()`
/// (`packages/schema/src/identifier.ts`): digits, upper-case, lower-case.
const EVENT_ID_ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Random 14-char suffix for [`event_id`], upstream-style: one random
/// byte per character, mapped with `byte % 62` (`crypto.getRandomValues`
/// upstream; `/dev/urandom` here, splitmix64 fallback like [`stream_id`]).
fn event_id_random_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: std::sync::OnceLock<AtomicU64> = std::sync::OnceLock::new();
    let state = STATE.get_or_init(|| {
        let mut bytes = [0u8; 8];
        let mut seed = if crate::types::read_urandom(&mut bytes) {
            u64::from_le_bytes(bytes)
        } else {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
                ^ u64::from(std::process::id()).rotate_left(32)
        };
        if seed == 0 {
            seed = 0x9e37_79b9_7f4a_7c15;
        }
        AtomicU64::new(seed)
    });
    let counter = state.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mut value = counter;
    let mut bytes = [0u8; 14];
    for chunk in bytes.chunks_mut(8) {
        value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = value;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
    }
    bytes.iter().map(|b| EVENT_ID_ALPHABET[usize::from(b % 62)] as char).collect()
}

/// Fresh `Event.ID`, upstream's ascending format
/// (`packages/schema/src/identifier.ts` `ascending()`, used by
/// `Event.ID.create` in `packages/schema/src/event.ts`):
/// `evt_` + 12 lowercase hex digits + 14 alphanumeric chars (26 chars
/// after the prefix). The hex is the low 48 bits of
/// `timestamp_ms * 0x1000 + counter`, where the counter resets to 1 when
/// the millisecond advances and increments within a millisecond — so
/// IDs are strictly lexicographically increasing in creation order
/// (modulo upstream's own 48-bit wrap, replicated verbatim). One
/// deliberate deviation: on a backwards clock step the last timestamp
/// is kept (counter keeps incrementing) instead of upstream's reset,
/// preserving monotonicity across NTP adjustments.
/// Monotonic envelope id, shared with space-store frames so the SSE
/// merge in `event_stream` can order bus vs space events by
/// generation sequence (fixed-width ts+counter prefix).
pub(crate) fn next_event_id() -> String {
    event_id()
}

fn event_id() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let value = {
        let mut state = EVENT_ID_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if now_ms > state.0 {
            state.0 = now_ms;
            state.1 = 1;
        } else {
            state.1 += 1;
        }
        state.0.wrapping_mul(0x1000).wrapping_add(state.1)
    };
    format!("evt_{:012x}{}", value & 0xFFFF_FFFF_FFFF, event_id_random_suffix())
}

/// Milliseconds since the Unix epoch, as a JSON number (`created`).
fn created_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// One filtered (SSE) subscriber's queue entry in [`FilteredRegistry`].
struct FilteredEntry {
    /// `None` = unfiltered (every public event); `Some(set)` = exact
    /// type membership, mirroring upstream `EventFeed.subscribe`
    /// (`types?.length ? new Set(types) : undefined`).
    types: Option<Arc<HashSet<String>>>,
    /// Pre-encoded SSE frame text, encoded once per publish and
    /// shared (`Arc` clone) across matching subscribers.
    tx: mpsc::Sender<Arc<str>>,
    /// Set when a matching publish found the queue full: this
    /// subscriber overflowed its [`SUBSCRIBER_CAPACITY`] queue and is
    /// lag-closed (terminal, like a broadcast `Lagged` — see
    /// [`LAGGED_IS_TERMINAL`]). The subscription observes it on its
    /// next `recv`/`try_recv` and the stream ends, discarding any
    /// queued-but-undelivered events, matching the broadcast lag
    /// behaviour it replaces for SSE consumers.
    lagged: Arc<AtomicBool>,
}

/// Registry of live filtered subscriptions (see
/// [`EventBus::subscribe_filtered`]). Shared across [`EventBus`]
/// clones via `Arc`, like the broadcast senders.
struct FilteredRegistry {
    subs: Mutex<HashMap<u64, FilteredEntry>>,
    next_id: AtomicU64,
    /// Lazy encodes performed (one per publish with >=1 matching sub).
    encode_count: AtomicU64,
    /// One-shot encoding-failure arm (test seam): the next matching
    /// publish fails every current filtered subscriber, upstream-style.
    fail_next_encoding: AtomicBool,
}

impl FilteredRegistry {
    fn new() -> Self {
        Self {
            subs: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            encode_count: AtomicU64::new(0),
            fail_next_encoding: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, FilteredEntry>> {
        self.subs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register(&self, types: Option<Vec<String>>) -> (u64, mpsc::Receiver<Arc<str>>, Arc<AtomicBool>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::channel(SUBSCRIBER_CAPACITY);
        let lagged = Arc::new(AtomicBool::new(false));
        let entry = FilteredEntry {
            types: match types {
                Some(v) if !v.is_empty() => Some(Arc::new(v.into_iter().collect())),
                _ => None,
            },
            tx,
            lagged: Arc::clone(&lagged),
        };
        self.lock().insert(id, entry);
        (id, rx, lagged)
    }

    fn remove(&self, id: u64) {
        self.lock().remove(&id);
    }

    fn count(&self) -> usize {
        self.lock().len()
    }

    /// Snapshot of live entries (cloned senders/filters) so publish
    /// can fan out without holding the lock while sharing the
    /// once-encoded frame.
    fn snapshot(&self) -> Vec<(u64, Option<Arc<HashSet<String>>>, mpsc::Sender<Arc<str>>, Arc<AtomicBool>)> {
        self.lock()
            .iter()
            .map(|(id, e)| (*id, e.types.clone(), e.tx.clone(), Arc::clone(&e.lagged)))
            .collect()
    }
}

/// A live filtered subscription: the receiver half of the
/// per-subscriber `mpsc` queue created by
/// [`EventBus::subscribe_filtered`].
///
/// Only events passing the public gate ([`is_public_event`]) and the
/// captured `types` filter are ever queued (see
/// [`EventBus::subscribe_filtered`]), so filtered-out and non-public
/// bursts cannot consume this subscriber's [`SUBSCRIBER_CAPACITY`]
/// queue. A matching-event overflow marks the subscription lagged
/// (terminal): the next `recv`/`try_recv` reports closed instead of
/// delivering queued events, and the entry is removed from the
/// registry so later publishes skip it. Dropping the subscription
/// unregisters it.
pub struct FilteredSubscription {
    id: u64,
    registry: Arc<FilteredRegistry>,
    lagged: Arc<AtomicBool>,
    /// Queued pre-encoded frames: the `Arc<str>` produced by the
    /// single publish-time encode, shared across subscribers.
    rx: mpsc::Receiver<Arc<str>>,
}

impl std::fmt::Debug for FilteredSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilteredSubscription")
            .field("id", &self.id)
            .field("lagged", &self.is_lagged())
            .finish()
    }
}

impl FilteredSubscription {
    /// Next queued (already public- and filter-gated) frame as
    /// pre-encoded JSON text (`serde_json::to_string` of the
    /// published `Value`, via [`encode_event`]), shared by `Arc`
    /// with every other matching subscriber of that publish — or
    /// `None` when the subscription is lag-closed, the bus registry
    /// is gone, or every sender dropped — all terminal for the
    /// consuming stream, mirroring a broadcast receiver's `Err`.
    pub async fn recv(&mut self) -> Option<Arc<str>> {
        if self.is_lagged() {
            return None;
        }
        match self.rx.recv().await {
            Some(v) if !self.is_lagged() => Some(v),
            _ => None,
        }
    }

    /// Non-blocking form of [`Self::recv`]: `Err(Empty)` when nothing
    /// is queued yet, `Err(Disconnected)` when lag-closed or gone.
    pub fn try_recv(&mut self) -> Result<Arc<str>, mpsc::error::TryRecvError> {
        if self.is_lagged() {
            return Err(mpsc::error::TryRecvError::Disconnected);
        }
        match self.rx.try_recv() {
            Ok(v) if !self.is_lagged() => Ok(v),
            Ok(_) => Err(mpsc::error::TryRecvError::Disconnected),
            Err(e) => Err(e),
        }
    }

    /// Whether this subscription overflowed its queue (terminal;
    /// see [`FilteredSubscription`] docs).
    #[must_use]
    pub fn is_lagged(&self) -> bool {
        self.lagged.load(Ordering::SeqCst)
    }
}

impl Drop for FilteredSubscription {
    fn drop(&mut self) {
        self.registry.remove(self.id);
    }
}

/// Per-aggregate durable event sequence source shared by all clones of an
/// [`EventBus`]. Once [`EventBus::attach_db`] installs the engine's SQLite
/// store, allocation uses the persistent `event_sequences` table (matching
/// `/log`); standalone unit-test buses fall back to an in-memory map.
#[derive(Default)]
struct DurableState {
    db: Mutex<Option<Arc<crate::storage::Db>>>,
    memory: Mutex<HashMap<String, i64>>,
}

impl DurableState {
    fn next_seq(&self, aggregate_id: &str) -> i64 {
        let attached = self.db.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(db) = attached {
            match db.next_durable_seq(aggregate_id) {
                Ok(seq) => {
                    let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
                    let slot = memory.entry(aggregate_id.to_string()).or_insert(0);
                    *slot = (*slot).max(seq);
                    return seq;
                }
                Err(error) => {
                    tracing::warn!("durable event sequence allocation failed for aggregate {aggregate_id}: {error}");
                }
            }
        }
        let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        let slot = memory.entry(aggregate_id.to_string()).or_insert(0);
        *slot += 1;
        *slot
    }
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Value>,
    /// Raw sender for the space channel: the same broadcast channel
    /// [`SpaceBus`] wraps in `space_bus` (cloned sender, one ring of
    /// [`SUBSCRIBER_CAPACITY`]). Sending on it directly bypasses the
    /// `{space, ...change}` tagging of [`Self::publish_space`], so
    /// prefer `publish_space` / `space_bus.publish_space`; this field
    /// exists for wiring that needs a plain `broadcast::Sender<Value>`
    /// (e.g. handing a clone to the space store).
    pub spaces: broadcast::Sender<Value>,
    /// Typed wrapper over the same channel as `spaces`.
    pub space_bus: SpaceBus,
    /// Per-stream subscribed-space registry (see [`StreamRegistry`]),
    /// keyed by the `server.connected` seed stream id. Shared across
    /// clones (`Arc`), like the broadcast senders.
    pub streams: Arc<StreamRegistry>,
    /// Per-subscriber filtered queues for SSE consumers (see
    /// [`Self::subscribe_filtered`]). Kept alongside — not instead
    /// of — the global broadcast `tx` above, so non-SSE consumers of
    /// [`Self::subscribe`] (and `session_event` publishers feeding
    /// them) keep the exact pre-existing broadcast shape/semantics.
    filtered: Arc<FilteredRegistry>,
    /// Shared durable event sequence allocator (persistent when a `Db` is
    /// attached by `Engine::new`).
    durable: Arc<DurableState>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(SUBSCRIBER_CAPACITY);
        let (spaces, _) = broadcast::channel(SUBSCRIBER_CAPACITY);
        let space_bus = SpaceBus { tx: spaces.clone() };
        Self {
            tx,
            spaces,
            space_bus,
            streams: Arc::new(StreamRegistry::new()),
            filtered: Arc::new(FilteredRegistry::new()),
            durable: Arc::new(DurableState::default()),
        }
    }

    /// Attach the engine's persistent store for per-aggregate durable event
    /// sequence allocation. Shared across clones of this bus.
    pub fn attach_db(&self, db: Arc<crate::storage::Db>) {
        *self.durable.db.lock().unwrap_or_else(|e| e.into_inner()) = Some(db);
    }

    pub fn publish(&self, mut event: Value) {
        // Raw bus publishes (not built through `envelope`) still get the
        // required durable block for durable variants: allocate the next
        // per-aggregate sequence and attach `{aggregateID, seq, version}`.
        if event.get("durable").is_none()
            && let Some(ty) = event.get("type").and_then(Value::as_str).map(str::to_owned)
            && let Some(version) = crate::types::durable_event_version(&ty)
        {
            let data = event.get("data").cloned().unwrap_or(Value::Null);
            let aggregate = crate::types::durable_aggregate_id(&ty, None, &data);
            let seq = self.durable.next_seq(&aggregate);
            if let Some(obj) = event.as_object_mut() {
                obj.insert(
                    "durable".to_string(),
                    serde_json::json!({"aggregateID": aggregate, "seq": seq, "version": version}),
                );
            }
        }
        // Pre-offer filtering for SSE subscribers first (only
        // matching, public events are queued per subscriber, each
        // offered the same once-encoded `Arc<str>` frame), then
        // the unchanged global broadcast for non-SSE consumers.
        self.fanout_filtered(&event);
        crate::plugin_rpc::publish_bus_event(&event);
        if self.tx.receiver_count() > 0 {
            let _ = self.tx.send(event);
        }
    }

    /// Publish an already-enveloped event without forcing an unconditional
    /// owned clone when no broadcast receiver (SSE/live subscriber) exists.
    /// Filtered subscribers and plugin bus subscribers still get the exact
    /// same event view; raw events lacking a durable block fall back to the
    /// owned path so sequence allocation semantics stay unchanged.
    pub fn publish_ref(&self, event: &Value) {
        if event.get("durable").is_none()
            && event
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|ty| crate::types::durable_event_version(ty).is_some())
        {
            self.publish(event.clone());
            return;
        }
        self.fanout_filtered(event);
        crate::plugin_rpc::publish_bus_event(event);
        if self.tx.receiver_count() > 0 {
            let _ = self.tx.send(event.clone());
        }
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.tx.subscribe()
    }

    /// Subscribe a filtered (SSE-shaped) consumer, mirroring
    /// upstream `EventFeed.subscribe(types)` (`event-feed.ts`):
    /// creates a dedicated bounded queue of [`SUBSCRIBER_CAPACITY`]
    /// with the `types` filter captured (`None`/empty = unfiltered),
    /// and [`Self::publish`] fans out to it *before* queueing —
    /// non-public events ([`is_public_event`]) and events outside
    /// the filter are dropped at publish time and never consume
    /// queue capacity, so a burst of irrelevant traffic cannot
    /// lag-close this subscriber. Matching events that overflow the
    /// queue lag-close only this subscriber ([`LAGGED_IS_TERMINAL`]).
    /// Queued frames are the publish-time once-encoded JSON text
    /// (`Arc<str>`, see [`Self::fanout_filtered`]), ready to send
    /// verbatim as SSE `data:`.
    ///
    /// The global broadcast behind [`Self::subscribe`] is untouched:
    /// every publish still reaches broadcast receivers unfiltered,
    /// preserving the shape non-SSE consumers (e.g. internal
    /// `session_event` observers) rely on. The `server.connected`
    /// seed frame and per-stream space/extension frames bypass this
    /// subscription entirely (handler-side, as upstream), so they
    /// are never subject to the filter.
    pub fn subscribe_filtered(&self, types: Option<Vec<String>>) -> FilteredSubscription {
        let (id, rx, lagged) = self.filtered.register(types);
        FilteredSubscription {
            id,
            registry: Arc::clone(&self.filtered),
            lagged,
            rx,
        }
    }

    /// Fan `event` out to filtered subscribers whose captured filter
    /// (and the public gate) it passes. Non-blocking (`try_send`):
    /// Number of lazy encodes performed by filtered fanout (test seam
    /// observability for upstream encode-once semantics).
    pub fn encode_count(&self) -> u64 {
        self.filtered.encode_count.load(Ordering::Relaxed)
    }

    pub fn reset_encode_stats(&self) {
        self.filtered.encode_count.store(0, Ordering::Relaxed);
    }

    /// Arm a one-shot encoding failure on the next matching publish
    /// (test seam): all current filtered subscribers are failed and the
    /// event is dropped, mirroring upstream `fail()`; later subscribers
    /// recover.
    pub fn arm_encoding_failure(&self) {
        self.filtered.fail_next_encoding.store(true, Ordering::SeqCst);
    }

    /// a full queue lag-closes only that subscriber and unregisters
    /// it; a closed receiver is likewise unregistered. Returns
    /// whether any matching live subscriber was offered the event.
    ///
    /// Encode-once (upstream `event-feed.ts` `encoded ??=`): the
    /// event is serialized lazily on the first matching subscriber
    /// and that single `Arc<str>` is offered to every matching
    /// subscriber (cheap `Arc` clone per offer instead of a deep
    /// `Value` clone, and no per-connection encode downstream).
    /// With no matching subscriber — none registered, non-public,
    /// or all filtered out — nothing is encoded.
    fn fanout_filtered(&self, event: &Value) -> bool {
        let snapshot = self.filtered.snapshot();
        if snapshot.is_empty() {
            return false;
        }
        if !is_public_event(event) {
            return false;
        }
        let ty = event.get("type").and_then(Value::as_str);
        if self.filtered.fail_next_encoding.swap(false, Ordering::SeqCst) {
            let any_match = snapshot
                .iter()
                .any(|(_, types, _, _)| types.as_ref().is_none_or(|set| ty.is_some_and(|t| set.contains(t))));
            if any_match {
                self.filtered.encode_count.fetch_add(1, Ordering::Relaxed);
                for (_, _, _, lagged) in &snapshot {
                    lagged.store(true, Ordering::SeqCst);
                }
                self.filtered.lock().clear();
                return false;
            }
        }
        let mut encoded: Option<Arc<str>> = None;
        let mut offered = false;
        let mut dead: Vec<u64> = Vec::new();
        for (id, types, tx, lagged) in snapshot {
            if let Some(set) = &types {
                if !ty.is_some_and(|t| set.contains(t)) {
                    continue;
                }
            }
            let frame = encoded.get_or_insert_with(|| {
                self.filtered.encode_count.fetch_add(1, Ordering::Relaxed);
                Arc::from(encode_event(event))
            });
            match tx.try_send(Arc::clone(frame)) {
                Ok(()) => offered = true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    lagged.store(true, Ordering::SeqCst);
                    dead.push(id);
                    offered = true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => dead.push(id),
            }
        }
        for id in dead {
            self.filtered.remove(id);
        }
        offered
    }

    /// Build a V2-shaped envelope without publishing it.
    ///
    /// `data` becomes the envelope's `data` object; when `session_id`
    /// is present it is merged in as `data.sessionID` (the explicit
    /// argument wins over any `sessionID` already in `data`). A
    /// non-object payload is preserved under a nested `data` key so
    /// the envelope `data` stays an object, and `Value::Null` becomes
    /// an empty object (plus `sessionID` when given).
    #[must_use]
    pub fn envelope(&self, ty: &str, session_id: Option<&str>, data: Value) -> Value {
        let mut inner = match data {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("data".to_string(), other);
                map
            }
        };
        if let Some(session_id) = session_id {
            inner.insert("sessionID".to_string(), Value::String(session_id.to_string()));
        }
        let data_value = Value::Object(inner);
        let mut envelope = serde_json::json!({
            "id": event_id(),
            "created": created_ms(),
            "type": ty,
            "data": data_value,
        });
        if let Some(version) = crate::types::durable_event_version(ty) {
            let aggregate = crate::types::durable_aggregate_id(ty, session_id, &data_value);
            let seq = self.durable.next_seq(&aggregate);
            if let Some(obj) = envelope.as_object_mut() {
                obj.insert(
                    "durable".to_string(),
                    serde_json::json!({"aggregateID": aggregate, "seq": seq, "version": version}),
                );
            }
        }
        envelope
    }

    /// Allocate the next durable event sequence for a session-scoped event
    /// type without building an envelope `Value`. `None` for non-durable
    /// types. Used by the no-subscriber fast path that persists the event
    /// data directly from borrowed fields.
    pub(crate) fn next_durable_session_seq(&self, ty: &str, session_id: &str) -> Option<(String, i64)> {
        crate::types::durable_event_version(ty)?;
        let aggregate = crate::types::durable_aggregate_id(ty, Some(session_id), &Value::Null);
        let seq = self.durable.next_seq(&aggregate);
        Some((aggregate, seq))
    }

    /// Build the initial `server.connected` payload sent as the first
    /// frame of every `GET /api/event` stream. Upstream's handler
    /// (`packages/server/src/handlers/event.ts`) frames exactly
    /// `{id, type, data: {stream}}` — this variant is the one `V2Event`
    /// member with no `created` field, so it bypasses [`Self::envelope`].
    /// The caller still has to seed it as the stream's first item, with
    /// a fresh [`stream_id`] per connection.
    #[must_use]
    pub fn connected_envelope(&self, stream: &str) -> Value {
        serde_json::json!({
            "id": event_id(),
            "type": "server.connected",
            "data": {"stream": stream},
        })
    }

    pub fn session_event(&self, event_type: &str, session_id: &str, data: Value) {
        self.publish(self.envelope(event_type, Some(session_id), data));
    }

    /// Publish `session.text.delta`; `data` should carry the variant's
    /// required fields (`assistantMessageID`, `ordinal`, `delta`).
    pub fn text_delta(&self, session_id: &str, data: Value) {
        self.session_event("session.text.delta", session_id, data);
    }

    /// Publish `session.tool.success`; `data` should carry the
    /// variant's required fields (`assistantMessageID`, `id`,
    /// `content`, `executed`).
    pub fn tool_success(&self, session_id: &str, data: Value) {
        self.session_event("session.tool.success", session_id, data);
    }

    /// Publish `session.step.ended`; `data` should carry the variant's
    /// required fields (`assistantMessageID`, `finish`, `cost`,
    /// `tokens`).
    pub fn step_ended(&self, session_id: &str, data: Value) {
        self.session_event("session.step.ended", session_id, data);
    }
}

impl EventBus {
    /// Build a `SessionStatusUpdated` event (`type: "session.status"` —
    /// the literal has no `.updated` suffix) without publishing it.
    ///
    /// Schema (`SessionStatusUpdated.data`, `additionalProperties: false`):
    /// exactly `sessionID` plus `status`, where `status` is a
    /// `SessionStatus` object — `{type: "idle"}`, `{type: "busy"}`, or
    /// `{type: "retry", attempt, message, next[, action]}`. The `&str`
    /// argument therefore becomes `{"type": status}`: pass `"idle"` or
    /// `"busy"` for a schema-valid value. A bare `"retry"` would lack
    /// its required fields, so retry states must be built with
    /// [`Self::envelope`] directly.
    #[must_use]
    pub fn status_updated(&self, session_id: &str, status: &str) -> Value {
        self.envelope("session.status", Some(session_id), serde_json::json!({"status": {"type": status}}))
    }

    /// Build a `session.idle` event without publishing it, via
    /// [`Self::envelope`]. Schema data is exactly `{sessionID}`
    /// (`additionalProperties: false`); the explicit `session_id`
    /// always wins over any `sessionID` already in `data`.
    #[must_use]
    pub fn session_idle(&self, session_id: &str, data: Value) -> Value {
        self.envelope("session.idle", Some(session_id), data)
    }

    /// Alias for [`Self::connected_envelope`]: the initial
    /// `server.connected` frame (`{id, type, data: {stream}}`, no
    /// `created`), sent unfiltered as the first frame of every
    /// `GET /api/event` stream with a fresh [`stream_id`] per call site.
    #[must_use]
    pub fn server_connected(&self, stream: &str) -> Value {
        self.connected_envelope(stream)
    }

    /// Build a minimal `session.execution.started` event: `data` is
    /// exactly `{sessionID}`. The schema also requires `durable`,
    /// which the envelope deliberately omits (see module docs).
    #[must_use]
    pub fn execution_started(&self, session_id: &str) -> Value {
        self.envelope("session.execution.started", Some(session_id), Value::Null)
    }

    /// Build a minimal `session.execution.succeeded` event: `data` is
    /// exactly `{sessionID}` (schema `durable` omitted, as above).
    #[must_use]
    pub fn execution_succeeded(&self, session_id: &str) -> Value {
        self.envelope("session.execution.succeeded", Some(session_id), Value::Null)
    }

    /// Build a minimal `session.execution.failed` event: `data` is
    /// exactly `{sessionID}`. Note the schema additionally requires
    /// `data.error` (`Session.StructuredError`: `type` + `message`)
    /// and `durable`; callers that have an error should build this
    /// event via [`Self::envelope`] with `{"error": {...}}` instead.
    #[must_use]
    pub fn execution_failed(&self, session_id: &str) -> Value {
        self.envelope("session.execution.failed", Some(session_id), Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sorted_keys(v: &Value) -> Vec<String> {
        let mut keys: Vec<String> = v.as_object().expect("value is an object").keys().cloned().collect();
        keys.sort();
        keys
    }

    #[test]
    fn envelope_with_session_merges_session_id_into_object_data() {
        let bus = EventBus::new();
        let ev = bus.envelope("session.text.delta", Some("ses_1"), serde_json::json!({"delta": "hi"}));
        // Exact top-level keys: common V2 core only, no top-level seq/durable.
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert!(
            ev["id"].as_str().expect("id is a string").starts_with("evt_"),
            "id matches Event.ID pattern ^evt_"
        );
        assert!(ev["created"].is_number(), "created is a number");
        assert_eq!(ev["type"], "session.text.delta");
        assert_eq!(sorted_keys(&ev["data"]), ["delta", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");
        assert_eq!(ev["data"]["delta"], "hi");
    }

    #[test]
    fn envelope_without_session_leaves_data_untouched() {
        let bus = EventBus::new();
        let ev = bus.envelope("server.connected", None, serde_json::json!({"stream": "s1"}));
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(ev["type"], "server.connected");
        assert_eq!(sorted_keys(&ev["data"]), ["stream"]);
        assert_eq!(ev["data"]["stream"], "s1");
    }

    #[test]
    fn envelope_wraps_non_object_payload_under_data_key() {
        let bus = EventBus::new();
        let ev = bus.envelope("session.text.delta", Some("ses_1"), json!("hi"));
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(sorted_keys(&ev["data"]), ["data", "sessionID"]);
        assert_eq!(ev["data"]["data"], "hi");
        assert_eq!(ev["data"]["sessionID"], "ses_1");
    }

    #[test]
    fn envelope_null_payload_becomes_empty_object() {
        let bus = EventBus::new();
        let ev = bus.envelope("session.idle", None, Value::Null);
        assert_eq!(sorted_keys(&ev["data"]), Vec::<String>::new());
        let ev = bus.envelope("session.idle", Some("ses_1"), Value::Null);
        assert_eq!(sorted_keys(&ev["data"]), ["sessionID"]);
    }

    #[test]
    fn envelope_explicit_session_id_wins_over_payload() {
        let bus = EventBus::new();
        let ev = bus.envelope(
            "session.text.delta",
            Some("ses_new"),
            serde_json::json!({"sessionID": "ses_old", "delta": "x"}),
        );
        assert_eq!(sorted_keys(&ev["data"]), ["delta", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_new");
    }

    #[test]
    fn connected_envelope_matches_upstream_initial_frame() {
        let bus = EventBus::new();
        let ev = bus.connected_envelope("stream-1");
        // Exact upstream initial frame: id + type + data.stream, no created.
        assert_eq!(sorted_keys(&ev), ["data", "id", "type"]);
        assert!(ev["id"].as_str().expect("id is a string").starts_with("evt_"));
        assert_eq!(ev["type"], "server.connected");
        assert_eq!(sorted_keys(&ev["data"]), ["stream"]);
        assert_eq!(ev["data"]["stream"], "stream-1");
    }

    #[test]
    fn session_event_publishes_envelope() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.session_event("session.created", "ses_9", serde_json::json!({"slug": "a"}));
        let ev = rx.try_recv().expect("session_event published");
        assert_eq!(sorted_keys(&ev), ["created", "data", "durable", "id", "type"]);
        assert_eq!(ev["type"], "session.created");
        assert_eq!(sorted_keys(&ev["data"]), ["sessionID", "slug"]);
        assert_eq!(ev["data"]["sessionID"], "ses_9");
        assert_eq!(ev["durable"], serde_json::json!({"aggregateID": "ses_9", "seq": 1, "version": 1}));
    }

    #[test]
    fn typed_helpers_publish_spec_type_strings() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();

        bus.text_delta("ses_1", serde_json::json!({"delta": "hi"}));
        let ev = rx.try_recv().expect("text_delta published");
        assert_eq!(ev["type"], "session.text.delta");
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(sorted_keys(&ev["data"]), ["delta", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");

        bus.tool_success("ses_1", serde_json::json!({"id": "call_1"}));
        let ev = rx.try_recv().expect("tool_success published");
        assert_eq!(ev["type"], "session.tool.success");
        assert_eq!(sorted_keys(&ev["data"]), ["id", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");

        bus.step_ended("ses_1", serde_json::json!({"finish": "stop"}));
        let ev = rx.try_recv().expect("step_ended published");
        assert_eq!(ev["type"], "session.step.ended");
        assert_eq!(sorted_keys(&ev["data"]), ["finish", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");
    }

    fn query(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect()
    }

    fn type_values(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn parse_event_types_absent_or_empty_means_unfiltered() {
        // Upstream: omitted `types` -> all events; empty filter -> all events.
        assert_eq!(parse_event_types(&[]), None);
        assert_eq!(parse_event_types(&query(&[("location[directory]", "/tmp")])), None);
        assert_eq!(parse_event_types(&query(&[("types", "")])), None);
        assert_eq!(parse_event_types(&query(&[("types", ",,")])), None);
    }

    #[test]
    fn parse_event_types_ignores_singular_type_param() {
        // Upstream param is `types` (plural); `type=` carries no filter.
        assert_eq!(parse_event_types(&query(&[("type", "session.created")])), None);
    }

    #[test]
    fn parse_event_types_single_repeated_and_comma_values() {
        assert_eq!(
            parse_event_types(&query(&[("types", "session.created")])),
            Some(vec!["session.created".to_string()])
        );
        // ArrayEnsure + repeated params collect in order.
        assert_eq!(
            parse_event_types(&query(&[("types", "session.created"), ("types", "credential.switched")])),
            Some(vec!["session.created".to_string(), "credential.switched".to_string()])
        );
        assert_eq!(
            parse_event_types(&query(&[("types", "session.created,credential.switched")])),
            Some(vec!["session.created".to_string(), "credential.switched".to_string()])
        );
        // Mixed forms combine; unrelated params are skipped.
        assert_eq!(
            parse_event_types(&query(&[
                ("types", "session.created"),
                ("other", "x"),
                ("types", "credential.switched,session.deleted"),
            ])),
            Some(vec![
                "session.created".to_string(),
                "credential.switched".to_string(),
                "session.deleted".to_string()
            ])
        );
    }

    #[test]
    fn parse_event_types_trims_dedupes_and_preserves_case() {
        assert_eq!(
            parse_event_types(&query(&[("types", " session.created ,,session.created, Session.Created ")])),
            Some(vec!["session.created".to_string(), "Session.Created".to_string()])
        );
    }

    #[test]
    fn parse_event_types_passes_through_rpc_and_unknown_values() {
        // No literal validation in the pure parser: `rpc.*` plugin types
        // and unknown strings survive (they just never match a bus event).
        assert_eq!(
            parse_event_types(&query(&[("types", "rpc.custom"), ("types", "bogus.type")])),
            Some(vec!["rpc.custom".to_string(), "bogus.type".to_string()])
        );
    }

    #[test]
    fn validate_event_type_values_accepts_empty_and_noncontrol_values() {
        // Empty filter is unfiltered upstream, not an error.
        assert_eq!(validate_event_type_values(&[]), Ok(()));
        // Only empty-after-trim and control characters are rejected:
        // unknown literals, `rpc.*`, mixed case, interior and
        // surrounding spaces all pass (no literal-set membership here).
        assert_eq!(
            validate_event_type_values(&type_values(&[
                "session.created",
                "credential.switched",
                "rpc.custom",
                "bogus.type",
                "server.connected",
                "Session.Created",
                "session created",
                " session.created ",
            ])),
            Ok(())
        );
    }

    #[test]
    fn validate_event_type_values_rejects_empty_after_trim() {
        for bad in ["", "   ", "\t\n "] {
            assert_eq!(
                validate_event_type_values(&type_values(&[bad])),
                Err("event type must not be empty".to_string()),
                "rejected value: {bad:?}"
            );
        }
        // One bad value rejects the whole filter, wherever it sits.
        assert!(validate_event_type_values(&type_values(&["session.created", ""])).is_err());
        assert!(validate_event_type_values(&type_values(&["", "session.created"])).is_err());
    }

    #[test]
    fn validate_event_type_values_rejects_control_characters() {
        for bad in ["session.\tcreated", "session.created\n", "a\0b", "a\u{1}b", "a\u{7f}b"] {
            let err = validate_event_type_values(&type_values(&[bad])).expect_err("control character rejected");
            assert!(err.contains("control character"), "message for {bad:?}: {err}");
        }
        // The offending codepoint is reported (`\t` == U+0009).
        let err = validate_event_type_values(&type_values(&["a\tb"])).expect_err("tab rejected");
        assert!(err.contains("U+0009"), "message names codepoint: {err}");
    }

    #[test]
    fn validate_event_type_values_composes_with_parse_event_types() {
        let parsed = parse_event_types(&query(&[("types", "session.created,credential.switched")])).expect("filter present");
        assert_eq!(validate_event_type_values(&parsed), Ok(()));
        // Parsing drops empty segments, but an interior control
        // character survives trimming and is caught here.
        let parsed = parse_event_types(&query(&[("types", "session.created,,session.\tcreated")])).expect("filter present");
        assert!(validate_event_type_values(&parsed).is_err());
    }

    #[test]
    fn matches_types_none_or_empty_filter_matches_everything() {
        // Upstream: `types?.length ? new Set(types) : undefined` — an
        // omitted or empty filter is unfiltered.
        for event_type in ["session.created", "credential.switched", "server.connected", "bogus.type"] {
            assert!(matches_types(event_type, &None), "None matches {event_type}");
            assert!(matches_types(event_type, &Some(vec![])), "empty matches {event_type}");
        }
    }

    #[test]
    fn matches_types_is_exact_case_sensitive_set_membership() {
        // Mirrors event-feed.test.ts:72-95: filtered to
        // `credential.switched`, only that type is delivered.
        let filter = Some(type_values(&["credential.switched"]));
        assert!(matches_types("credential.switched", &filter));
        assert!(!matches_types("session.created", &filter));

        let filter = Some(type_values(&["session.created", "credential.switched"]));
        assert!(matches_types("session.created", &filter));
        assert!(matches_types("credential.switched", &filter));
        assert!(!matches_types("session.deleted", &filter));

        // Case-sensitive literals; unknown filter values never match
        // a real bus event type (pure set membership, no validation).
        let filter = Some(type_values(&["Session.Created"]));
        assert!(!matches_types("session.created", &filter));
        let filter = Some(type_values(&["bogus.type"]));
        assert!(!matches_types("session.created", &filter));
        assert!(matches_types("bogus.type", &filter));
    }

    #[test]
    fn matches_types_composes_with_parse_event_types() {
        let filter = parse_event_types(&query(&[("types", "credential.switched")]));
        assert!(matches_types("credential.switched", &filter));
        assert!(!matches_types("session.created", &filter));

        let filter = parse_event_types(&query(&[("types", "session.created"), ("types", "credential.switched")]));
        assert!(matches_types("session.created", &filter));
        assert!(matches_types("credential.switched", &filter));
        assert!(!matches_types("session.deleted", &filter));

        // Absent/empty params parse to `None` = unfiltered.
        let filter = parse_event_types(&query(&[("types", "")]));
        assert!(matches_types("session.created", &filter));
        assert_eq!(filter, None);
    }

    #[test]
    fn event_matches_filter_none_or_empty_matches_every_shape() {
        // Upstream: `types?.length ? new Set(types) : undefined` — an
        // omitted or empty filter never skips, even typeless or
        // non-object frames.
        let events = [
            json!({"id": "evt_1", "created": 1, "type": "session.created", "data": {}}),
            json!({"type": "experimental.space.updated", "data": {"space": "alpha"}}),
            json!({"type": 1}),
            json!({}),
            json!("session.created"),
            json!(["session.created"]),
            Value::Null,
        ];
        for ev in &events {
            assert!(event_matches_filter(ev, None), "None matches {ev}");
            assert!(event_matches_filter(ev, Some(&[])), "empty matches {ev}");
        }
    }

    #[test]
    fn event_matches_filter_is_exact_top_level_type_membership() {
        let cases: Vec<(Value, Vec<String>, bool)> = vec![
            // Exact top-level `type` in the set passes; anything else fails.
            (json!({"type": "session.created"}), type_values(&["session.created"]), true),
            (json!({"type": "session.created"}), type_values(&["credential.switched"]), false),
            (
                json!({"type": "credential.switched"}),
                type_values(&["session.created", "credential.switched"]),
                true,
            ),
            // Case-sensitive literals, no trimming.
            (json!({"type": "session.created"}), type_values(&["Session.Created"]), false),
            (json!({"type": "session.created"}), type_values(&[" session.created "]), false),
            // Top-level type only: a `type` inside `data` is payload, ignored.
            (
                json!({"data": {"type": "session.created"}}),
                type_values(&["session.created"]),
                false,
            ),
            (
                json!({"type": "session.deleted", "data": {"type": "session.created"}}),
                type_values(&["session.created"]),
                false,
            ),
            (
                json!({"type": "session.deleted", "data": {"type": "session.created"}}),
                type_values(&["session.deleted"]),
                true,
            ),
            // Missing/non-string type and non-objects never match a real filter.
            (json!({}), type_values(&["session.created"]), false),
            (json!({"type": 1}), type_values(&["session.created"]), false),
            (json!({"type": null}), type_values(&["session.created"]), false),
            (json!("session.created"), type_values(&["session.created"]), false),
            (json!(["session.created"]), type_values(&["session.created"]), false),
            (Value::Null, type_values(&["session.created"]), false),
            // The seed frame is not in the query enum; filtered through
            // here it would drop, which is why handlers send it ahead
            // of filtering (see fn docs) — with no filter it passes.
            (json!({"type": "server.connected"}), type_values(&["session.created"]), false),
            (json!({"type": "server.connected"}), type_values(&["server.connected"]), true),
        ];
        for (ev, filter, want) in &cases {
            assert_eq!(event_matches_filter(ev, Some(filter)), *want, "event {ev} filter {filter:?}");
        }
    }

    #[test]
    fn event_matches_filter_has_no_prefix_or_wildcard_patterns() {
        // Upstream is `Set.has(event.type)`: `*` is a literal character,
        // there is no `space.*`-style prefix matching.
        let space_updated = json!({"type": "experimental.space.updated", "data": {"space": "alpha"}});
        for pattern in ["space.*", "experimental.space.*", "experimental.*", "*"] {
            assert!(
                !event_matches_filter(&space_updated, Some(&type_values(&[pattern]))),
                "pattern {pattern:?} must not match experimental.space.updated"
            );
        }
        // Even a bare prefix without `*` is not a prefix match.
        assert!(!event_matches_filter(&space_updated, Some(&type_values(&["experimental.space"]))));
        let created = json!({"type": "session.created"});
        assert!(!event_matches_filter(&created, Some(&type_values(&["session.*"]))));
        assert!(!event_matches_filter(&created, Some(&type_values(&["session"]))));
        // The exact literal does match — and only its own literal.
        assert!(event_matches_filter(
            &space_updated,
            Some(&type_values(&["experimental.space.updated"]))
        ));
        assert!(!event_matches_filter(
            &space_updated,
            Some(&type_values(&["experimental.space.deleted"]))
        ));
    }

    #[test]
    fn event_matches_filter_composes_with_parse_and_envelopes() {
        let bus = EventBus::new();
        let ev = bus.envelope("session.created", Some("ses_1"), Value::Null);
        assert_eq!(ev["type"], "session.created");

        let filter = parse_event_types(&query(&[("types", "credential.switched")]));
        assert!(!event_matches_filter(&ev, filter.as_deref()));
        let filter = parse_event_types(&query(&[("types", "session.created")]));
        assert!(event_matches_filter(&ev, filter.as_deref()));
        // Absent param parses to None = unfiltered.
        let filter = parse_event_types(&query(&[]));
        assert!(event_matches_filter(&ev, filter.as_deref()));

        // Real `connected_envelope` shape carries its type top-level too.
        let seed = bus.connected_envelope("stream-1");
        assert!(event_matches_filter(&seed, None));
        let filter = parse_event_types(&query(&[("types", "session.created")]));
        assert!(!event_matches_filter(&seed, filter.as_deref()));
    }

    #[test]
    fn stream_id_is_lowercase_uuidv4() {
        let id = stream_id();
        assert_eq!(id.len(), 36, "uuid length: {id}");
        let chars: Vec<char> = id.chars().collect();
        for pos in [8usize, 13, 18, 23] {
            assert_eq!(chars[pos], '-', "hyphen at {pos}: {id}");
        }
        assert_eq!(chars[14], '4', "version nibble: {id}");
        assert!(matches!(chars[19], '8' | '9' | 'a' | 'b'), "variant nibble: {id}");
        assert!(
            id.chars().all(|c| c == '-' || c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "lowercase hex only: {id}"
        );
    }

    #[test]
    fn stream_id_unique_per_call() {
        let seen: HashSet<String> = (0..100).map(|_| stream_id()).collect();
        assert_eq!(seen.len(), 100, "every stream gets its own ID");
    }

    #[test]
    fn connected_envelope_carries_generated_stream_id() {
        let bus = EventBus::new();
        let stream = stream_id();
        let ev = bus.connected_envelope(&stream);
        assert_eq!(sorted_keys(&ev), ["data", "id", "type"]);
        assert_eq!(ev["type"], "server.connected");
        assert_eq!(ev["data"]["stream"], stream.as_str());
    }

    #[test]
    fn subscriber_capacity_matches_upstream() {
        // Upstream `SubscriberCapacity = 4_096` (event-feed.ts).
        assert_eq!(SUBSCRIBER_CAPACITY, 4096);
    }

    #[test]
    fn lagged_is_terminal_is_const_true() {
        // Upstream overflow deletes/fails only the slow subscriber.
        const TERMINAL: bool = LAGGED_IS_TERMINAL;
        assert!(TERMINAL);
        assert!(lagged_is_terminal());
        assert_eq!(LAGGED_IS_TERMINAL, lagged_is_terminal());
    }

    #[test]
    fn lagged_receiver_errors_but_fast_subscriber_still_receives() {
        // Bus-level premise for `lagged_is_terminal`: overflow hits
        // only the receiver that fell behind (main maps it to `None`,
        // ending that stream); a keeping-up receiver is unaffected.
        let bus = EventBus::new();
        let mut slow = bus.subscribe();
        let mut fast = bus.subscribe();
        for i in 0..SUBSCRIBER_CAPACITY + 8 {
            bus.publish(json!(i));
            assert_eq!(fast.try_recv().expect("fast receiver keeps up"), json!(i));
        }
        bus.publish(json!("sentinel"));
        assert!(
            matches!(slow.try_recv(), Err(broadcast::error::TryRecvError::Lagged(_))),
            "slow receiver overflowed"
        );
        assert_eq!(fast.try_recv().expect("fast receiver unaffected"), json!("sentinel"));
    }

    #[test]
    fn encode_event_serializes_values_to_json_text() {
        assert_eq!(encode_event(&json!({"type": "session.created"})), "{\"type\":\"session.created\"}");
        assert_eq!(encode_event(&Value::Null), "null");
        assert_eq!(encode_event(&json!([1, "a"])), "[1,\"a\"]");
        assert_eq!(encode_event(&json!("a\"b")), "\"a\\\"b\"");
        // Envelope round-trips through the encoded text unchanged.
        let bus = EventBus::new();
        let ev = bus.envelope("session.idle", Some("ses_1"), Value::Null);
        let text = encode_event(&ev);
        assert_eq!(text, serde_json::to_string(&ev).expect("event serializes"));
        assert_eq!(serde_json::from_str::<Value>(&text).expect("encoded text parses"), ev);
    }

    #[test]
    fn try_serialize_is_encode_event_alias() {
        for v in [
            json!({"type": "session.created", "data": {"sessionID": "ses_1"}}),
            Value::Null,
            json!("hi"),
            json!(42),
        ] {
            assert_eq!(try_serialize(&v), encode_event(&v));
        }
        let bus = EventBus::new();
        let ev = bus.connected_envelope("stream-1");
        assert_eq!(try_serialize(&ev), encode_event(&ev));
    }

    #[test]
    fn status_updated_matches_session_status_updated_schema() {
        let bus = EventBus::new();
        let ev = bus.status_updated("ses_1", "busy");
        // Schema SessionStatusUpdated: required id+created+type+data,
        // type literal is "session.status" (no ".updated" suffix).
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert!(ev["id"].as_str().expect("id is a string").starts_with("evt_"));
        assert!(ev["created"].is_number());
        assert_eq!(ev["type"], "session.status");
        // data is exactly {sessionID, status}; status is a SessionStatus
        // object ({type:"idle"|"busy"|"retry",...}), not a bare string.
        assert_eq!(sorted_keys(&ev["data"]), ["sessionID", "status"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");
        assert_eq!(ev["data"]["status"], serde_json::json!({"type": "busy"}));

        let ev = bus.status_updated("ses_2", "idle");
        assert_eq!(ev["data"]["status"], serde_json::json!({"type": "idle"}));
        assert_eq!(ev["data"]["sessionID"], "ses_2");
    }

    #[test]
    fn session_idle_via_envelope_merges_session_id() {
        let bus = EventBus::new();
        // Schema data is exactly {sessionID}.
        let ev = bus.session_idle("ses_1", Value::Null);
        assert_eq!(sorted_keys(&ev), ["created", "data", "id", "type"]);
        assert_eq!(ev["type"], "session.idle");
        assert_eq!(sorted_keys(&ev["data"]), ["sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_1");

        // Extra payload keys survive; the explicit session_id wins.
        let ev = bus.session_idle("ses_new", serde_json::json!({"sessionID": "ses_old", "extra": 1}));
        assert_eq!(ev["type"], "session.idle");
        assert_eq!(sorted_keys(&ev["data"]), ["extra", "sessionID"]);
        assert_eq!(ev["data"]["sessionID"], "ses_new");
    }

    #[test]
    fn server_connected_alias_matches_connected_envelope() {
        let bus = EventBus::new();
        for ev in [bus.connected_envelope("stream-1"), bus.server_connected("stream-1")] {
            // Exact upstream initial frame: id + type + data.stream, no created.
            assert_eq!(sorted_keys(&ev), ["data", "id", "type"]);
            assert!(!ev.as_object().expect("object").contains_key("created"));
            assert!(ev["id"].as_str().expect("id is a string").starts_with("evt_"));
            assert_eq!(ev["type"], "server.connected");
            assert_eq!(sorted_keys(&ev["data"]), ["stream"]);
            assert_eq!(ev["data"]["stream"], "stream-1");
        }
    }

    #[test]
    fn durable_type_table_matches_spec_and_version_map() {
        assert_eq!(crate::types::DURABLE_EVENT_TYPES.len(), 50);
        let mut v2: Vec<&str> = crate::types::DURABLE_EVENT_TYPES
            .iter()
            .copied()
            .filter(|ty| crate::types::durable_event_version(ty) == Some(2))
            .collect();
        v2.sort_unstable();
        assert_eq!(
            v2,
            [
                "session.deleted",
                "session.forked",
                "session.instructions.updated",
                "session.tool.failed",
                "session.tool.success",
            ]
        );
        for ty in crate::types::DURABLE_EVENT_TYPES {
            assert_eq!(crate::types::durable_event_version(ty).is_some(), true, "{ty}");
            let envelope = EventBus::new().envelope(ty, Some("ses_v"), json!({}));
            assert_eq!(sorted_keys(&envelope), ["created", "data", "durable", "id", "type"], "{ty}");
            assert_eq!(envelope["durable"]["aggregateID"], "ses_v", "{ty}");
            assert_eq!(envelope["durable"]["seq"], 1, "{ty}");
            assert_eq!(
                envelope["durable"]["version"],
                crate::types::durable_event_version(ty).unwrap(),
                "{ty}"
            );
        }
        for ty in [
            "session.text.delta",
            "session.reasoning.delta",
            "session.tool.input.delta",
            "session.tool.progress",
            "session.compaction.delta",
            "session.status",
            "session.idle",
            "session.updated",
            "permission.asked",
            "credential.updated",
            "shell.created",
        ] {
            assert_eq!(crate::types::durable_event_version(ty), None, "{ty}");
            let envelope = EventBus::new().envelope(ty, Some("ses_v"), json!({}));
            assert_eq!(sorted_keys(&envelope), ["created", "data", "id", "type"], "{ty}");
        }
    }

    #[test]
    fn durable_sequences_are_per_aggregate_and_skip_transient_events() {
        let bus = EventBus::new();
        let first = bus.envelope("session.created", Some("ses_a"), json!({}));
        let transient = bus.envelope("session.text.delta", Some("ses_a"), json!({"delta": "x"}));
        let second = bus.envelope("session.renamed", Some("ses_a"), json!({"title": "t"}));
        let other = bus.envelope("session.created", Some("ses_b"), json!({}));
        assert_eq!(first["durable"], json!({"aggregateID": "ses_a", "seq": 1, "version": 1}));
        assert!(transient.get("durable").is_none(), "transient event must not carry durable");
        assert_eq!(second["durable"], json!({"aggregateID": "ses_a", "seq": 2, "version": 1}));
        assert_eq!(other["durable"], json!({"aggregateID": "ses_b", "seq": 1, "version": 1}));
        let v2 = bus.envelope("session.tool.success", Some("ses_a"), json!({}));
        assert_eq!(v2["durable"], json!({"aggregateID": "ses_a", "seq": 3, "version": 2}));
        let deleted = bus.envelope("session.deleted", Some("ses_a"), json!({}));
        assert_eq!(deleted["durable"], json!({"aggregateID": "ses_a", "seq": 4, "version": 2}));
        // worktree.resolved has no sessionID; its aggregate is projectID.
        let worktree = bus.envelope("worktree.resolved", None, json!({"projectID": "prj_1"}));
        assert_eq!(worktree["durable"], json!({"aggregateID": "prj_1", "seq": 1, "version": 1}));
    }

    #[test]
    fn raw_publish_enriches_durable_events_once_and_filtered_frames_share_it() {
        let bus = EventBus::new();
        let mut sub = bus.subscribe_filtered(Some(vec!["session.created".to_string()]));
        bus.publish(json!({"type": "session.created", "data": {"sessionID": "ses_raw"}}));
        let frame = sub.try_recv().expect("filtered durable frame");
        let parsed: Value = serde_json::from_str(&frame).expect("valid frame");
        assert_eq!(parsed["durable"], json!({"aggregateID": "ses_raw", "seq": 1, "version": 1}));
        // Already-durable envelopes are not renumbered by publish.
        let prepared = bus.envelope("session.created", Some("ses_raw"), json!({"already": true}));
        assert_eq!(prepared["durable"]["seq"], 2);
        bus.publish(prepared);
        let frame = sub.try_recv().expect("second filtered frame");
        let parsed: Value = serde_json::from_str(&frame).expect("valid frame");
        assert_eq!(parsed["durable"], json!({"aggregateID": "ses_raw", "seq": 2, "version": 1}));
        // Non-durable raw publish untouched.
        bus.publish(json!({"type": "session.text.delta", "data": {"sessionID": "ses_raw", "delta": "x"}}));
        let mut all = bus.subscribe();
        bus.publish(json!({"type": "session.text.delta", "data": {"sessionID": "ses_raw", "delta": "y"}}));
        let ev = all.try_recv().expect("raw transient");
        assert!(ev.get("durable").is_none());
    }

    #[test]
    fn durable_sequence_persists_across_bus_instances_via_attached_db() {
        use std::sync::Arc;
        let db = Arc::new(crate::storage::Db::in_memory().expect("in-memory db"));
        let first_bus = EventBus::new();
        first_bus.attach_db(Arc::clone(&db));
        let ev1 = first_bus.envelope("session.created", Some("ses_db"), json!({}));
        assert_eq!(ev1["durable"]["seq"], 1);
        let ev2 = first_bus.envelope("session.renamed", Some("ses_db"), json!({}));
        assert_eq!(ev2["durable"]["seq"], 2);
        // A fresh bus (server restart) attached to the same store continues.
        let second_bus = EventBus::new();
        second_bus.attach_db(db);
        let ev3 = second_bus.envelope("session.archived", Some("ses_db"), json!({}));
        assert_eq!(ev3["durable"]["seq"], 3);
    }

    #[test]
    fn execution_helpers_emit_minimal_session_id_data() {
        let bus = EventBus::new();
        let cases = [
            (bus.execution_started("ses_1"), "session.execution.started"),
            (bus.execution_succeeded("ses_1"), "session.execution.succeeded"),
            // Minimal per spec: data is {sessionID} only, although the
            // schema also requires data.error + durable (envelope omits
            // durable; see execution_failed docs).
            (bus.execution_failed("ses_1"), "session.execution.failed"),
        ];
        for (index, (ev, ty)) in cases.into_iter().enumerate() {
            assert_eq!(sorted_keys(&ev), ["created", "data", "durable", "id", "type"], "{ty}");
            assert!(ev["id"].as_str().expect("id is a string").starts_with("evt_"), "{ty}");
            assert!(ev["created"].is_number(), "{ty}");
            assert_eq!(ev["type"], ty);
            assert_eq!(sorted_keys(&ev["data"]), ["sessionID"], "{ty}");
            assert_eq!(ev["data"]["sessionID"], "ses_1", "{ty}");
            assert_eq!(
                ev["durable"],
                serde_json::json!({"aggregateID": "ses_1", "seq": index as i64 + 1, "version": 1}),
                "{ty}"
            );
        }
    }

    #[test]
    fn event_id_matches_upstream_ascending_format_and_is_monotonic() {
        // Upstream `ascending()` (identifier.ts): `evt_` + 12 hex
        // (timestamp_ms * 0x1000 + per-ms counter, low 48 bits) + 14
        // chars from [0-9A-Za-z] — 30 chars total, strictly increasing
        // in creation order.
        let bus = EventBus::new();
        let ids: Vec<String> = (0..200)
            .map(|_| {
                bus.envelope("session.created", None, Value::Null)["id"]
                    .as_str()
                    .expect("id string")
                    .to_string()
            })
            .collect();
        for id in &ids {
            assert_eq!(id.len(), 30, "evt_ + 26 chars: {id}");
            assert!(id.starts_with("evt_"), "prefix: {id}");
            let (hex, suffix) = id[4..].split_at(12);
            assert!(
                hex.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "12 lowercase hex timestamp/counter chars: {id}"
            );
            assert_eq!(suffix.len(), 14, "14-char random suffix: {id}");
            assert!(
                suffix.chars().all(|c| c.is_ascii_alphanumeric()),
                "suffix alphabet [0-9A-Za-z]: {id}"
            );
        }
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids strictly increase in creation order");
        let unique: HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "ids unique");
    }

    #[test]
    fn subscribe_event_types_schema_validation() {
        // The 105-literal snapshot pick: one entry per prefix family.
        assert_eq!(SUBSCRIBE_EVENT_TYPES.len(), 105);
        for ty in [
            "location.shutdown",
            "credential.switched",
            "session.created",
            "session.text.delta",
            "session.idle",
            "experimental.mcp.event",
        ] {
            assert!(is_subscribe_event_type(ty), "valid literal {ty}");
            assert_eq!(validate_subscribe_event_types(&type_values(&[ty])), Ok(()), "{ty}");
        }
        // `rpc.*` pattern alternative, any suffix (even empty).
        for ty in ["rpc.custom", "rpc.", "rpc.a.b.c"] {
            assert!(is_subscribe_event_type(ty), "valid rpc type {ty}");
        }
        assert_eq!(validate_subscribe_event_types(&type_values(&["rpc.custom"])), Ok(()));
        // Empty filter is unfiltered, not an error.
        assert_eq!(validate_subscribe_event_types(&[]), Ok(()));
        // Out-of-schema values fail: bogus, the unrequestable seed type,
        // extension-only space types, case variants, empty.
        for ty in [
            "bogus.type",
            "server.connected",
            "experimental.space.updated",
            "experimental.space.resync",
            "Session.Created",
            "session.updated",
            "",
        ] {
            assert!(!is_subscribe_event_type(ty), "invalid {ty:?}");
            assert!(validate_subscribe_event_types(&type_values(&[ty])).is_err(), "rejected {ty:?}");
        }
        // First bad value rejects the whole filter and is named.
        let err = validate_subscribe_event_types(&type_values(&["session.created", "bogus.type"])).expect_err("bogus rejected");
        assert!(err.contains("bogus.type"), "message names value: {err}");
    }

    #[test]
    fn is_public_event_gates_non_upstream_bus_types() {
        // Upstream `isOpenCodeEvent`: server.connected, ServerDefinitions, rpc.*.
        assert!(is_public_event(&json!({"type": "session.created"})));
        assert!(is_public_event(&json!({"type": "credential.switched"})));
        assert!(is_public_event(&json!({"type": "server.connected"})));
        assert!(is_public_event(&json!({"type": "rpc.plugin.event"})));
        // Local-only / extension-only / malformed frames are dropped.
        assert!(!is_public_event(&json!({"type": "session.updated"})));
        assert!(!is_public_event(&json!({"type": "session.compaction"})));
        assert!(!is_public_event(&json!({"type": "experimental.space.updated"})));
        assert!(!is_public_event(&json!({"type": "test.internal"})));
        assert!(!is_public_event(&json!({})));
        assert!(!is_public_event(&json!({"type": 1})));
        assert!(!is_public_event(&json!("session.created")));
        assert!(!is_public_event(&Value::Null));
    }
}

/// Broadcast channel for experimental space changes, separate from
/// [`EventBus`]'s main channel (see `docs/r6-space-events-notes.md`).
///
/// One ring carries every space's changes, tagged with a top-level
/// `space` string by [`Self::publish_space`]; per-stream routing is
/// the SSE handler's job — it subscribes once via
/// [`Self::subscribe_space`], keeps only frames whose tag matches a
/// space that stream subscribed to (e.g. with [`matches_space`]), and
/// forwards those unfiltered by the `types` query filter that applies
/// to the main channel. Capacity is [`SUBSCRIBER_CAPACITY`] (4096),
/// the same ring size as the main bus.
#[derive(Clone)]
pub struct SpaceBus {
    tx: broadcast::Sender<Value>,
}

impl Default for SpaceBus {
    fn default() -> Self {
        Self::new()
    }
}

impl SpaceBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(SUBSCRIBER_CAPACITY);
        Self { tx }
    }

    /// Clone of the raw sender for this channel: receivers from
    /// [`Self::subscribe_space`] receive what is sent on it, untagged.
    /// Prefer [`Self::publish_space`], which tags before sending.
    #[must_use]
    pub fn sender(&self) -> broadcast::Sender<Value> {
        self.tx.clone()
    }

    /// Publish one space `change` to every subscriber, tagged as
    /// `{space, ...change}`: an object change is sent as an object
    /// with `space` set to the `space` argument (the explicit
    /// argument wins over a `space` key already in `change`, so a
    /// caller cannot misroute a change into another space) and all
    /// other fields preserved; a non-object change is wrapped as
    /// `{space, data: change}`. No envelope is built — a caller that
    /// wants a V2 wire frame builds it first (e.g. via
    /// [`EventBus::envelope`]) and passes it as `change`. With no
    /// subscribers the change is dropped, never queued or panicking,
    /// matching [`EventBus::publish`].
    pub fn publish_space(&self, space: &str, change: Value) {
        let _ = self.tx.send(tag_space_change(space, change));
    }

    /// Subscribe to the (single, all-spaces) space channel. Callers
    /// filter per stream by the `space` tag; see [`matches_space`].
    pub fn subscribe_space(&self) -> broadcast::Receiver<Value> {
        self.tx.subscribe()
    }

    /// Alias for [`Self::subscribe_space`].
    pub fn subscribe_spaces(&self) -> broadcast::Receiver<Value> {
        self.tx.subscribe()
    }
}

/// Tag `change` for broadcast on the space channel: `{space, ...change}`
/// for objects (explicit `space` argument wins), `{space, data: change}`
/// for everything else.
fn tag_space_change(space: &str, change: Value) -> Value {
    match change {
        Value::Object(mut map) => {
            map.insert("space".to_string(), Value::String(space.to_string()));
            Value::Object(map)
        }
        other => serde_json::json!({"space": space, "data": other}),
    }
}

/// Whether `value` carries top-level `space` tag equal to `space`
/// (as added by [`SpaceBus::publish_space`]). Non-objects and objects
/// without a string `space` never match. This is the per-stream
/// routing check for space-channel frames in the SSE handler, the
/// analogue of [`matches_types`] for the main channel — but note the
/// handler must not also run space frames through the `types` filter.
#[must_use]
#[allow(dead_code)]
pub fn matches_space(value: &Value, space: &str) -> bool {
    value.get("space").and_then(Value::as_str) == Some(space)
}

impl EventBus {
    /// Publish one space change on the space channel, tagged
    /// `{space, ...change}`; see [`SpaceBus::publish_space`]. This
    /// never reaches main-channel subscribers ([`Self::subscribe`]).
    pub fn publish_space(&self, space: &str, change: Value) {
        self.space_bus.publish_space(space, change);
    }

    /// Subscribe to the space channel (all spaces, tagged); see
    /// [`SpaceBus::subscribe_space`].
    pub fn subscribe_space(&self) -> broadcast::Receiver<Value> {
        self.space_bus.subscribe_space()
    }

    /// Alias for [`Self::subscribe_space`], over the same channel as
    /// the `spaces` sender field.
    pub fn subscribe_spaces(&self) -> broadcast::Receiver<Value> {
        self.space_bus.subscribe_space()
    }
}

#[cfg(test)]
mod space_bus_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn space_bus_publish_space_tags_and_preserves_change_fields() {
        let bus = SpaceBus::new();
        let mut rx = bus.subscribe_space();
        bus.publish_space("alpha", json!({"key": "k", "value": "v", "revision": 3}));
        let ev = rx.try_recv().expect("publish_space published");
        assert_eq!(ev, json!({"space": "alpha", "key": "k", "value": "v", "revision": 3}));
    }

    #[test]
    fn space_bus_explicit_space_wins_and_envelope_fields_survive() {
        let bus = SpaceBus::new();
        let mut rx = bus.subscribe_space();
        // Envelope-shaped change: type/data preserved verbatim, the
        // explicit space argument wins over any `space` in the change.
        bus.publish_space(
            "alpha",
            json!({"id": "evt_1", "type": "experimental.space.updated", "space": "bogus", "data": {"key": "k"}}),
        );
        let ev = rx.try_recv().expect("publish_space published");
        assert_eq!(ev["space"], "alpha");
        assert_eq!(ev["id"], "evt_1");
        assert_eq!(ev["type"], "experimental.space.updated");
        assert_eq!(ev["data"], json!({"key": "k"}));
    }

    #[test]
    fn space_bus_non_object_change_wrapped_under_data() {
        let bus = SpaceBus::new();
        let mut rx = bus.subscribe_space();
        bus.publish_space("alpha", json!("hi"));
        assert_eq!(
            rx.try_recv().expect("string change published"),
            json!({"space": "alpha", "data": "hi"})
        );
        bus.publish_space("alpha", Value::Null);
        assert_eq!(
            rx.try_recv().expect("null change published"),
            json!({"space": "alpha", "data": null})
        );
    }

    #[test]
    fn space_bus_publish_with_no_subscribers_drops_without_panic() {
        let bus = SpaceBus::new();
        // No receivers yet: dropped, not queued for later subscribers.
        bus.publish_space("alpha", json!({"key": "k"}));
        let mut rx = bus.subscribe_space();
        assert!(matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    }

    #[test]
    fn event_bus_space_and_main_channels_are_separate() {
        let bus = EventBus::new();
        let mut main_rx = bus.subscribe();
        let mut space_rx = bus.subscribe_space();

        bus.publish(json!({"type": "session.created"}));
        assert_eq!(space_rx.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        assert_eq!(
            main_rx.try_recv().expect("main publish received"),
            json!({
                "type": "session.created",
                "durable": {"aggregateID": "", "seq": 1, "version": 1}
            })
        );

        bus.publish_space("alpha", json!({"key": "k"}));
        assert_eq!(main_rx.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        assert_eq!(
            space_rx.try_recv().expect("space publish received"),
            json!({"space": "alpha", "key": "k"})
        );
    }

    #[test]
    fn event_bus_spaces_field_and_space_bus_share_one_channel() {
        let bus = EventBus::new();
        // Published through the typed wrapper, received via the raw
        // `spaces` sender's subscribers...
        let mut raw_rx = bus.spaces.subscribe();
        bus.space_bus.publish_space("alpha", json!({"key": "k"}));
        assert_eq!(raw_rx.try_recv().expect("via spaces sender"), json!({"space": "alpha", "key": "k"}));
        // ...and published via EventBus, received via space_bus.
        let mut typed_rx = bus.space_bus.subscribe_space();
        bus.publish_space("beta", json!({"key": "k2"}));
        assert_eq!(typed_rx.try_recv().expect("via space_bus"), json!({"space": "beta", "key": "k2"}));
    }

    #[test]
    fn subscribe_space_aliases_each_receive_every_change() {
        // `Default` is `new()`; singular and plural subscribe spellings
        // on both types receive the same tagged change.
        let bus = EventBus::default();
        let mut a = bus.subscribe_space();
        let mut b = bus.subscribe_spaces();
        let mut c = bus.space_bus.subscribe_spaces();
        bus.publish_space("alpha", json!({"key": "k", "revision": 1}));
        let expected = json!({"space": "alpha", "key": "k", "revision": 1});
        assert_eq!(a.try_recv().expect("subscribe_space"), expected);
        assert_eq!(b.try_recv().expect("subscribe_spaces"), expected);
        assert_eq!(c.try_recv().expect("space_bus.subscribe_spaces"), expected);
    }

    #[test]
    fn matches_space_reads_top_level_tag_only() {
        let tagged = json!({"space": "alpha", "key": "k"});
        assert!(matches_space(&tagged, "alpha"));
        assert!(!matches_space(&tagged, "beta"));
        assert!(!matches_space(&tagged, ""));
        // Missing, non-string, nested-only tags and non-objects never match.
        assert!(!matches_space(&json!({"key": "k"}), "alpha"));
        assert!(!matches_space(&json!({"space": 1}), "alpha"));
        assert!(!matches_space(&json!({"data": {"space": "alpha"}}), "alpha"));
        assert!(!matches_space(&json!("alpha"), "alpha"));
    }
}

/// Registry of live SSE streams and the spaces each stream subscribed
/// to (keyed by the `server.connected` seed stream id), implementing
/// `docs/r6-space-events-notes.md` section 3.3.
///
/// The SSE handler registers a stream on connect
/// ([`EventBus::register_stream`]), consults [`Self::spaces_for`] to
/// decide which space-channel frames to forward to that stream (via
/// [`matches_space`]), and unregisters it on disconnect
/// ([`Self::unregister`]). `experimental.space.subscribe` /
/// `unsubscribe` add/remove space names ([`Self::add_spaces`] /
/// [`Self::remove_spaces`]).
///
/// A registered stream with no spaces is distinct from an unknown
/// stream: [`Self::spaces_for`] returns `Some(empty)` for the former
/// and `None` for the latter, and subscribe/unsubscribe on an unknown
/// id fail (see [`EventBus::subscribe_spaces_for`]).
#[derive(Default)]
pub struct StreamRegistry {
    streams: Mutex<HashMap<String, HashSet<String>>>,
}

impl StreamRegistry {
    pub fn new() -> Self {
        Self {
            streams: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, HashSet<String>>> {
        self.streams.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register `id` with an empty subscribed-space set. Idempotent:
    /// re-registering an existing id preserves its subscriptions.
    pub fn register(&self, id: &str) {
        self.lock().entry(id.to_string()).or_default();
    }

    /// Add `spaces` to `id`'s subscribed set (duplicates collapse).
    /// Returns whether `id` is registered; an unknown id is not
    /// created.
    pub fn add_spaces<S: AsRef<str>>(&self, id: &str, spaces: impl IntoIterator<Item = S>) -> bool {
        let mut streams = self.lock();
        match streams.get_mut(id) {
            None => false,
            Some(set) => {
                set.extend(spaces.into_iter().map(|s| s.as_ref().to_string()));
                true
            }
        }
    }

    /// Remove `spaces` from `id`'s subscribed set (absent names are
    /// ignored; the stream stays registered even when its set becomes
    /// empty). Returns whether `id` is registered.
    pub fn remove_spaces<S: AsRef<str>>(&self, id: &str, spaces: impl IntoIterator<Item = S>) -> bool {
        let mut streams = self.lock();
        match streams.get_mut(id) {
            None => false,
            Some(set) => {
                for space in spaces {
                    set.remove(space.as_ref());
                }
                true
            }
        }
    }

    /// Drop `id`'s registration entirely (stream disconnect).
    /// Returns whether it was registered.
    pub fn unregister(&self, id: &str) -> bool {
        self.lock().remove(id).is_some()
    }

    /// Snapshot clone of `id`'s subscribed spaces, or `None` when
    /// `id` is not registered.
    #[must_use]
    pub fn spaces_for(&self, id: &str) -> Option<HashSet<String>> {
        self.lock().get(id).cloned()
    }

    /// Whether `id` is currently registered (regardless of whether
    /// it has subscribed to any spaces yet).
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.lock().contains_key(id)
    }
}

impl EventBus {
    /// Register a freshly seeded stream id (see [`stream_id`]) with
    /// no subscribed spaces; see [`StreamRegistry::register`].
    pub fn register_stream(&self, id: &str) {
        self.streams.register(id);
    }

    /// Add `spaces` to stream `id`'s subscribed set. Returns
    /// `Err("stream_not_found")` — exactly the string
    /// `crate::space::STREAM_NOT_FOUND`, mapping to HTTP
    /// `400 {kind:"stream_not_found", field:"stream"}` — when `id`
    /// is not registered, without creating a registration.
    pub fn subscribe_spaces_for<S: AsRef<str>>(&self, id: &str, spaces: impl IntoIterator<Item = S>) -> Result<(), String> {
        if self.streams.add_spaces(id, spaces) {
            Ok(())
        } else {
            Err("stream_not_found".to_string())
        }
    }

    /// Remove `spaces` from stream `id`'s subscribed set (absent
    /// names ignored; stream stays registered). Same
    /// `stream_not_found` error as [`Self::subscribe_spaces_for`]
    /// when `id` is not registered.
    pub fn unsubscribe_spaces_for<S: AsRef<str>>(&self, id: &str, spaces: impl IntoIterator<Item = S>) -> Result<(), String> {
        if self.streams.remove_spaces(id, spaces) {
            Ok(())
        } else {
            Err("stream_not_found".to_string())
        }
    }
}

#[cfg(test)]
mod stream_registry_tests {
    use super::*;

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn register_creates_registered_stream_with_empty_set() {
        let reg = StreamRegistry::new();
        assert!(!reg.contains("s1"));
        assert_eq!(reg.spaces_for("s1"), None);
        reg.register("s1");
        assert!(reg.contains("s1"));
        assert_eq!(reg.spaces_for("s1"), Some(HashSet::new()));
        // `Default` is `new()`.
        assert!(!StreamRegistry::default().contains("s1"));
    }

    #[test]
    fn register_is_idempotent_and_preserves_subscriptions() {
        let reg = StreamRegistry::new();
        reg.register("s1");
        assert!(reg.add_spaces("s1", ["alpha"]));
        reg.register("s1");
        assert_eq!(reg.spaces_for("s1"), Some(set(&["alpha"])));
    }

    #[test]
    fn add_spaces_accumulates_and_dedupes() {
        let reg = StreamRegistry::new();
        reg.register("s1");
        assert!(reg.add_spaces("s1", ["alpha", "beta"]));
        assert!(reg.add_spaces("s1", ["beta", "gamma"]));
        assert_eq!(reg.spaces_for("s1"), Some(set(&["alpha", "beta", "gamma"])));
        // Owned strings and borrowed slices both accepted.
        assert!(reg.add_spaces("s1", vec!["delta".to_string()]));
        assert!(reg.add_spaces("s1", &["epsilon".to_string()]));
        assert_eq!(reg.spaces_for("s1"), Some(set(&["alpha", "beta", "gamma", "delta", "epsilon"])));
    }

    #[test]
    fn add_spaces_unknown_stream_fails_without_creating_it() {
        let reg = StreamRegistry::new();
        assert!(!reg.add_spaces("nope", ["alpha"]));
        assert!(!reg.contains("nope"));
        assert_eq!(reg.spaces_for("nope"), None);
    }

    #[test]
    fn remove_spaces_drops_named_spaces_and_keeps_registration() {
        let reg = StreamRegistry::new();
        reg.register("s1");
        assert!(reg.add_spaces("s1", ["alpha", "beta", "gamma"]));
        // Absent names ignored; removing all leaves `Some(empty)`.
        assert!(reg.remove_spaces("s1", ["beta", "absent"]));
        assert_eq!(reg.spaces_for("s1"), Some(set(&["alpha", "gamma"])));
        assert!(reg.remove_spaces("s1", ["alpha", "gamma"]));
        assert!(reg.contains("s1"));
        assert_eq!(reg.spaces_for("s1"), Some(HashSet::new()));
    }

    #[test]
    fn remove_spaces_unknown_stream_fails() {
        let reg = StreamRegistry::new();
        assert!(!reg.remove_spaces("nope", ["alpha"]));
    }

    #[test]
    fn unregister_removes_registration_and_reports_existence() {
        let reg = StreamRegistry::new();
        reg.register("s1");
        assert!(reg.add_spaces("s1", ["alpha"]));
        assert!(reg.unregister("s1"));
        assert!(!reg.contains("s1"));
        assert_eq!(reg.spaces_for("s1"), None);
        assert!(!reg.unregister("s1"));
    }

    #[test]
    fn spaces_for_returns_independent_snapshot() {
        let reg = StreamRegistry::new();
        reg.register("s1");
        assert!(reg.add_spaces("s1", ["alpha"]));
        let mut snapshot = reg.spaces_for("s1").expect("registered");
        snapshot.insert("bogus".to_string());
        snapshot.remove("alpha");
        assert_eq!(reg.spaces_for("s1"), Some(set(&["alpha"])));
    }

    #[test]
    fn streams_are_isolated_per_id() {
        let reg = StreamRegistry::new();
        reg.register("s1");
        reg.register("s2");
        assert!(reg.add_spaces("s1", ["alpha"]));
        assert_eq!(reg.spaces_for("s1"), Some(set(&["alpha"])));
        assert_eq!(reg.spaces_for("s2"), Some(HashSet::new()));
    }

    #[test]
    fn event_bus_register_and_subscribe_spaces_for() {
        let bus = EventBus::new();
        let stream = stream_id();
        bus.register_stream(&stream);
        assert!(bus.streams.contains(&stream));
        assert_eq!(bus.subscribe_spaces_for(&stream, ["alpha", "beta"]), Ok(()));
        assert_eq!(bus.streams.spaces_for(&stream), Some(set(&["alpha", "beta"])));
        // Cloned buses share the registry through the `Arc`.
        let clone = bus.clone();
        assert_eq!(clone.streams.spaces_for(&stream), Some(set(&["alpha", "beta"])));
        assert_eq!(clone.subscribe_spaces_for(&stream, ["gamma"]), Ok(()));
        assert_eq!(bus.streams.spaces_for(&stream), Some(set(&["alpha", "beta", "gamma"])));
    }

    #[test]
    fn event_bus_subscribe_unknown_stream_is_stream_not_found() {
        let bus = EventBus::new();
        assert_eq!(bus.subscribe_spaces_for("nope", ["alpha"]), Err("stream_not_found".to_string()));
        // Failure does not resurrect/create the stream.
        assert!(!bus.streams.contains("nope"));
    }

    #[test]
    fn event_bus_unsubscribe_spaces_for_removes_and_checks_stream() {
        let bus = EventBus::new();
        bus.register_stream("s1");
        assert_eq!(bus.subscribe_spaces_for("s1", ["alpha", "beta"]), Ok(()));
        assert_eq!(bus.unsubscribe_spaces_for("s1", ["alpha", "absent"]), Ok(()));
        assert_eq!(bus.streams.spaces_for("s1"), Some(set(&["beta"])));
        // Removing the last space keeps the registration.
        assert_eq!(bus.unsubscribe_spaces_for("s1", ["beta"]), Ok(()));
        assert_eq!(bus.streams.spaces_for("s1"), Some(HashSet::new()));
        // Unknown stream: exact `stream_not_found` error, as subscribe.
        assert_eq!(bus.unsubscribe_spaces_for("nope", ["alpha"]), Err("stream_not_found".to_string()));
    }
}

impl EventBus {
    /// Number of live receivers on the main channel: global
    /// broadcast receivers ([`Self::subscribe`], `tx.receiver_count()`)
    /// plus live filtered subscriptions
    /// ([`Self::subscribe_filtered`]; see
    /// [`Self::filtered_subscriber_count`]).
    ///
    /// Zero on a fresh bus (the broadcast channel's initial receiver
    /// is dropped at construction), incremented per subscription and
    /// decremented when a receiver is dropped (a lag-closed filtered
    /// subscription is unregistered at overflow). Clones share both
    /// channels, so a subscription made through a clone counts here
    /// too. This is a point-in-time snapshot: a receiver may drop
    /// immediately after the count is read.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count() + self.filtered.count()
    }

    /// Number of live filtered subscriptions
    /// ([`Self::subscribe_filtered`]) — the per-subscriber queues
    /// [`Self::publish`] fans out to before queueing. See
    /// [`Self::subscriber_count`] for the combined count.
    #[must_use]
    pub fn filtered_subscriber_count(&self) -> usize {
        self.filtered.count()
    }

    /// Number of live receivers on the space channel
    /// ([`Self::subscribe_space`]): `spaces.receiver_count()`.
    ///
    /// The `spaces` sender field and [`SpaceBus`] wrap the same
    /// channel, so receivers from either spelling count here. Does
    /// not include main-channel subscribers; see
    /// [`Self::subscriber_count`].
    #[must_use]
    pub fn space_subscriber_count(&self) -> usize {
        self.spaces.receiver_count()
    }

    /// Whether the main channel currently has at least one receiver:
    /// `subscriber_count() > 0`, the guard [`Self::publish_if_subscribed`]
    /// uses. Space-channel receivers do not count; use
    /// `space_subscriber_count() > 0` for those.
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        self.subscriber_count() > 0
    }

    /// Publish `event` on the main channel only if it currently has
    /// at least one receiver (see [`Self::has_subscribers`]).
    ///
    /// Returns `true` when the event was handed to the broadcast
    /// channel or offered to a matching filtered subscriber, `false`
    /// when there were no receivers — in which case nothing is sent
    /// or queued for later subscribers, matching [`Self::publish`]'s
    /// drop-on-no-subscribers behaviour — or when every receiver
    /// dropped between the check and the send. Lets hot-path
    /// publishers skip work (e.g. envelope building) when nobody is
    /// listening.
    #[must_use]
    pub fn publish_if_subscribed(&self, event: Value) -> bool {
        if !self.has_subscribers() {
            return false;
        }
        let filtered = self.fanout_filtered(&event);
        let broadcast = self.tx.send(event).is_ok();
        filtered || broadcast
    }
}

impl SpaceBus {
    /// Number of live receivers on the space channel:
    /// `tx.receiver_count()`; see [`EventBus::space_subscriber_count`],
    /// which reads the same channel through [`EventBus`].
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Whether the space channel currently has at least one receiver:
    /// `subscriber_count() > 0`, the guard [`Self::publish_if_subscribed`]
    /// uses.
    #[must_use]
    pub fn has_subscribers(&self) -> bool {
        self.subscriber_count() > 0
    }

    /// Publish one tagged space `change` (see [`Self::publish_space`])
    /// only if the space channel currently has at least one receiver.
    /// Returns `true` when the change was handed to the broadcast
    /// channel, `false` when there were no receivers — nothing is
    /// sent or queued then — or when every receiver dropped between
    /// the check and the send.
    #[must_use]
    pub fn publish_if_subscribed(&self, space: &str, change: Value) -> bool {
        if !self.has_subscribers() {
            return false;
        }
        self.tx.send(tag_space_change(space, change)).is_ok()
    }
}

#[cfg(test)]
mod subscriber_count_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_start_at_zero_and_has_subscribers_is_false() {
        let bus = EventBus::new();
        assert_eq!(bus.subscriber_count(), 0);
        assert_eq!(bus.space_subscriber_count(), 0);
        assert!(!bus.has_subscribers());
        assert!(!bus.space_bus.has_subscribers());
        assert_eq!(bus.space_bus.subscriber_count(), bus.space_subscriber_count());
    }

    #[test]
    fn subscriber_count_tracks_subscribe_and_drop_on_main_channel() {
        let bus = EventBus::new();
        let _rx1 = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 1);
        assert!(bus.has_subscribers());
        let _rx2 = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);
        drop(_rx1);
        assert_eq!(bus.subscriber_count(), 1);
        assert!(bus.has_subscribers());
        drop(_rx2);
        assert_eq!(bus.subscriber_count(), 0);
        assert!(!bus.has_subscribers());
    }

    #[test]
    fn space_subscriber_count_tracks_space_subscriptions_separately() {
        let bus = EventBus::new();
        // Main subscription does not count towards the space channel.
        let _main_rx = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 1);
        assert_eq!(bus.space_subscriber_count(), 0);

        // Every spelling shares the one space channel: typed wrapper,
        // EventBus alias, and the raw `spaces` sender all count.
        let _space_rx = bus.subscribe_space();
        let _alias_rx = bus.subscribe_spaces();
        let _typed_rx = bus.space_bus.subscribe_space();
        let _raw_rx = bus.spaces.subscribe();
        assert_eq!(bus.space_subscriber_count(), 4);
        assert_eq!(bus.space_bus.subscriber_count(), 4);
        // Space receivers alone do not make the main channel subscribed.
        drop(_main_rx);
        assert_eq!(bus.subscriber_count(), 0);
        assert!(!bus.has_subscribers());
        assert!(bus.space_bus.has_subscribers());

        drop(_space_rx);
        drop(_alias_rx);
        drop(_typed_rx);
        assert_eq!(bus.space_subscriber_count(), 1);
        drop(_raw_rx);
        assert_eq!(bus.space_subscriber_count(), 0);
        assert!(!bus.space_bus.has_subscribers());
    }

    #[test]
    fn subscriber_counts_are_shared_across_clones() {
        let bus = EventBus::new();
        let clone = bus.clone();
        let _rx = clone.subscribe();
        let _space_rx = clone.subscribe_space();
        assert_eq!(bus.subscriber_count(), 1);
        assert_eq!(bus.space_subscriber_count(), 1);
        assert_eq!(clone.subscriber_count(), 1);
        drop(_rx);
        drop(_space_rx);
        assert_eq!(bus.subscriber_count(), 0);
        assert_eq!(bus.space_subscriber_count(), 0);
    }

    #[test]
    fn publish_if_subscribed_without_receivers_sends_nothing() {
        let bus = EventBus::new();
        assert!(!bus.publish_if_subscribed(json!({"type": "session.created"})));
        // Not queued: a later subscriber sees nothing.
        let mut rx = bus.subscribe();
        assert_eq!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        // With a receiver it publishes and reports success.
        assert!(bus.publish_if_subscribed(json!({"type": "session.created"})));
        assert_eq!(
            rx.try_recv().expect("publish_if_subscribed published"),
            json!({"type": "session.created"})
        );
        // After the last receiver drops it goes back to `false`.
        drop(rx);
        assert!(!bus.has_subscribers());
        assert!(!bus.publish_if_subscribed(json!({"type": "session.deleted"})));
    }

    #[test]
    fn publish_if_subscribed_only_reaches_main_channel() {
        let bus = EventBus::new();
        let mut space_rx = bus.subscribe_space();
        // A space-only receiver does not count as a main subscriber.
        assert!(!bus.publish_if_subscribed(json!({"type": "session.created"})));
        assert_eq!(space_rx.try_recv(), Err(broadcast::error::TryRecvError::Empty));

        let mut main_rx = bus.subscribe();
        assert!(bus.publish_if_subscribed(json!({"type": "session.created"})));
        assert_eq!(
            main_rx.try_recv().expect("main publish received"),
            json!({"type": "session.created"})
        );
        assert_eq!(space_rx.try_recv(), Err(broadcast::error::TryRecvError::Empty));
    }

    #[test]
    fn space_bus_publish_if_subscribed_tracks_receivers() {
        let bus = SpaceBus::new();
        assert_eq!(bus.subscriber_count(), 0);
        assert!(!bus.publish_if_subscribed("alpha", json!({"key": "k"})));
        // Not queued for a later subscriber.
        let mut rx = bus.subscribe_space();
        assert_eq!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty));
        assert_eq!(bus.subscriber_count(), 1);
        assert!(bus.has_subscribers());
        assert!(bus.publish_if_subscribed("alpha", json!({"key": "k"})));
        assert_eq!(
            rx.try_recv().expect("space publish_if_subscribed published"),
            json!({"space": "alpha", "key": "k"})
        );
        drop(rx);
        assert_eq!(bus.subscriber_count(), 0);
        assert!(!bus.publish_if_subscribed("alpha", json!({"key": "k2"})));
    }
}

#[cfg(test)]
mod filtered_subscription_tests {
    use super::*;
    use serde_json::json;

    /// Parse a queued pre-encoded frame back to its `Value` for
    /// semantic comparison with the published event.
    fn decoded(frame: &Arc<str>) -> Value {
        serde_json::from_str(frame).expect("filtered frame is pre-encoded JSON")
    }

    /// Regression for pre-queue filtering: a slow subscriber filtered
    /// to one rare type must not be lag-closed by a >capacity flood of
    /// filtered-out types, and must still receive a later matching
    /// sentinel (twice — stream stayed open).
    #[test]
    fn filtered_out_flood_does_not_consume_queue_or_lag_close() {
        let bus = EventBus::new();
        let mut slow = bus.subscribe_filtered(Some(vec!["credential.switched".to_string()]));
        assert_eq!(bus.filtered_subscriber_count(), 1);
        assert_eq!(bus.subscriber_count(), 1);

        // 5000 filtered-out (but public) events > 4096 queue capacity,
        // published while `slow` never reads.
        for i in 0..5000 {
            bus.publish(json!({"type": "session.created", "data": {"i": i}}));
        }
        assert!(!slow.is_lagged(), "filtered-out flood must not lag-close the subscriber");
        assert_eq!(bus.filtered_subscriber_count(), 1, "subscriber still registered");
        assert_eq!(
            slow.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "nothing filtered leaked into the queue"
        );

        for sentinel in [1, 2] {
            bus.publish(json!({"type": "credential.switched", "data": {"sentinel": sentinel}}));
            assert_eq!(
                decoded(&slow.try_recv().expect("matching sentinel delivered after flood")),
                json!({"type": "credential.switched", "data": {"sentinel": sentinel}}),
            );
            assert!(!slow.is_lagged(), "stream stayed open after sentinel {sentinel}");
        }

        drop(slow);
        assert_eq!(bus.filtered_subscriber_count(), 0, "drop unregisters");
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn filtered_subscription_applies_public_gate_and_filter_broadcast_unchanged() {
        let bus = EventBus::new();
        let mut raw = bus.subscribe();
        let mut all = bus.subscribe_filtered(None);
        let mut creds = bus.subscribe_filtered(Some(vec!["credential.switched".to_string()]));
        assert_eq!(bus.filtered_subscriber_count(), 2);
        assert_eq!(bus.subscriber_count(), 3);

        // Non-public bus type: dropped pre-queue for filtered subs,
        // but the global broadcast consumer still receives it verbatim.
        bus.publish(json!({"type": "session.updated", "data": {}}));
        assert_eq!(all.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert_eq!(creds.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert_eq!(
            raw.try_recv().expect("broadcast unchanged"),
            json!({"type": "session.updated", "data": {}})
        );

        // Public but filtered out for `creds`; delivered to `all` and broadcast.
        bus.publish(json!({"type": "session.created", "data": {}}));
        let expected_created = json!({
            "type": "session.created",
            "data": {},
            "durable": {"aggregateID": "", "seq": 1, "version": 1}
        });
        assert_eq!(decoded(&all.try_recv().expect("public delivered")), expected_created);
        assert_eq!(creds.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert_eq!(raw.try_recv().expect("broadcast unchanged"), expected_created);

        // Matching type reaches both filtered subs (+ broadcast).
        bus.publish(json!({"type": "credential.switched", "data": {}}));
        assert_eq!(
            decoded(&creds.try_recv().expect("matching delivered")),
            json!({"type": "credential.switched", "data": {}})
        );
        assert_eq!(
            decoded(&all.try_recv().expect("unfiltered delivered")),
            json!({"type": "credential.switched", "data": {}})
        );

        // Empty filter = unfiltered, like `None`.
        let mut empty_filter = bus.subscribe_filtered(Some(vec![]));
        bus.publish(json!({"type": "session.created", "data": {"n": 1}}));
        assert!(empty_filter.try_recv().is_ok(), "empty filter matches everything public");
    }

    #[test]
    fn matching_flood_over_capacity_lags_only_slow_filtered_subscriber() {
        let bus = EventBus::new();
        let mut slow = bus.subscribe_filtered(None);
        let mut fast = bus.subscribe_filtered(None);

        for i in 0..SUBSCRIBER_CAPACITY + 8 {
            bus.publish(json!({"type": "session.status", "data": {"i": i}}));
            assert_eq!(
                decoded(&fast.try_recv().expect("fast receiver keeps up")),
                json!({"type": "session.status", "data": {"i": i}}),
            );
        }
        assert!(slow.is_lagged(), "slow matching-event overflow lag-closes only it");
        assert!(!fast.is_lagged());
        assert_eq!(
            slow.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected),
            "lagged is terminal, queue discarded"
        );
        assert_eq!(bus.filtered_subscriber_count(), 1, "lagged subscriber unregistered at overflow");

        bus.publish(json!({"type": "session.status", "data": {"sentinel": true}}));
        assert_eq!(
            decoded(&fast.try_recv().expect("fast unaffected")),
            json!({"type": "session.status", "data": {"sentinel": true}}),
        );
        assert_eq!(
            slow.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected),
            "lagged subscriber gets no sentinel"
        );

        drop(fast);
        assert_eq!(bus.filtered_subscriber_count(), 0);
    }

    #[test]
    fn publish_if_subscribed_reaches_filtered_only_subscribers() {
        let bus = EventBus::new();
        let mut sub = bus.subscribe_filtered(Some(vec!["session.created".to_string()]));
        assert!(bus.has_subscribers());
        assert!(bus.publish_if_subscribed(json!({"type": "session.created", "data": {}})));
        assert_eq!(
            decoded(&sub.try_recv().expect("filtered-only delivery")),
            json!({"type": "session.created", "data": {}})
        );
        drop(sub);
        assert!(!bus.has_subscribers());
        assert!(!bus.publish_if_subscribed(json!({"type": "session.created", "data": {}})));
    }

    #[test]
    fn encode_once_filtered_subscribers_share_one_frame_arc() {
        // In-crate mirror of upstream's internal `encodes == 1`
        // (event-feed.test.ts:47-69): two matching filtered
        // subscribers receive the *same allocation* (`Arc::ptr_eq`),
        // which is only possible if the publish encoded once and
        // cloned the `Arc`. The wire-facing ignored
        // `event_encode_once_per_publish` stays ignored — no route
        // exposes an encode counter, and the bytes are identical
        // either way.
        let bus = EventBus::new();
        let mut unfiltered = bus.subscribe_filtered(None);
        let mut matching = bus.subscribe_filtered(Some(vec!["session.created".to_string()]));
        let mut filtered_out = bus.subscribe_filtered(Some(vec!["credential.switched".to_string()]));

        let ev = json!({"id": "evt_1", "created": 1, "type": "session.created", "data": {"sessionID": "ses_1"}});
        // publish enriches durable variants with the per-aggregate block;
        // encode_event remains serde_json::to_string with `"{}"` fallback.
        let expected = encode_event(&json!({
            "id": "evt_1", "created": 1, "type": "session.created",
            "data": {"sessionID": "ses_1"},
            "durable": {"aggregateID": "ses_1", "seq": 1, "version": 1}
        }));
        bus.publish(ev);

        let a = unfiltered.try_recv().expect("unfiltered receives frame");
        let b = matching.try_recv().expect("matching receives frame");
        assert!(Arc::ptr_eq(&a, &b), "both subscribers share the single encoded Arc<str>");
        assert_eq!(&*a, expected.as_str(), "frame bytes identical to per-connection encode");
        assert_eq!(&*b, expected.as_str());
        assert_eq!(
            filtered_out.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "non-matching subscriber receives nothing"
        );
    }
}

/// Largest revision accepted in a space cursor — mirrors the
/// `MAX_REVISION` bound (2^53 - 1) of `space.rs`'s `parse_revision`, so
/// a cursor this module calls usable is one the store would too.
const MAX_SPACE_REVISION: u64 = 9_007_199_254_740_991;

/// One client's live subscription to a single space on a [`SpaceBus`],
/// plus the cursor it should reconnect with.
///
/// The bus itself is one all-spaces broadcast channel (see
/// [`SpaceBus::subscribe_space`]); this wrapper pins one
/// `broadcast::Receiver` to one space ([`Self::space`], matched
/// against each frame's top-level `space` routing tag — or its
/// envelope `data.space` when no tag is present) and tracks the
/// delta cursor (`"{epoch}.{revision}"`, the `space.rs` wire format)
/// of the last frame received, so a dropped connection can be
/// resumed: keep the cursor, unsubscribe, and later call
/// [`SpaceBus::subscribe_space_from`] with it plus the changes that
/// were missed meanwhile (see [`missed_since`]).
///
/// Unsubscribing is dropping the receiver: broadcast receivers have
/// no ids to unregister, so [`Self::unsubscribe`] (via
/// [`SpaceBus::unsubscribe_space`]) simply drops `rx`, after which
/// [`SpaceBus::space_receiver_count`] decreases. The `space` and
/// `cursor` fields survive an unsubscribe, which is what makes the
/// reconnect path possible. (This wraps the bus's
/// `broadcast::Receiver`; `SpaceStore::attach` streams use an mpsc
/// receiver instead, where dropping likewise unsubscribes.)
pub struct SpaceSubscription {
    /// Live receiver, or `None` once unsubscribed/dropped.
    pub rx: Option<broadcast::Receiver<Value>>,
    /// Space this subscription is pinned to.
    pub space: String,
    /// Delta cursor `"{epoch}.{revision}"` at the last frame
    /// received (or the cursor passed at subscribe time). Empty when
    /// subscribed with `None` and no epoch-bearing frame seen yet.
    pub cursor: String,
}

impl std::fmt::Debug for SpaceSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpaceSubscription")
            .field("rx", &self.rx.as_ref().map(|_| "<receiver>"))
            .field("space", &self.space)
            .field("cursor", &self.cursor)
            .finish()
    }
}

impl SpaceSubscription {
    pub fn new(space: impl Into<String>, cursor: impl Into<String>, rx: broadcast::Receiver<Value>) -> Self {
        Self {
            rx: Some(rx),
            space: space.into(),
            cursor: cursor.into(),
        }
    }

    /// Whether the receiver is still live (not unsubscribed).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.rx.is_some()
    }

    /// The live receiver, if any — the escape hatch for async
    /// `recv().await` callers who do not need per-space filtering
    /// or cursor tracking.
    #[must_use]
    pub fn receiver(&self) -> Option<&broadcast::Receiver<Value>> {
        self.rx.as_ref()
    }

    /// Mutable access to the live receiver, if any; see
    /// [`Self::receiver`].
    pub fn receiver_mut(&mut self) -> Option<&mut broadcast::Receiver<Value>> {
        self.rx.as_mut()
    }

    /// Drop the receiver (the unsubscribe); `space` and the
    /// reconnect `cursor` are retained. Returns whether there was a
    /// live receiver to drop.
    pub fn unsubscribe(&mut self) -> bool {
        self.rx.take().is_some()
    }

    /// Move the cursor to `revision`, keeping the cursor's epoch
    /// (or adopting an epoch-less `".{revision}"` when none is
    /// known yet).
    pub fn advance_to_revision(&mut self, revision: u64) {
        let epoch = parse_space_cursor(&self.cursor).map(|p| p.epoch.to_string()).or_else(|| {
            let head = self.cursor.split('.').next().unwrap_or("");
            (!head.is_empty()).then(|| head.to_string())
        });
        self.cursor = match epoch {
            Some(epoch) => format!("{epoch}.{revision}"),
            None => format!(".{revision}"),
        };
    }

    /// Move the cursor to `change`'s revision (see
    /// [`missed_since`] for the shapes understood), adopting the
    /// change's epoch when the cursor has none. Returns whether a
    /// revision was found to advance to.
    pub fn advance_from(&mut self, change: &Value) -> bool {
        let Some(revision) = space_change_revision(change) else {
            return false;
        };
        if parse_space_cursor(&self.cursor).is_none() {
            if let Some(epoch) = space_change_epoch(change) {
                self.cursor = format!("{epoch}.{revision}");
                return true;
            }
        }
        self.advance_to_revision(revision);
        true
    }

    /// Next live frame for this subscription's space, skipping
    /// frames for other spaces and advancing the cursor past each
    /// returned frame. `Err(Empty)` means nothing is buffered;
    /// `Err(Closed)` means unsubscribed (or the bus is gone) and
    /// `Err(Lagged(n))` mirrors the broadcast ring dropping frames
    /// this subscriber fell behind on — callers treat all of these
    /// as "stream ended / resync via cursor", as upstream does.
    pub fn try_recv(&mut self) -> Result<Value, broadcast::error::TryRecvError> {
        loop {
            let result = match self.rx.as_mut() {
                Some(rx) => rx.try_recv(),
                None => return Err(broadcast::error::TryRecvError::Closed),
            };
            match result {
                Ok(value) => {
                    if space_change_space(&value) == Some(self.space.as_str()) {
                        self.advance_from(&value);
                        return Ok(value);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// A parsed space cursor: delta `"{epoch}.{since}"` (`head: None`)
/// or snapshot continuation `"{epoch}.{since}.{head}"` — exactly the
/// two forms `space.rs::parse_cursor` accepts, except epoch matching
/// is left to the caller (this module has no store epoch to check).
struct ParsedSpaceCursor<'a> {
    epoch: &'a str,
    since: u64,
    head: Option<u64>,
}

fn parse_space_revision(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: u64 = s.parse().ok()?;
    (v <= MAX_SPACE_REVISION).then_some(v)
}

fn parse_space_cursor(cursor: &str) -> Option<ParsedSpaceCursor<'_>> {
    let (epoch, rest) = cursor.split_once('.')?;
    if epoch.is_empty() {
        return None;
    }
    let mut parts = rest.split('.');
    let since = parse_space_revision(parts.next()?)?;
    let head = match parts.next() {
        None => None,
        Some(second) => {
            if parts.next().is_some() {
                return None;
            }
            Some(parse_space_revision(second)?)
        }
    };
    Some(ParsedSpaceCursor { epoch, since, head })
}

fn json_space_revision(v: &Value) -> Option<u64> {
    v.as_u64().filter(|r| *r <= MAX_SPACE_REVISION)
}

/// Revision of one space change frame, in every shape this crate
/// produces them: bare `{.., revision}` (bus-tagged frames carry it
/// top-level), the envelope `{data: {.., revision}}` used by
/// `SpaceStore` frames, a typed-page style `{.., rev}`, or a
/// page-shaped `{cursor: "{epoch}.{revision}"}`.
fn space_change_revision(value: &Value) -> Option<u64> {
    fn fields(v: &Value) -> Option<u64> {
        v.get("revision")
            .and_then(json_space_revision)
            .or_else(|| v.get("rev").and_then(json_space_revision))
    }
    fn cursor_revision(v: &Value) -> Option<u64> {
        v.get("cursor")
            .and_then(Value::as_str)
            .and_then(parse_space_cursor)
            .map(|p| p.since)
    }
    fields(value)
        .or_else(|| value.get("data").and_then(fields))
        .or_else(|| cursor_revision(value))
        .or_else(|| value.get("data").and_then(cursor_revision))
}

/// Epoch carried by a change frame (`epoch`, or the epoch prefix of
/// its `cursor`), if any. Most live frames carry none — revisions
/// are only meaningful within the epoch the cursor names.
fn space_change_epoch(value: &Value) -> Option<&str> {
    fn epoch_of(v: &Value) -> Option<&str> {
        v.get("epoch").and_then(Value::as_str).or_else(|| {
            v.get("cursor")
                .and_then(Value::as_str)
                .and_then(parse_space_cursor)
                .map(|p| p.epoch)
        })
    }
    epoch_of(value).or_else(|| value.get("data").and_then(epoch_of))
}

/// Space a change frame belongs to: its top-level routing tag, or
/// an envelope's `data.space`.
fn space_change_space(value: &Value) -> Option<&str> {
    value
        .get("space")
        .and_then(Value::as_str)
        .or_else(|| value.get("data").and_then(|d| d.get("space")).and_then(Value::as_str))
}

/// The changes in `changes` that a client reconnecting with
/// `cursor` missed: every change whose revision is after the
/// cursor's, in input order. This is a pure filter for the replay
/// step of a reconnect — the caller supplies the history (e.g. a
/// `SpaceStore` sync delta or the frames published while it was
/// away); coalescing repeated keys is the store's job
/// (`coalesced_rows` in `space.rs`), so duplicates in `changes`
/// stay duplicated here.
///
/// Cursor forms mirror `space.rs`: a delta cursor
/// `"{epoch}.{since}"` keeps revisions `> since` (the subscribe
/// catch-up rule); a snapshot continuation `"{epoch}.{since}.{head}"`
/// keeps the bounded range `since < revision <= head`. Changes
/// carrying a *different* epoch than the cursor are excluded;
/// changes with no revision at all are skipped (they cannot be
/// ordered against the cursor). An unparseable cursor (empty,
/// malformed, over the 2^53-1 revision bound) yields no changes —
/// like `SpaceStore::subscribe`, which resyncs rather than replays
/// on an unusable cursor; the caller must resync (snapshot sync)
/// instead. Note this helper does not filter by space — use
/// [`SpaceBus::subscribe_space_from`] for a space-filtered replay,
/// or pre-filter `changes`.
#[must_use]
#[allow(dead_code)]
pub fn missed_since<'a>(changes: &'a [Value], cursor: &str) -> Vec<Value> {
    filter_missed(changes, None, cursor)
}

fn filter_missed(changes: &[Value], space: Option<&str>, cursor: &str) -> Vec<Value> {
    let Some(parsed) = parse_space_cursor(cursor) else {
        return Vec::new();
    };
    changes
        .iter()
        .filter(|change| {
            if let Some(want) = space {
                if space_change_space(change) != Some(want) {
                    return false;
                }
            }
            if let Some(epoch) = space_change_epoch(change) {
                if epoch != parsed.epoch {
                    return false;
                }
            }
            let Some(revision) = space_change_revision(change) else {
                return false;
            };
            revision > parsed.since && parsed.head.map_or(true, |head| revision <= head)
        })
        .cloned()
        .collect()
}

impl SpaceBus {
    /// Number of live receivers on the space channel — the
    /// `space_receiver_count` spelling of [`Self::subscriber_count`]
    /// (same `tx.receiver_count()`; see
    /// [`EventBus::space_receiver_count`]).
    #[must_use]
    pub fn space_receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// Unsubscribe `sub` from this bus: drops its receiver (that is
    /// all unsubscribe is on a broadcast channel — receivers have
    /// no ids). The subscription keeps its `cursor`, so the same
    /// client can reconnect later via
    /// [`Self::subscribe_space_from`]. Returns whether `sub` was
    /// still subscribed.
    pub fn unsubscribe_space(&self, sub: &mut SpaceSubscription) -> bool {
        sub.unsubscribe()
    }

    /// Live-only subscription to `space`, positioned at `cursor`
    /// (`None` = no known position): creates the receiver but
    /// replays nothing — the broadcast ring never replays to late
    /// subscribers. Pairs with [`missed_since`] when the caller
    /// holds its own history; for subscribe-and-replay in one step
    /// use [`Self::subscribe_space_from`].
    pub fn subscribe_space_from_cursor(&self, space: &str, cursor: Option<String>) -> SpaceSubscription {
        SpaceSubscription::new(space, cursor.unwrap_or_default(), self.tx.subscribe())
    }

    /// Subscribe live to `space` and replay what was missed since
    /// `cursor`, returning `(subscription, missed)` — the reconnect
    /// half of upstream's second `space.test.ts` case (two clients
    /// follow one space on their own streams, through unsubscribe
    /// and a reconnect): a client that unsubscribed (or dropped) at
    /// `{epoch}.3` reconnects with that cursor and its missed
    /// changes — e.g. `[z@4, b@6, deleted a@7]` — then follows live
    /// frames (`c@8`) on the new subscription, whose cursor has
    /// advanced to the last replayed revision.
    ///
    /// `missed` is computed from the caller-supplied `history`
    /// (this bus keeps no replay log — that is `SpaceStore`'s sync
    /// API; pass its delta/coalesced catch-up rows, or frames
    /// captured while away): frames for `space` with revision
    /// after the cursor, via [`missed_since`]. `cursor: None`
    /// replays all of `space`'s history; an unparseable cursor
    /// replays nothing (resync is then the caller's job, mirroring
    /// `SpaceStore::subscribe`). The live receiver is created
    /// *before* the replay is computed, so nothing published in
    /// between is lost from the live side; deduplicating a frame
    /// that is both in `history` and delivered live is the
    /// caller's concern when it captures `history` concurrently
    /// (sequential writers — the HTTP test — cannot race this).
    pub fn subscribe_space_from(&self, space: &str, cursor: Option<String>, history: &[Value]) -> (SpaceSubscription, Vec<Value>) {
        let cursor_str = cursor.clone().unwrap_or_default();
        // Subscribe live first: no gap between replay and live.
        let mut sub = SpaceSubscription::new(space, cursor_str.clone(), self.tx.subscribe());
        let missed = match cursor.as_deref() {
            Some(c) => filter_missed(history, Some(space), c),
            None => history.iter().filter(|c| space_change_space(c) == Some(space)).cloned().collect(),
        };
        if let Some(last) = missed.last() {
            sub.advance_from(last);
        }
        (sub, missed)
    }
}

impl EventBus {
    /// Number of live receivers on the space channel; see
    /// [`SpaceBus::space_receiver_count`] (same channel as
    /// [`Self::space_subscriber_count`], which this aliases).
    #[must_use]
    pub fn space_receiver_count(&self) -> usize {
        self.spaces.receiver_count()
    }

    /// Unsubscribe `sub` from the space channel (drops its
    /// receiver; its reconnect cursor is retained); see
    /// [`SpaceBus::unsubscribe_space`].
    pub fn unsubscribe_space(&self, sub: &mut SpaceSubscription) -> bool {
        self.space_bus.unsubscribe_space(sub)
    }

    /// Live-only subscription to `space` positioned at `cursor`;
    /// see [`SpaceBus::subscribe_space_from_cursor`].
    pub fn subscribe_space_from_cursor(&self, space: &str, cursor: Option<String>) -> SpaceSubscription {
        self.space_bus.subscribe_space_from_cursor(space, cursor)
    }

    /// Subscribe live to `space` and replay the `history` frames
    /// missed since `cursor`; see [`SpaceBus::subscribe_space_from`]
    /// for the reconnect semantics.
    pub fn subscribe_space_from(&self, space: &str, cursor: Option<String>, history: &[Value]) -> (SpaceSubscription, Vec<Value>) {
        self.space_bus.subscribe_space_from(space, cursor, history)
    }
}

#[cfg(test)]
mod space_subscription_tests {
    use super::*;
    use serde_json::json;

    fn revs(changes: &[Value]) -> Vec<u64> {
        changes
            .iter()
            .map(|c| space_change_revision(c).expect("change has revision"))
            .collect()
    }

    fn tagged(space: &str, key: &str, revision: u64) -> Value {
        json!({"space": space, "key": key, "value": "v", "revision": revision})
    }

    fn publish(bus: &SpaceBus, timeline: &mut Vec<Value>, space: &str, change: Value) {
        bus.publish_space(space, change.clone());
        // Reconstruct the tagged frame subscribers received, for the
        // reconnect history below.
        let mut frame = change;
        if let Value::Object(map) = &mut frame {
            map.insert("space".to_string(), json!(space));
        }
        timeline.push(frame);
    }

    #[test]
    fn missed_since_keeps_only_revisions_after_delta_cursor() {
        let epoch = "epoch-1";
        let changes = vec![
            tagged("alpha", "a", 1),
            tagged("alpha", "b", 2),
            tagged("alpha", "c", 3),
            tagged("alpha", "d", 4),
        ];
        // Strictly after: the frame at the cursor itself is not replayed.
        assert_eq!(revs(&missed_since(&changes, &format!("{epoch}.2"))), [3, 4]);
        assert_eq!(revs(&missed_since(&changes, &format!("{epoch}.0"))), [1, 2, 3, 4]);
        assert!(missed_since(&changes, &format!("{epoch}.4")).is_empty());
        assert!(missed_since(&changes, &format!("{epoch}.99")).is_empty());
    }

    #[test]
    fn missed_since_reads_envelope_data_revision_and_cursor_field() {
        let changes = vec![
            // SpaceStore envelope shape: revision inside `data`.
            json!({"type": "experimental.space.updated", "data": {"space": "alpha", "key": "a", "value": "1", "revision": 2}}),
            json!({"type": "experimental.space.deleted", "data": {"space": "alpha", "key": "b", "revision": 4}}),
            // No revision field, but a page cursor at rev 5.
            json!({"space": "alpha", "key": "c", "cursor": "epoch-1.5"}),
        ];
        assert_eq!(revs(&missed_since(&changes, "epoch-1.1")), [2, 4, 5]);
        assert_eq!(revs(&missed_since(&changes, "epoch-1.2")), [4, 5]);
    }

    #[test]
    fn missed_since_continuation_cursor_bounds_since_and_head() {
        // Snapshot-continuation form "{epoch}.{since}.{head}".
        let changes: Vec<Value> = (1..=4).map(|r| tagged("alpha", "k", r)).collect();
        assert_eq!(revs(&missed_since(&changes, "epoch-1.1.3")), [2, 3]);
        assert_eq!(revs(&missed_since(&changes, "epoch-1.3.3")), [] as [u64; 0]);
    }

    #[test]
    fn missed_since_malformed_cursor_replays_nothing() {
        // Unusable cursor => no delta replay (caller resyncs), as in
        // SpaceStore::subscribe. Covers garbage, empty segments,
        // extra segments, and revisions past the 2^53-1 bound.
        let changes = vec![tagged("alpha", "a", 1)];
        for cursor in [
            "",
            "not-a-cursor",
            "epoch-1.",
            "epoch-1.x",
            "epoch-1.-1",
            "epoch-1.1.2.3",
            "epoch-1.9007199254740992",
            ".1",
        ] {
            assert!(missed_since(&changes, cursor).is_empty(), "cursor {cursor:?}");
        }
    }

    #[test]
    fn missed_since_excludes_foreign_epoch_and_revisionless_changes() {
        let changes = vec![
            tagged("alpha", "mine", 2),
            json!({"space": "alpha", "epoch": "other-epoch", "key": "foreign", "revision": 3}),
            json!({"space": "alpha", "key": "no-revision"}),
            tagged("alpha", "later", 4),
        ];
        assert_eq!(revs(&missed_since(&changes, "epoch-1.1")), [2, 4]);
    }

    #[test]
    fn missed_since_preserves_input_order_without_coalescing() {
        // Pure filter: unsorted input stays unsorted, repeated keys
        // stay repeated (coalescing is the store's job upstream).
        let changes = vec![tagged("alpha", "a", 3), tagged("alpha", "a", 2), tagged("alpha", "b", 4)];
        assert_eq!(revs(&missed_since(&changes, "epoch-1.1")), [3, 2, 4]);
    }

    #[test]
    fn two_clients_unsubscribe_and_reconnect_replays_missed_then_live() {
        // Upstream space.test.ts case 2, at bus level: two
        // subscriptions follow their own receiver of one space; B
        // unsubscribes (A keeps receiving); B reconnects from its
        // retained cursor {epoch}.3 and replays exactly the missed
        // alpha changes [z@4, b@6, deleted a@7], then live c@8.
        let bus = SpaceBus::new();
        let epoch = "epoch-1";
        let (mut sub_a, missed_a) = bus.subscribe_space_from("alpha", Some(format!("{epoch}.0")), &[]);
        let (mut sub_b, missed_b) = bus.subscribe_space_from("alpha", Some(format!("{epoch}.0")), &[]);
        assert!(missed_a.is_empty() && missed_b.is_empty());
        assert_eq!(bus.space_receiver_count(), 2);

        let mut timeline: Vec<Value> = Vec::new();
        for (key, revision) in [("x", 1), ("y", 2), ("a", 3)] {
            publish(
                &bus,
                &mut timeline,
                "alpha",
                json!({"key": key, "value": "v", "revision": revision}),
            );
        }
        for sub in [&mut sub_a, &mut sub_b] {
            for want in 1..=3 {
                let frame = sub.try_recv().expect("both clients receive live");
                assert_eq!(space_change_revision(&frame), Some(want));
            }
            assert_eq!(sub.cursor, format!("{epoch}.3"));
        }

        // B unsubscribes: receiver dropped, count falls, cursor kept.
        assert!(bus.unsubscribe_space(&mut sub_b));
        assert!(!sub_b.is_active());
        assert!(!bus.unsubscribe_space(&mut sub_b), "second unsubscribe is a no-op");
        assert_eq!(bus.space_receiver_count(), 1);
        assert_eq!(sub_b.cursor, format!("{epoch}.3"));
        assert_eq!(sub_b.try_recv(), Err(broadcast::error::TryRecvError::Closed));

        // While B is away: alpha z@4, b@6, deleted a@7 (and an
        // other-space frame @5 that is not B's to replay). A, still
        // subscribed, receives the alpha ones and skips beta.
        publish(&bus, &mut timeline, "alpha", json!({"key": "z", "value": "v", "revision": 4}));
        publish(&bus, &mut timeline, "beta", json!({"key": "other", "value": "v", "revision": 5}));
        publish(&bus, &mut timeline, "alpha", json!({"key": "b", "value": "v", "revision": 6}));
        publish(
            &bus,
            &mut timeline,
            "alpha",
            json!({"key": "a", "type": "experimental.space.deleted", "revision": 7}),
        );
        let mut a_revs = Vec::new();
        while let Ok(frame) = sub_a.try_recv() {
            a_revs.push(space_change_revision(&frame).expect("revision"));
        }
        assert_eq!(a_revs, [4, 6, 7]);

        // B reconnects on a fresh subscription from its old cursor:
        // replay is exactly the missed alpha changes, cursor jumps
        // to the last replayed revision.
        let (mut sub_b2, missed) = bus.subscribe_space_from("alpha", Some(sub_b.cursor.clone()), &timeline);
        assert_eq!(revs(&missed), [4, 6, 7]);
        assert_eq!(missed[2]["key"], "a");
        assert_eq!(sub_b2.cursor, format!("{epoch}.7"));
        assert_eq!(bus.space_receiver_count(), 2);

        // Then live frames flow on the new subscription (and A too).
        publish(&bus, &mut timeline, "alpha", json!({"key": "c", "value": "v", "revision": 8}));
        let frame = sub_b2.try_recv().expect("live after reconnect");
        assert_eq!(space_change_revision(&frame), Some(8));
        assert_eq!(sub_b2.cursor, format!("{epoch}.8"));
        assert_eq!(space_change_revision(&sub_a.try_recv().expect("A still live")), Some(8));
    }

    #[test]
    fn unsubscribe_space_and_space_receiver_count_aliases() {
        let bus = EventBus::new();
        assert_eq!(bus.space_receiver_count(), 0);
        assert_eq!(bus.space_bus.space_receiver_count(), bus.space_subscriber_count());

        let (mut sub, _) = bus.subscribe_space_from("alpha", Some("epoch-1.0".into()), &[]);
        let _raw = bus.subscribe_space();
        assert_eq!(bus.space_receiver_count(), 2);
        assert_eq!(bus.space_bus.space_receiver_count(), 2);

        assert!(bus.unsubscribe_space(&mut sub));
        assert_eq!(bus.space_receiver_count(), 1);

        // Dropping a subscription unsubscribes it too.
        let (sub2, _) = bus.space_bus.subscribe_space_from("alpha", None, &[]);
        assert_eq!(bus.space_receiver_count(), 2);
        drop(sub2);
        assert_eq!(bus.space_receiver_count(), 1);
    }

    #[test]
    fn subscribe_space_from_cursor_is_live_only_and_skips_other_spaces() {
        let bus = SpaceBus::new();
        // Published before subscribing: never replayed live.
        bus.publish_space("alpha", json!({"key": "early", "value": "v", "revision": 1}));
        let mut sub = bus.subscribe_space_from_cursor("alpha", Some("epoch-1.0".into()));
        assert_eq!(sub.cursor, "epoch-1.0");
        assert_eq!(sub.try_recv(), Err(broadcast::error::TryRecvError::Empty));

        bus.publish_space("beta", json!({"key": "other", "value": "v", "revision": 1}));
        bus.publish_space("alpha", json!({"key": "live", "value": "v", "revision": 1}));
        let frame = sub.try_recv().expect("other-space frame skipped, alpha delivered");
        assert_eq!(frame["key"], "live");
        assert_eq!(sub.cursor, "epoch-1.1");
    }

    #[test]
    fn subscribe_space_from_none_cursor_replays_all_space_history() {
        let bus = SpaceBus::new();
        let history = vec![tagged("alpha", "a", 1), tagged("beta", "b", 1), tagged("alpha", "c", 2)];
        let (sub, missed) = bus.subscribe_space_from("alpha", None, &history);
        assert_eq!(revs(&missed), [1, 2]);
        assert!(sub.is_active());
        // Unparseable cursor: subscribed live, nothing replayed.
        let (_sub, missed) = bus.subscribe_space_from("alpha", Some("garbage".into()), &history);
        assert!(missed.is_empty());
    }
}
