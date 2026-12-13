//! Service lifecycle state machine: pure port of upstream
//! `packages/server/src/service-status.ts:5-29` (`Status.make()`).
//!
//! Upstream state is `starting|ready|stopping|failed` (`service-status.ts:5-9`,
//! no `Stopped` and no error payload: `fail` takes none, the cause is logged
//! separately at `packages/server/src/process.ts:171-179`). This port adds
//! `Stopped` (terminal, reached via `complete` after `begin_stopping`) and an
//! optional `error` string kept only while `Failed`, without changing any
//! upstream transition:
//!
//! - `ready`/`begin`: `starting -> ready` only (`service-status.ts:26`).
//! - `fail`/`fail_with`: `starting -> failed` only (`service-status.ts:27`).
//!   Failure is sticky from `starting`; from `ready` it is a no-op and the
//!   state stays `ready` (upstream test `service-status.test.ts:15-23` only
//!   exercises `starting -> failed`, never `ready -> fail`).
//! - `begin_stopping`/`stop`: any state except `stopped` -> `stopping`,
//!   idempotent while `stopping` (`service-status.ts:20-22`).
//! - `complete`: `stopping -> stopped` only (extension; upstream shutdown
//!   finalizer just clears the app and closes connections, `process.ts:119-124`).
//!
//! `#[must_use]` is intentionally not applied: transitions mutate in place
//! and return whether the state changed, for callers that want to log it.

/// Lifecycle state of the background service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServiceState {
    Starting,
    Ready,
    Failed,
    Stopping,
    Stopped,
}

impl ServiceState {
    /// Upstream wire tag (`{type: "starting"}` etc., `service-status.ts:6-9`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
        }
    }

    /// True only for `Ready`.
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Pure lifecycle value: a state plus, while `Failed`, the first failure
/// message recorded by `fail_with` (later `fail*` calls are no-ops and keep
/// it). Constructed directly, field combinations are the caller's concern;
/// transitions preserve the invariant that `error` is `Some` only in `Failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    pub state: ServiceState,
    pub error: Option<String>,
}

impl ServiceStatus {
    /// Start in `starting`, like upstream `Status.make()` with no options
    /// (`service-status.ts:19`).
    pub const fn new() -> Self {
        Self {
            state: ServiceState::Starting,
            error: None,
        }
    }

    /// Start from an explicit state, like upstream `make({initial})`
    /// (`service-status.ts:18-19`). `error` starts as `None`.
    pub const fn with_state(state: ServiceState) -> Self {
        Self { state, error: None }
    }

    /// True only in `ready`.
    pub const fn is_ready(&self) -> bool {
        self.state.is_ready()
    }

    /// `starting -> ready`; no-op in every other state (`service-status.ts:26`).
    /// Returns true iff the state changed.
    pub fn ready(&mut self) -> bool {
        if self.state == ServiceState::Starting {
            self.state = ServiceState::Ready;
            self.error = None;
            true
        } else {
            false
        }
    }

    /// Alias for [`Self::ready`] ("begin serving").
    pub fn begin(&mut self) -> bool {
        self.ready()
    }

    /// `starting -> failed` with no recorded error; no-op otherwise
    /// (`service-status.ts:27`). Returns true iff the state changed.
    pub fn fail(&mut self) -> bool {
        self.fail_inner(None)
    }

    /// `starting -> failed`, recording `error`; no-op otherwise, keeping the
    /// first recorded error (`service-status.ts:27`).
    pub fn fail_with(&mut self, error: impl Into<String>) -> bool {
        self.fail_inner(Some(error.into()))
    }

    fn fail_inner(&mut self, error: Option<String>) -> bool {
        if self.state == ServiceState::Starting {
            self.state = ServiceState::Failed;
            self.error = error;
            true
        } else {
            false
        }
    }

    /// Any state except `stopped` -> `stopping`; idempotent while `stopping`
    /// (`service-status.ts:20-22`). Clears any recorded error.
    /// Returns true iff the state changed.
    pub fn begin_stopping(&mut self) -> bool {
        match self.state {
            ServiceState::Stopping | ServiceState::Stopped => false,
            _ => {
                self.state = ServiceState::Stopping;
                self.error = None;
                true
            }
        }
    }

    /// Alias for [`Self::begin_stopping`].
    pub fn stop(&mut self) -> bool {
        self.begin_stopping()
    }

    /// `stopping -> stopped` only; no-op in every other state.
    /// Returns true iff the state changed.
    pub fn complete(&mut self) -> bool {
        if self.state == ServiceState::Stopping {
            self.state = ServiceState::Stopped;
            self.error = None;
            true
        } else {
            false
        }
    }

    /// Alias for [`Self::complete`].
    pub fn complete_stopping(&mut self) -> bool {
        self.complete()
    }
}

impl Default for ServiceStatus {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether requests may be dispatched to the application: ready only.
/// Upstream dispatch also requires the built app to be installed
/// (`state.type === "ready" && Option.isSome(app)`, `process.ts:329`); this
/// gate covers the status half, which is all a flip-before-serve wiring has.
#[allow(dead_code)]
pub const fn info_gate(state: ServiceState) -> bool {
    matches!(state, ServiceState::Ready)
}

/// HTTP status for `GET /api/info` in `state`: ready 200, failed 500,
/// starting/stopping 503 (`process.ts:377`). `Stopped` has no upstream
/// analogue (connections are already closed) and maps to 503.
pub const fn info_status_for(state: ServiceState) -> u16 {
    match state {
        ServiceState::Ready => 200,
        ServiceState::Failed => 500,
        ServiceState::Starting | ServiceState::Stopping | ServiceState::Stopped => 503,
    }
}

/// `Retry-After` seconds for non-ready info/unavailable responses:
/// starting/stopping carry `1` (`process.ts:378,395`); stopped is the same.
pub const fn retry_after_secs_for(state: ServiceState) -> Option<u8> {
    match state {
        ServiceState::Starting | ServiceState::Stopping | ServiceState::Stopped => Some(1),
        ServiceState::Ready | ServiceState::Failed => None,
    }
}

/// `code` for non-info dispatch while not ready (`process.ts:383-397`):
/// `service_starting` / `service_failed` / `service_stopping`; `None` when
/// ready. `Stopped` reuses `service_stopping`.
#[allow(dead_code)]
pub const fn unavailable_code_for(state: ServiceState) -> Option<&'static str> {
    match state {
        ServiceState::Ready => None,
        ServiceState::Starting => Some("service_starting"),
        ServiceState::Failed => Some("service_failed"),
        ServiceState::Stopping | ServiceState::Stopped => Some("service_stopping"),
    }
}

/// Cloneable shared handle onto a [`ServiceStatus`]: the Rust analogue of
/// upstream's `Ref` (`service-status.ts:19-29`). Poisons are recovered the
/// way `location_tracker` recovers its mutex.
#[derive(Debug, Clone, Default)]
pub struct SharedServiceStatus {
    inner: std::sync::Arc<std::sync::RwLock<ServiceStatus>>,
}

impl SharedServiceStatus {
    /// New handle in `starting`.
    pub fn new() -> Self {
        Self::default()
    }

    /// New handle starting from an explicit state.
    pub fn with_state(state: ServiceState) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::RwLock::new(ServiceStatus::with_state(state))),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, ServiceStatus> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, ServiceStatus> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Snapshot of the current status value.
    pub fn snapshot(&self) -> ServiceStatus {
        self.read().clone()
    }

    /// Current state.
    pub fn state(&self) -> ServiceState {
        self.read().state
    }

    /// Recorded failure message, if any.
    pub fn error(&self) -> Option<String> {
        self.read().error.clone()
    }

    /// True only in `ready`.
    pub fn is_ready(&self) -> bool {
        self.read().is_ready()
    }

    /// `starting -> ready` only; see [`ServiceStatus::ready`].
    pub fn ready(&self) -> bool {
        self.write().ready()
    }

    /// Alias for [`Self::ready`].
    pub fn begin(&self) -> bool {
        self.ready()
    }

    /// `starting -> failed` only; see [`ServiceStatus::fail`].
    pub fn fail(&self) -> bool {
        self.write().fail()
    }

    /// `starting -> failed`, recording `error`; see [`ServiceStatus::fail_with`].
    pub fn fail_with(&self, error: impl Into<String>) -> bool {
        self.write().fail_with(error)
    }

    /// Any state except `stopped` -> `stopping`; see [`ServiceStatus::begin_stopping`].
    pub fn begin_stopping(&self) -> bool {
        self.write().begin_stopping()
    }

    /// Alias for [`Self::begin_stopping`].
    pub fn stop(&self) -> bool {
        self.begin_stopping()
    }

    /// `stopping -> stopped` only; see [`ServiceStatus::complete`].
    pub fn complete(&self) -> bool {
        self.write().complete()
    }

    /// Alias for [`Self::complete`].
    pub fn complete_stopping(&self) -> bool {
        self.complete()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Upstream service-status.test.ts:6-13 ("moves from starting to ready").
    #[test]
    fn moves_from_starting_to_ready() {
        let mut status = ServiceStatus::new();
        assert_eq!(status.state, ServiceState::Starting);
        assert!(status.ready());
        assert_eq!(status.state, ServiceState::Ready);
        // Second ready is a no-op.
        assert!(!status.ready());
        assert_eq!(status.state, ServiceState::Ready);
    }

    // Upstream service-status.test.ts:15-23 ("keeps a startup failure until shutdown").
    #[test]
    fn keeps_a_startup_failure_until_shutdown() {
        let mut status = ServiceStatus::new();
        assert!(status.fail());
        assert!(!status.ready());
        assert!(!status.fail());
        assert_eq!(status.state, ServiceState::Failed);
    }

    // Upstream service-status.test.ts:25-34 ("keeps stopping after shutdown begins").
    #[test]
    fn keeps_stopping_after_shutdown_begins() {
        let mut status = ServiceStatus::new();
        assert!(status.begin_stopping());
        assert_eq!(status.state, ServiceState::Stopping);
        assert!(!status.begin_stopping());
        assert_eq!(status.state, ServiceState::Stopping);
    }

    #[test]
    fn ready_fires_only_from_starting() {
        let cases = [
            (ServiceState::Starting, ServiceState::Ready),
            (ServiceState::Ready, ServiceState::Ready),
            (ServiceState::Failed, ServiceState::Failed),
            (ServiceState::Stopping, ServiceState::Stopping),
            (ServiceState::Stopped, ServiceState::Stopped),
        ];
        for (from, expected) in cases {
            let mut status = ServiceStatus::with_state(from);
            let changed = status.ready();
            assert_eq!(status.state, expected, "ready from {from:?}");
            assert_eq!(changed, from != expected, "ready changed from {from:?}");
        }
    }

    #[test]
    fn begin_is_ready_alias() {
        let mut status = ServiceStatus::new();
        assert!(status.begin());
        assert_eq!(status.state, ServiceState::Ready);
        assert!(!status.begin());
    }

    #[test]
    fn fail_fires_only_from_starting_and_ready_stays_ready() {
        // `ready -> fail` is a no-op upstream (service-status.ts:27): the
        // state stays `ready`, it does not become `failed`.
        let mut status = ServiceStatus::with_state(ServiceState::Ready);
        assert!(!status.fail());
        assert_eq!(status.state, ServiceState::Ready);
        assert!(!status.fail_with("late failure"));
        assert_eq!(status.state, ServiceState::Ready);
        assert_eq!(status.error, None);

        let cases = [
            (ServiceState::Starting, ServiceState::Failed),
            (ServiceState::Ready, ServiceState::Ready),
            (ServiceState::Failed, ServiceState::Failed),
            (ServiceState::Stopping, ServiceState::Stopping),
            (ServiceState::Stopped, ServiceState::Stopped),
        ];
        for (from, expected) in cases {
            let mut status = ServiceStatus::with_state(from);
            let changed = status.fail();
            assert_eq!(status.state, expected, "fail from {from:?}");
            assert_eq!(changed, from != expected, "fail changed from {from:?}");
        }
    }

    #[test]
    fn first_failure_error_sticks() {
        let mut status = ServiceStatus::new();
        assert!(status.fail_with("boot exploded"));
        assert_eq!(status.error.as_deref(), Some("boot exploded"));
        // ready and a second fail (even with a new error) are no-ops.
        assert!(!status.ready());
        assert!(!status.fail_with("second failure"));
        assert!(!status.fail());
        assert_eq!(status.state, ServiceState::Failed);
        assert_eq!(status.error.as_deref(), Some("boot exploded"));
    }

    #[test]
    fn begin_stopping_from_every_state_except_stopped() {
        let cases = [
            (ServiceState::Starting, ServiceState::Stopping),
            (ServiceState::Ready, ServiceState::Stopping),
            (ServiceState::Failed, ServiceState::Stopping),
            (ServiceState::Stopping, ServiceState::Stopping),
            (ServiceState::Stopped, ServiceState::Stopped),
        ];
        for (from, expected) in cases {
            let mut status = ServiceStatus::with_state(from);
            let changed = status.begin_stopping();
            assert_eq!(status.state, expected, "begin_stopping from {from:?}");
            assert_eq!(changed, from != expected, "begin_stopping changed from {from:?}");
        }
        // stop is the same transition.
        let mut status = ServiceStatus::with_state(ServiceState::Ready);
        assert!(status.stop());
        assert_eq!(status.state, ServiceState::Stopping);
        assert!(!status.stop());
    }

    #[test]
    fn begin_stopping_clears_recorded_error() {
        let mut status = ServiceStatus::new();
        assert!(status.fail_with("boot exploded"));
        assert!(status.begin_stopping());
        assert_eq!(status.state, ServiceState::Stopping);
        assert_eq!(status.error, None);
    }

    #[test]
    fn complete_fires_only_from_stopping() {
        let cases = [
            (ServiceState::Starting, ServiceState::Starting),
            (ServiceState::Ready, ServiceState::Ready),
            (ServiceState::Failed, ServiceState::Failed),
            (ServiceState::Stopping, ServiceState::Stopped),
            (ServiceState::Stopped, ServiceState::Stopped),
        ];
        for (from, expected) in cases {
            let mut status = ServiceStatus::with_state(from);
            let changed = status.complete();
            assert_eq!(status.state, expected, "complete from {from:?}");
            assert_eq!(changed, from != expected, "complete changed from {from:?}");
        }
    }

    #[test]
    fn stopped_is_terminal() {
        let mut status = ServiceStatus::with_state(ServiceState::Ready);
        assert!(status.begin_stopping());
        assert!(status.complete_stopping());
        assert_eq!(status.state, ServiceState::Stopped);
        assert!(!status.ready());
        assert!(!status.begin());
        assert!(!status.fail());
        assert!(!status.fail_with("too late"));
        assert!(!status.begin_stopping());
        assert!(!status.stop());
        assert!(!status.complete());
        assert_eq!(status.state, ServiceState::Stopped);
        assert_eq!(status.error, None);
    }

    #[test]
    fn defaults_and_initial_state() {
        assert_eq!(ServiceStatus::default(), ServiceStatus::new());
        assert_eq!(ServiceStatus::new().state, ServiceState::Starting);
        assert_eq!(ServiceStatus::new().error, None);
        let ready = ServiceStatus::with_state(ServiceState::Ready);
        assert_eq!(ready.state, ServiceState::Ready);
        assert!(ready.is_ready());
        assert_eq!(ready.error, None);
    }

    #[test]
    fn state_wire_tags_match_upstream() {
        assert_eq!(ServiceState::Starting.as_str(), "starting");
        assert_eq!(ServiceState::Ready.as_str(), "ready");
        assert_eq!(ServiceState::Failed.as_str(), "failed");
        assert_eq!(ServiceState::Stopping.as_str(), "stopping");
        assert_eq!(ServiceState::Stopped.as_str(), "stopped");
    }

    #[test]
    fn info_gate_and_status_for_every_state() {
        let table = [
            (ServiceState::Starting, false, 503, Some(1), Some("service_starting")),
            (ServiceState::Ready, true, 200, None, None),
            (ServiceState::Failed, false, 500, None, Some("service_failed")),
            (ServiceState::Stopping, false, 503, Some(1), Some("service_stopping")),
            (ServiceState::Stopped, false, 503, Some(1), Some("service_stopping")),
        ];
        for (state, gate, status, retry_after, code) in table {
            assert_eq!(info_gate(state), gate, "info_gate {state:?}");
            assert_eq!(state.is_ready(), gate, "is_ready {state:?}");
            assert_eq!(info_status_for(state), status, "info_status_for {state:?}");
            assert_eq!(retry_after_secs_for(state), retry_after, "retry_after {state:?}");
            assert_eq!(unavailable_code_for(state), code, "unavailable_code {state:?}");
        }
    }

    #[test]
    fn shared_handle_clones_share_one_status() {
        let shared = SharedServiceStatus::new();
        let clone = shared.clone();
        assert_eq!(shared.state(), ServiceState::Starting);
        assert!(!shared.is_ready());
        assert_eq!(shared.error(), None);

        assert!(clone.ready());
        assert_eq!(shared.state(), ServiceState::Ready);
        assert!(shared.is_ready());
        assert!(!shared.fail_with("late failure"));
        assert_eq!(clone.snapshot().state, ServiceState::Ready);

        assert!(shared.begin_stopping());
        assert_eq!(clone.state(), ServiceState::Stopping);
        assert!(clone.complete());
        assert_eq!(shared.state(), ServiceState::Stopped);
        assert!(!shared.ready());
    }

    #[test]
    fn shared_handle_records_first_error() {
        let shared = SharedServiceStatus::with_state(ServiceState::Starting);
        assert!(shared.fail_with("boot exploded"));
        assert_eq!(shared.state(), ServiceState::Failed);
        assert_eq!(shared.error().as_deref(), Some("boot exploded"));
        assert!(!shared.fail_with("second failure"));
        assert_eq!(shared.error().as_deref(), Some("boot exploded"));
        assert_eq!(shared.snapshot().error.as_deref(), Some("boot exploded"));
    }

    // Upstream `Status.make({initial})` (`service-status.ts:18-19`): the
    // initial state is observable verbatim via `current`, for every state.
    #[test]
    fn initial_state_matches_upstream_make_initial() {
        for state in [
            ServiceState::Starting,
            ServiceState::Ready,
            ServiceState::Stopping,
            ServiceState::Failed,
        ] {
            let status = ServiceStatus::with_state(state);
            assert_eq!(status.state, state, "initial {state:?}");
            assert_eq!(status.state.as_str(), state.as_str());
            assert_eq!(status.error, None, "initial {state:?} carries no error payload");
            assert_eq!(status.is_ready(), state == ServiceState::Ready);
            let shared = SharedServiceStatus::with_state(state);
            assert_eq!(shared.snapshot(), status, "shared initial {state:?}");
        }
        // No options: upstream defaults to `starting` (`service-status.ts:19`).
        assert_eq!(SharedServiceStatus::new().snapshot(), ServiceStatus::new());
        assert_eq!(SharedServiceStatus::default().state(), ServiceState::Starting);
    }

    // Upstream `ready`/`fail` are identity updates unless `starting`
    // (`service-status.ts:26-27`): a status made in a non-starting initial
    // state keeps that state through both, and only `beginStopping` moves
    // it (failure is kept "until shutdown" begins).
    #[test]
    fn ready_and_fail_are_identity_from_non_starting_initials() {
        for initial in [ServiceState::Ready, ServiceState::Failed, ServiceState::Stopping] {
            let mut status = ServiceStatus::with_state(initial);
            assert!(!status.ready(), "ready from {initial:?} must be a no-op");
            assert_eq!(status.state, initial);
            assert!(!status.fail(), "fail from {initial:?} must be a no-op");
            assert_eq!(status.state, initial);
            assert_eq!(status.error, None);
        }
        // `failed -> stopping` via beginStopping (upstream `:20-22` maps
        // every non-stopping state to stopping), then stopping sticks.
        let mut status = ServiceStatus::with_state(ServiceState::Failed);
        assert!(status.begin_stopping());
        assert_eq!(status.state, ServiceState::Stopping);
        assert!(!status.ready());
        assert!(!status.fail());
        assert_eq!(status.state, ServiceState::Stopping);
    }

    // Upstream `Ref` semantics (`service-status.ts:19-29`): an update made
    // through one handle is what every other handle reads via `current`
    // (the Rust notification analogue is shared-state observation through
    // clones/snapshots; upstream has no subscription API). No-op updates
    // leave the observed snapshot unchanged.
    #[test]
    fn shared_clones_observe_upstream_ref_transitions() {
        let status = SharedServiceStatus::new();
        let observer = status.clone();
        assert_eq!(observer.state(), ServiceState::Starting);

        assert!(status.ready());
        assert_eq!(observer.snapshot().state, ServiceState::Ready);
        // No-op updates are not transitions: the snapshot is unchanged.
        let before = observer.snapshot();
        assert!(!status.ready());
        assert!(!observer.fail());
        assert_eq!(observer.snapshot(), before);

        assert!(observer.begin_stopping());
        assert_eq!(status.state(), ServiceState::Stopping);
        assert!(!status.begin_stopping());
        assert_eq!(status.snapshot().state, ServiceState::Stopping);

        // The three upstream tests replayed through shared handles:
        // startup failure stays failed across later ready/fail attempts.
        let failing = SharedServiceStatus::new();
        let watcher = failing.clone();
        assert!(failing.fail());
        assert!(!watcher.ready());
        assert!(!failing.fail());
        assert_eq!(watcher.state(), ServiceState::Failed);
        assert!(!watcher.is_ready());
    }
}
