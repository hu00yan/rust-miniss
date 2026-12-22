//! Stateright model checking for the two lifecycle protocols named in
//! `docs/PLAN-tokio-compat-and-validation.md` batch 4.
//!
//! Gated behind the `stateright-models` feature (`just model-check`) — model
//! checking is Tier 3 material: exhaustive but seconds-to-minutes, so it is a
//! separate gate and never pulled into `just fast`.
//!
//! 1. [`LeaseModel`] — the lease lifecycle of `src/lease.rs` +
//!    `src/io/readiness.rs`: the four invariants of the `docs/DECISION_LOG.md`
//!    2026-11-07 lease entry (linear ownership / abandon ≠ release / generation
//!    identity / ledger closure) plus MUST #9's fifth piece, cross-thread
//!    abandon routing.
//! 2. [`ShutdownModel`] — shutdown quiescence: finding #50's shape at protocol
//!    level. A join must not complete while a cross-thread abandon is in
//!    flight.
//!
//! The design flags are mutation targets. Each mutation test asserts that the
//! named protocol decision is caught **by name** (`assert_any_discovery`), so a
//! passing designed run cannot hide a protocol regression behind "some other"
//! failure.

#![cfg(feature = "stateright-models")]

use stateright::{Checker, Model, Property};

// ---------------------------------------------------------------------------
// Model 1: lease lifecycle + cross-thread abandon routing
// ---------------------------------------------------------------------------

/// One abstract resource (descriptor or buffer) with one lease at a time.
///
/// The flags are the protocol decisions under mutation:
/// - `tag_terminal`: a terminal CQE carries the generation captured at arm
///   time. A stale CQE must be inert. Off = the recycled-token shape: the
///   stale CQE releases the current record behind its still-live guard.
/// - `confirm_before_release`: quarantine drains only after terminal
///   confirmation. Off = a release from an unconfirmed quarantine, i.e.
///   "abandon ≠ release" collapses.
/// - `route_on_foreign_drop`: a foreign-thread drop posts an abandon to the
///   owner's bounded inbox. Off = silent drop (finding #50's shape).
/// - `count_route_failure`: a failed route is counted in the ledger. Off =
///   swallowed failure (MUST #9 forbids silence).
#[derive(Clone, Copy, Debug)]
struct LeaseModel {
    tag_terminal: bool,
    confirm_before_release: bool,
    route_on_foreign_drop: bool,
    count_route_failure: bool,
}

const DESIGNED_LEASE: LeaseModel = LeaseModel {
    tag_terminal: true,
    confirm_before_release: true,
    route_on_foreign_drop: true,
    count_route_failure: true,
};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Phase {
    /// No live lease.
    Idle,
    /// Lease acquired, guard alive, op in flight.
    Armed,
    /// Guard abandoned; waits for terminal confirmation before release.
    Quarantined { confirmed: bool },
    /// Released exactly once for the current generation.
    Released,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct LeaseState {
    phase: Phase,
    /// Generation of the current lease; bumped by `Acquire`.
    gen: u8,
    /// Generation named by the most recent release.
    released_gen: Option<u8>,
    acquired: u8,
    released: u8,
    /// Bounded owner inbox, capacity 1, carrying the abandoned generation.
    pending_abandon: Option<u8>,
    /// A route attempt found the inbox full (attempt accounting, I5).
    route_attempt_failed: bool,
    /// Route failures recorded in the ledger (loudness, I5).
    route_failures: u8,
    /// The guard is still alive. A silent foreign drop leaves the phase
    /// `Armed` but kills the guard, so this is the quiescence oracle.
    guard_live: bool,
    /// A stale CQE acted on the current record (I3).
    stale_acted: bool,
    /// A drain released from an unconfirmed quarantine (I2).
    released_unconfirmed: bool,
    /// A quiescence point found `released != acquired` (I4).
    quiescence_violated: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum LeaseAction {
    Acquire,
    /// Completion or cancellation CQE carrying generation `g`.
    Terminal(u8),
    /// Owner-thread drop of the guard.
    OwnerAbandon,
    /// Foreign-thread drop; routes to the bounded inbox or fails.
    ForeignAbandon,
    /// Owner delivers the routed abandon on its next message turn.
    DeliverAbandon,
    /// Release after terminal confirmation.
    Drain,
    /// Ledger assertion point (drain tail / park / shutdown tail).
    CheckQuiescence,
}

impl Model for LeaseModel {
    type State = LeaseState;
    type Action = LeaseAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![LeaseState {
            phase: Phase::Idle,
            gen: 0,
            released_gen: None,
            acquired: 0,
            released: 0,
            pending_abandon: None,
            route_attempt_failed: false,
            route_failures: 0,
            guard_live: false,
            stale_acted: false,
            released_unconfirmed: false,
            quiescence_violated: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if matches!(state.phase, Phase::Idle | Phase::Released) {
            actions.push(LeaseAction::Acquire);
        }
        match state.phase {
            Phase::Armed => {
                actions.push(LeaseAction::Terminal(state.gen));
                // The physical world delivers a stale CQE regardless of the
                // design flag; `tag_terminal` only decides whether next_state
                // lets it ACT. `gen > 1` means a previous generation exists
                // (generation 1 is the first lease).
                if state.gen > 1 {
                    actions.push(LeaseAction::Terminal(state.gen - 1));
                }
                if state.guard_live {
                    actions.push(LeaseAction::OwnerAbandon);
                    actions.push(LeaseAction::ForeignAbandon);
                }
                // A second route attempt while the inbox is full. Included so
                // the route-failure accounting (I5) is reachable.
                if state.pending_abandon.is_some() {
                    actions.push(LeaseAction::ForeignAbandon);
                }
            }
            Phase::Quarantined { confirmed: false } => {
                actions.push(LeaseAction::Terminal(state.gen));
                if state.gen > 1 {
                    actions.push(LeaseAction::Terminal(state.gen - 1));
                }
            }
            Phase::Quarantined { confirmed: true } => {
                if state.gen > 1 {
                    actions.push(LeaseAction::Terminal(state.gen - 1));
                }
            }
            Phase::Released => {
                if state.gen > 1 {
                    actions.push(LeaseAction::Terminal(state.gen - 1));
                }
            }
            Phase::Idle => {}
        }
        if state.pending_abandon.is_some() {
            actions.push(LeaseAction::DeliverAbandon);
        }
        // A drain may only run after the routed abandon has been delivered:
        // a message still sitting in the inbox means the owner has not yet
        // quarantined the entry.
        if state.pending_abandon.is_none()
            && (state.phase == (Phase::Quarantined { confirmed: true })
                || (state.phase == (Phase::Quarantined { confirmed: false })
                    && !self.confirm_before_release))
        {
            actions.push(LeaseAction::Drain);
        }
        actions.push(LeaseAction::CheckQuiescence);
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = last.clone();
        match action {
            LeaseAction::Acquire => {
                if !matches!(s.phase, Phase::Idle | Phase::Released) {
                    return None;
                }
                s.gen += 1;
                s.acquired += 1;
                s.phase = Phase::Armed;
                s.guard_live = true;
            }
            LeaseAction::Terminal(g) => {
                let stale = g != s.gen;
                match s.phase {
                    Phase::Armed => {
                        if stale {
                            if self.tag_terminal {
                                return None;
                            }
                            s.stale_acted = true;
                            if s.guard_live {
                                // The stale CQE hit the current record: the
                                // record is released behind the still-live
                                // guard. The phase stays `Armed` so the
                                // violation is visible to I1/I3 instead of
                                // looking like a clean release.
                                s.released += 1;
                                s.released_gen = Some(s.gen);
                            }
                        } else if !s.guard_live {
                            // The guard was already dropped. A routed abandon
                            // is still in the inbox: the current terminal
                            // confirms it and the owner delivers next.
                            if s.pending_abandon.is_some() {
                                s.pending_abandon = None;
                                s.phase = Phase::Quarantined { confirmed: true };
                            } else {
                                // Silent drop: nothing was routed, so the
                                // terminal cannot confirm anything. Inert.
                                return None;
                            }
                        } else {
                            s.released += 1;
                            s.released_gen = Some(s.gen);
                            s.phase = Phase::Released;
                            s.guard_live = false;
                        }
                    }
                    Phase::Quarantined { confirmed: false } => {
                        if stale {
                            if self.tag_terminal {
                                return None;
                            }
                            // A stale CQE confirming the current quarantine.
                            s.stale_acted = true;
                        }
                        s.phase = Phase::Quarantined { confirmed: true };
                    }
                    Phase::Quarantined { confirmed: true } | Phase::Released => {
                        if !stale {
                            return None;
                        }
                        if self.tag_terminal {
                            return None;
                        }
                        s.released += 1;
                        s.released_gen = Some(s.gen);
                        s.stale_acted = true;
                        s.phase = Phase::Released;
                        s.guard_live = false;
                    }
                    Phase::Idle => return None,
                }
            }
            LeaseAction::OwnerAbandon => {
                if s.phase != Phase::Armed || !s.guard_live {
                    return None;
                }
                s.phase = Phase::Quarantined { confirmed: false };
                s.guard_live = false;
            }
            LeaseAction::ForeignAbandon => {
                if s.phase != Phase::Armed {
                    return None;
                }
                if !s.guard_live && s.pending_abandon.is_none() {
                    return None;
                }
                s.guard_live = false;
                if self.route_on_foreign_drop {
                    if s.pending_abandon.is_none() {
                        s.pending_abandon = Some(s.gen);
                    } else {
                        s.route_attempt_failed = true;
                        if self.count_route_failure {
                            s.route_failures += 1;
                        }
                    }
                }
                // Off: the drop does nothing. The phase stays `Armed` and the
                // guard is dead — the forgotten entry surfaces at I4.
            }
            LeaseAction::DeliverAbandon => {
                if s.pending_abandon.take().is_none() {
                    return None;
                }
                s.phase = Phase::Quarantined { confirmed: false };
            }
            LeaseAction::Drain => match s.phase {
                Phase::Quarantined { confirmed: true } if s.pending_abandon.is_none() => {
                    s.released += 1;
                    s.released_gen = Some(s.gen);
                    s.phase = Phase::Released;
                    s.guard_live = false;
                }
                Phase::Quarantined { confirmed: false }
                    if !self.confirm_before_release && s.pending_abandon.is_none() =>
                {
                    s.released += 1;
                    s.released_gen = Some(s.gen);
                    s.released_unconfirmed = true;
                    s.phase = Phase::Released;
                    s.guard_live = false;
                }
                _ => return None,
            },
            LeaseAction::CheckQuiescence => {
                let pending =
                    s.pending_abandon.is_some() || matches!(s.phase, Phase::Quarantined { .. });
                if !s.guard_live && !pending && s.released != s.acquired {
                    s.quiescence_violated = true;
                }
            }
        }
        Some(s)
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        state.gen <= 2 && state.acquired <= 2 && state.released <= 2 && state.route_failures <= 2
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            // I1: never released while the same generation's lease is live;
            // releases never outnumber acquisitions.
            Property::<Self>::always("I1-linear-ownership", |_, s| {
                !(s.guard_live && s.released_gen == Some(s.gen)) && s.released <= s.acquired
            }),
            // I2: an unconfirmed quarantine entry is never released.
            Property::<Self>::always("I2-abandon-not-release", |_, s| !s.released_unconfirmed),
            // I3: a stale CQE never acts on the current record.
            Property::<Self>::always("I3-generation-identity", |_, s| !s.stale_acted),
            // I4: at a quiescent point every acquisition has exactly one release.
            Property::<Self>::always("I4-ledger-closure", |_, s| !s.quiescence_violated),
            // I5: a failed route attempt is loud — it is counted.
            Property::<Self>::always("I5-loss-is-loud", |_, s| {
                !s.route_attempt_failed || s.route_failures > 0
            }),
        ]
    }
}

// ---------------------------------------------------------------------------
// Model 2: shutdown quiescence choreography
// ---------------------------------------------------------------------------

/// Shutdown racing a cross-thread abandon — finding #50's shape at protocol
/// level. `join_flushes_routes` is the designed decision: Join is disabled
/// while `pending_abandon || op_live` (they must resolve first).
/// `foreign_drop_routes` decides whether a foreign drop is routed at all; off =
/// silent forget (the D24/#43 leak class). A silent forget is invisible to
/// Model 1's safety invariants — the ledger never sees the abandoned op — so it
/// only surfaces at join quiescence (S1).
#[derive(Clone, Copy, Debug)]
struct ShutdownModel {
    join_flushes_routes: bool,
    foreign_drop_routes: bool,
}

const DESIGNED_SHUTDOWN: ShutdownModel = ShutdownModel {
    join_flushes_routes: true,
    foreign_drop_routes: true,
};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum SrvPhase {
    Serving,
    ShuttingDown,
    Joined,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ShutdownState {
    phase: SrvPhase,
    op_started: bool,
    op_live: bool,
    op_released: bool,
    pending_abandon: bool,
    joined_with_leak: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum ShutdownAction {
    StartOp,
    CompleteOp,
    OwnerAbandon,
    ForeignAbandon,
    DeliverAbandon,
    Shutdown,
    Join,
}

impl Model for ShutdownModel {
    type State = ShutdownState;
    type Action = ShutdownAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![ShutdownState {
            phase: SrvPhase::Serving,
            op_started: false,
            op_live: false,
            op_released: false,
            pending_abandon: false,
            joined_with_leak: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.phase == SrvPhase::Serving {
            if !state.op_started {
                actions.push(ShutdownAction::StartOp);
            }
            if !state.op_live {
                actions.push(ShutdownAction::Shutdown);
            }
        }
        if state.op_live {
            actions.push(ShutdownAction::CompleteOp);
            actions.push(ShutdownAction::OwnerAbandon);
            actions.push(ShutdownAction::ForeignAbandon);
        }
        if state.pending_abandon {
            actions.push(ShutdownAction::DeliverAbandon);
        }
        if state.phase == SrvPhase::ShuttingDown {
            actions.push(ShutdownAction::Join);
        }
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = last.clone();
        match action {
            ShutdownAction::StartOp => {
                if s.op_started || s.op_live || s.phase != SrvPhase::Serving {
                    return None;
                }
                s.op_started = true;
                s.op_live = true;
            }
            ShutdownAction::CompleteOp => {
                if !s.op_live {
                    return None;
                }
                s.op_live = false;
                s.op_released = true;
            }
            ShutdownAction::OwnerAbandon => {
                if !s.op_live {
                    return None;
                }
                s.op_live = false;
                s.op_released = true;
            }
            ShutdownAction::ForeignAbandon => {
                if !s.op_live {
                    return None;
                }
                s.op_live = false;
                if self.foreign_drop_routes {
                    s.pending_abandon = true;
                } else {
                    // Silent forget: the op is neither live nor released. Only
                    // the join oracle sees it.
                    s.op_released = false;
                }
            }
            ShutdownAction::DeliverAbandon => {
                if !s.pending_abandon {
                    return None;
                }
                s.pending_abandon = false;
                s.op_released = true;
            }
            ShutdownAction::Shutdown => {
                if s.phase != SrvPhase::Serving {
                    return None;
                }
                s.phase = SrvPhase::ShuttingDown;
            }
            ShutdownAction::Join => {
                if s.phase != SrvPhase::ShuttingDown {
                    return None;
                }
                if self.join_flushes_routes && (s.pending_abandon || s.op_live) {
                    return None;
                }
                s.phase = SrvPhase::Joined;
                if s.op_started && !s.op_released {
                    s.joined_with_leak = true;
                }
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::<Self>::always("S1-join-implies-quiescence", |_, s| {
                s.phase != SrvPhase::Joined || (!s.joined_with_leak && !s.pending_abandon)
            }),
            // Liveness sanity: a clean joined state is reachable. Without this
            // the checker could "pass" by never reaching Join at all.
            Property::<Self>::sometimes("S2-quiescence-reachable", |_, s| {
                s.phase == SrvPhase::Joined && s.op_released && !s.pending_abandon
            }),
        ]
    }
}

// ---------------------------------------------------------------------------
// Tests: designed protocols pass; each mutation is caught BY NAME.
// ---------------------------------------------------------------------------

#[test]
fn lease_designed_protocol_satisfies_all_invariants() {
    let checker = DESIGNED_LEASE.checker().spawn_bfs().join();
    eprintln!(
        "LeaseModel designed: {} unique states, max depth {}",
        checker.unique_state_count(),
        checker.max_depth()
    );
    checker.assert_properties();
}

#[test]
fn mutation_stale_terminal_is_caught_by_i3() {
    let mutated = LeaseModel {
        tag_terminal: false,
        ..DESIGNED_LEASE
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "LeaseModel tag_terminal=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("I3-generation-identity");
}

#[test]
fn mutation_unconfirmed_release_is_caught_by_i2() {
    let mutated = LeaseModel {
        confirm_before_release: false,
        ..DESIGNED_LEASE
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "LeaseModel confirm_before_release=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("I2-abandon-not-release");
}

#[test]
fn mutation_swallowed_route_failure_is_caught_by_i5() {
    let mutated = LeaseModel {
        count_route_failure: false,
        ..DESIGNED_LEASE
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "LeaseModel count_route_failure=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("I5-loss-is-loud");
}

#[test]
fn shutdown_designed_protocol_joins_only_quiescent() {
    let checker = DESIGNED_SHUTDOWN.checker().spawn_bfs().join();
    eprintln!(
        "ShutdownModel designed: {} unique states, max depth {}",
        checker.unique_state_count(),
        checker.max_depth()
    );
    checker.assert_properties();
}

#[test]
fn mutation_join_racing_route_is_caught_by_s1() {
    let mutated = ShutdownModel {
        join_flushes_routes: false,
        ..DESIGNED_SHUTDOWN
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "ShutdownModel join_flushes_routes=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("S1-join-implies-quiescence");
}

#[test]
fn mutation_silent_foreign_drop_is_caught_by_s1() {
    // A silent forget is invisible to Model 1's safety invariants: the ledger
    // never sees the abandoned op, so it only surfaces at join quiescence.
    let mutated = ShutdownModel {
        foreign_drop_routes: false,
        ..DESIGNED_SHUTDOWN
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "ShutdownModel foreign_drop_routes=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("S1-join-implies-quiescence");
}

#[test]
fn mutation_silent_route_drop_is_caught_by_i4() {
    // `route_on_foreign_drop` is a lease-model design flag distinct from the
    // shutdown model's `foreign_drop_routes`: the silent drop leaves the
    // ledger open (guard dead, entry still Armed), which I4 reports at the
    // quiescence point. Model 2's silent forget is invisible to this oracle
    // because the ledger never sees the abandoned op at all.
    let mutated = LeaseModel {
        route_on_foreign_drop: false,
        ..DESIGNED_LEASE
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "LeaseModel route_on_foreign_drop=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("I4-ledger-closure");
}

// ---------------------------------------------------------------------------
// Model 3: `Timeout<F>` (src/timer/timeout.rs) poll precedence
// ---------------------------------------------------------------------------
//
// `Timeout::poll` polls the inner future FIRST, then the sleep future:
// inner-ready wins over a simultaneously-expired sleep; a pending inner
// with an expired sleep yields `Err(TimeoutError)`; the sleep is never
// polled before a ready inner. The flags are the protocol decisions
// under mutation:
// - `inner_first`: designed poll order. Off = sleep-first: on a poll where
//   the inner would complete and the sleep has expired, the mutation
//   returns timeout instead of the inner value (caught by T1).
// - `timeout_cancels_inner`: designed behavior is that Timeout's Drop
//   drops the inner future (pin_project field order / Drop as written).
//   Off = the inner is forgotten (leaked) on timeout, so its resources
//   are never released (caught by T3 at the terminal observation).
//
// Semantics mapping (MUST #10):
//   source semantics (tokio `time::timeout`): if the future completes
//   before the deadline the value is returned; if the deadline passes
//   first the timeout error is returned and the future is dropped.
//   tie (both ready on the same poll): tokio polls the future first, so
//   completion wins the tie.
//   miniss semantics: `Timeout::poll` polls inner first (src/timer/
//   timeout.rs), matching the tokio tie rule; on timeout the wrapper is
//   dropped, dropping the inner future with it.
//   blocking/wait difference: both are non-blocking polls; the model
//   abstracts each poll as atomic and explores all environment outcomes.
//   pinning tests: `timeout_designed_protocol_inner_wins_and_cleans_up`
//   plus the two mutation tests below.

#[derive(Clone, Copy, Debug)]
struct TimeoutModel {
    inner_first: bool,
    timeout_cancels_inner: bool,
}

const DESIGNED_TIMEOUT: TimeoutModel = TimeoutModel {
    inner_first: true,
    timeout_cancels_inner: true,
};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum TPhase {
    /// Wrapper created, never polled. Inner not yet polled/registered.
    Fresh,
    /// Polled at least once, both pending. Sleep may be armed.
    Polling,
    /// Terminal: wrapper returned Ok(value). Inner resources released by
    /// completion.
    DoneOk,
    /// Terminal: wrapper returned Err(TimeoutError). Inner resources
    /// released iff timeout_cancels_inner (the mutation forgets it).
    DoneTimeout,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct TimeoutState {
    phase: TPhase,
    /// Sleep deadline reached (virtual clock past the duration).
    sleep_expired: bool,
    /// Inner would complete on its next poll.
    inner_ready: bool,
    /// Inner guard/resources still held.
    inner_live: bool,
    /// Timeout returned while inner was ready (tie broken wrongly).
    tie_broken_wrongly: bool,
    /// Timeout returned while inner was still live and never released.
    inner_leaked: bool,
    poll_count: u8,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum TimeoutAction {
    /// Environment: inner becomes ready.
    InnerReady,
    /// Environment: virtual clock passes the deadline.
    SleepExpire,
    /// One `Timeout::poll` step.
    Poll,
}

impl Model for TimeoutModel {
    type State = TimeoutState;
    type Action = TimeoutAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![TimeoutState {
            phase: TPhase::Fresh,
            sleep_expired: false,
            inner_ready: false,
            inner_live: true,
            tie_broken_wrongly: false,
            inner_leaked: false,
            poll_count: 0,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if matches!(state.phase, TPhase::Fresh | TPhase::Polling) {
            if !state.inner_ready {
                actions.push(TimeoutAction::InnerReady);
            }
            if !state.sleep_expired {
                actions.push(TimeoutAction::SleepExpire);
            }
            actions.push(TimeoutAction::Poll);
        }
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = last.clone();
        match action {
            TimeoutAction::InnerReady => {
                if s.inner_ready || !matches!(s.phase, TPhase::Fresh | TPhase::Polling) {
                    return None;
                }
                s.inner_ready = true;
            }
            TimeoutAction::SleepExpire => {
                if s.sleep_expired || !matches!(s.phase, TPhase::Fresh | TPhase::Polling) {
                    return None;
                }
                s.sleep_expired = true;
            }
            TimeoutAction::Poll => {
                if !matches!(s.phase, TPhase::Fresh | TPhase::Polling) {
                    return None;
                }
                s.poll_count += 1;
                s.phase = TPhase::Polling;
                let inner_wins = if self.inner_first {
                    s.inner_ready
                } else {
                    // Sleep-first mutation: an expired sleep is consulted
                    // before the inner future, so a simultaneously-ready
                    // inner loses the tie.
                    !s.sleep_expired && s.inner_ready
                };
                if inner_wins {
                    s.phase = TPhase::DoneOk;
                    s.inner_live = false;
                } else if s.sleep_expired {
                    if s.inner_ready && !self.inner_first {
                        s.tie_broken_wrongly = true;
                    }
                    s.phase = TPhase::DoneTimeout;
                    if s.inner_live && !self.timeout_cancels_inner {
                        s.inner_leaked = true;
                    }
                    s.inner_live = !self.timeout_cancels_inner && s.inner_live;
                }
                // Both pending: stays Polling (phase already set above).
            }
        }
        Some(s)
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        state.poll_count <= 4
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            // T1: a simultaneously-ready inner never loses to an expired
            // sleep under the designed poll order.
            Property::<Self>::always("T1-inner-wins-tie", |_, s| !s.tie_broken_wrongly),
            // T2: a timeout (DoneTimeout) never leaves the inner live
            // unless the mutation forgets it; designed: inner released.
            Property::<Self>::always("T2-timeout-releases-inner", |_, s| !s.inner_leaked),
            // T3: terminal phases are absorbing observations: DoneOk never
            // coexists with a live inner (completion released it).
            Property::<Self>::always("T3-ok-releases-inner", |_, s| {
                s.phase != TPhase::DoneOk || !s.inner_live
            }),
        ]
    }
}

#[test]
fn timeout_designed_protocol_inner_wins_and_cleans_up() {
    let checker = DESIGNED_TIMEOUT.checker().spawn_bfs().join();
    eprintln!(
        "TimeoutModel designed: {} unique states, max depth {}",
        checker.unique_state_count(),
        checker.max_depth()
    );
    checker.assert_properties();
}

#[test]
fn mutation_sleep_first_poll_is_caught_by_t1() {
    let mutated = TimeoutModel {
        inner_first: false,
        ..DESIGNED_TIMEOUT
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "TimeoutModel inner_first=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("T1-inner-wins-tie");
}

#[test]
fn mutation_forgotten_inner_on_timeout_is_caught_by_t2() {
    let mutated = TimeoutModel {
        timeout_cancels_inner: false,
        ..DESIGNED_TIMEOUT
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "TimeoutModel timeout_cancels_inner=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("T2-timeout-releases-inner");
}

// ---------------------------------------------------------------------------
// Model 4: bounded fixed-file slot table (`src/io/fixed_file.rs`)
// ---------------------------------------------------------------------------
//
// The production table is the shard-local registered-file cache behind
// `IOSQE_FIXED_FILE`: generation-stamped handles, refcounted slots, a
// bounded capacity, idle-only eviction, and no slot retired or re-pointed
// while an SQE still references it. The flags are the protocol decisions
// under mutation:
// - `stale_release_inert`: a release carrying a superseded generation is a
//   no-op. Off = it decrements the current occupant (identity swallowed).
// - `evict_only_idle`: eviction refuses a referenced slot. Off = a live
//   slot is retired out from under its in-flight operation.
// - `bounded_install`: install only into a free slot. Off = a new fd may
//   overwrite an occupied slot (the kernel index is re-pointed).
//
// Semantics mapping (MUST #10):
//   source semantics (`IORING_REGISTER_FILES_UPDATE` + `IOSQE_FIXED_FILE`):
//   an index names whatever file the kernel table currently holds; reusing
//   an index while an SQE is in flight aliases the wrong file.
//   miniss semantics: `FixedFileTable::{insert,acquire_existing,release,
//   rollback_insert,evict_idle,evict_fd}` — bounded cache with generation
//   stamps; eviction only for refs == 0; install reuses a freed index under
//   a bumped generation.
//   blocking/wait difference: none; every step is synchronous and
//   shard-local (the differential Tier-1 model drives the real table).
//   pinning tests: `resource_table_designed_protocol_stays_inside_bounds`
//   plus the three mutation tests below; production differential is
//   `fixed_file_table_matches_slot_oracle` in `src/io/fixed_file.rs`.

#[derive(Clone, Copy, Debug)]
struct ResourceTableModel {
    stale_release_inert: bool,
    evict_only_idle: bool,
    bounded_install: bool,
}

const DESIGNED_RESOURCE: ResourceTableModel = ResourceTableModel {
    stale_release_inert: true,
    evict_only_idle: true,
    bounded_install: true,
};

const RESOURCE_SLOTS: usize = 2;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct SlotState {
    installed: bool,
    generation: u8,
    refs: u8,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct ResourceState {
    slots: [SlotState; RESOURCE_SLOTS],
    next_generation: u8,
    /// A slot with live references was retired.
    retired_referenced: bool,
    /// An install re-pointed an occupied slot.
    repointed_live: bool,
    /// A release carrying the wrong generation touched the occupant.
    wrong_identity_release: bool,
    /// A release underflowed (accepted against zero references).
    release_underflow: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum ResourceAction {
    Install(u8),
    Acquire(u8),
    Release { slot: u8, generation: u8 },
    EvictIdle,
    EvictSlot(u8),
}

impl Model for ResourceTableModel {
    type State = ResourceState;
    type Action = ResourceAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![ResourceState {
            slots: [SlotState {
                installed: false,
                generation: 0,
                refs: 0,
            }; RESOURCE_SLOTS],
            next_generation: 1,
            retired_referenced: false,
            repointed_live: false,
            wrong_identity_release: false,
            release_underflow: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        for slot in 0..RESOURCE_SLOTS as u8 {
            let index = slot as usize;
            actions.push(ResourceAction::Install(slot));
            actions.push(ResourceAction::EvictSlot(slot));
            if state.slots[index].installed {
                actions.push(ResourceAction::Acquire(slot));
                let generation = state.slots[index].generation;
                actions.push(ResourceAction::Release { slot, generation });
                if generation > 1 {
                    actions.push(ResourceAction::Release {
                        slot,
                        generation: generation - 1,
                    });
                }
            }
        }
        actions.push(ResourceAction::EvictIdle);
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = last.clone();
        match action {
            ResourceAction::Install(slot) => {
                let index = slot as usize;
                if index >= RESOURCE_SLOTS {
                    return None;
                }
                if s.slots[index].installed {
                    if self.bounded_install {
                        return None;
                    }
                    if s.slots[index].refs > 0 {
                        s.repointed_live = true;
                    }
                }
                let generation = s.next_generation;
                s.next_generation = s.next_generation.wrapping_add(1).max(1);
                s.slots[index] = SlotState {
                    installed: true,
                    generation,
                    refs: 1,
                };
            }
            ResourceAction::Acquire(slot) => {
                let index = slot as usize;
                if index >= RESOURCE_SLOTS || !s.slots[index].installed {
                    return None;
                }
                if s.slots[index].refs == u8::MAX {
                    return None;
                }
                s.slots[index].refs += 1;
            }
            ResourceAction::Release { slot, generation } => {
                let index = slot as usize;
                if index >= RESOURCE_SLOTS {
                    return None;
                }
                let matches = s.slots[index].installed && s.slots[index].generation == generation;
                if matches {
                    if s.slots[index].refs == 0 {
                        return None;
                    }
                    s.slots[index].refs -= 1;
                } else if !self.stale_release_inert {
                    if s.slots[index].refs == 0 {
                        s.release_underflow = true;
                    } else {
                        s.wrong_identity_release = true;
                        s.slots[index].refs -= 1;
                    }
                }
            }
            ResourceAction::EvictIdle => {
                if let Some(index) = s
                    .slots
                    .iter()
                    .position(|slot| slot.installed && slot.refs == 0)
                {
                    s.slots[index].installed = false;
                }
            }
            ResourceAction::EvictSlot(slot) => {
                let index = slot as usize;
                if index >= RESOURCE_SLOTS || !s.slots[index].installed {
                    return None;
                }
                let referenced = s.slots[index].refs > 0;
                if referenced && self.evict_only_idle {
                    return None;
                }
                if referenced {
                    s.retired_referenced = true;
                }
                s.slots[index].installed = false;
                s.slots[index].refs = 0;
            }
        }
        Some(s)
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        state.next_generation <= 4 && state.slots.iter().all(|slot| slot.refs <= 3)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            // R1: a referenced slot is never retired.
            Property::<Self>::always("R1-referenced-slot-never-retired", |_, s| {
                !s.retired_referenced
            }),
            // R2: a release never underflows and never touches a replacement.
            Property::<Self>::always("R2-release-identity-is-stable", |_, s| {
                !s.release_underflow && !s.wrong_identity_release
            }),
            // R3: an install never re-points an occupied slot.
            Property::<Self>::always("R3-install-never-repoints", |_, s| !s.repointed_live),
            // Liveness sanity: a fully drained table is reachable (the
            // checker cannot pass by never reaching quiescence).
            Property::<Self>::sometimes("R4-quiescence-reachable", |_, s| {
                s.slots.iter().all(|slot| !slot.installed) && !s.retired_referenced
            }),
        ]
    }
}

#[test]
fn resource_table_designed_protocol_stays_inside_bounds() {
    let checker = DESIGNED_RESOURCE.checker().spawn_bfs().join();
    eprintln!(
        "ResourceTableModel designed: {} unique states, max depth {}",
        checker.unique_state_count(),
        checker.max_depth()
    );
    checker.assert_properties();
}

#[test]
fn mutation_stale_release_is_caught_by_r2() {
    let mutated = ResourceTableModel {
        stale_release_inert: false,
        ..DESIGNED_RESOURCE
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "ResourceTableModel stale_release_inert=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("R2-release-identity-is-stable");
}

#[test]
fn mutation_evict_referenced_slot_is_caught_by_r1() {
    let mutated = ResourceTableModel {
        evict_only_idle: false,
        ..DESIGNED_RESOURCE
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "ResourceTableModel evict_only_idle=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("R1-referenced-slot-never-retired");
}

#[test]
fn mutation_install_over_an_occupied_slot_is_caught_by_r3() {
    let mutated = ResourceTableModel {
        bounded_install: false,
        ..DESIGNED_RESOURCE
    };
    let checker = mutated.checker().spawn_bfs().join();
    eprintln!(
        "ResourceTableModel bounded_install=false: {} unique states",
        checker.unique_state_count()
    );
    checker.assert_any_discovery("R3-install-never-repoints");
}
