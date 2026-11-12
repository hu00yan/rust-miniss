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
