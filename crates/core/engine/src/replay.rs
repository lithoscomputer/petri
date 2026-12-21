//! Replay: rebuild a run from its event log. Resume: rebuild it and say what
//! is still owed.
//!
//! Only [`EventOrigin::External`] records are fed back. Everything the core
//! produced — routed tokens, splices, cascading cancellations — it produces
//! again. That is what makes a byte-identical replayed log a real determinism
//! check rather than a copy: if any core decision depended on a clock, on
//! iteration order, or on anything outside the state, the two logs diverge.
//!
//! [`resume`] leans on the same determinism from the other side: because
//! `apply` regenerates every command byte-identically, nothing about in-flight
//! work needs separate persistence — the log alone says which effects a dead
//! driver still owed.

use std::collections::BTreeMap;
use std::mem;

use ir::{FiringId, Graph};

use crate::apply::apply;
use crate::event::{Command, DecisionId, Event};
use crate::log::{EventLog, EventOrigin, EventRecord};
use crate::state::EngineState;

/// Replay a log against the graph the run started from.
///
/// The graph must be the original one, before any splice: expansions are
/// re-derived from the events, not read back from a mutated graph.
pub fn replay(graph: Graph, log: &EventLog) -> EngineState {
    replay_with(graph, log, drop)
}

/// The replay fold: every external event applied in order, each step's commands
/// handed to `on_commands`.
fn replay_with(
    graph: Graph,
    log: &EventLog,
    mut on_commands: impl FnMut(Vec<Command>),
) -> EngineState {
    let mut state = EngineState::new(graph);
    for event in log.external_events() {
        let (next, commands) = apply(state, event.clone());
        state = next;
        on_commands(commands);
    }
    state
}

/// A replayed log that does not match the original, byte for byte.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "replay diverged from the original log: {original_records} records became \
     {replayed_records}{}",
    .first_divergence.map(|seq| format!(", first difference at seq {seq}")).unwrap_or_default()
)]
pub struct ReplayMismatch {
    pub original_records: usize,
    pub replayed_records: usize,
    /// The first sequence number whose record differs, when both logs reach it.
    pub first_divergence: Option<u64>,
}

/// Everything a driver needs to continue a run whose process died.
pub struct ResumePoint {
    /// The rebuilt state. Its log is the loaded prefix plus every record replay
    /// regenerated past it.
    pub state:        EngineState,
    /// The effects still owed, in dispatch order: `AcquireScope` for each held
    /// scope, then — per live firing — either its last `StartStep` (not
    /// awaiting a retry) or its last `ScheduleRetry` (awaiting one). The
    /// two sets are disjoint because `awaiting_retry()` is a subset of
    /// `live_firings()`, and re-issuing both would execute the step before
    /// its backoff.
    pub pending:      Vec<Command>,
    /// The firings whose step will actually execute again — live, not awaiting
    /// a retry, not cancelling. Resume is invisible in the log, so this is
    /// where a host learns what to mint new execution identities for.
    pub redispatched: Vec<FiringId>,
}

/// Rebuild a crashed run's state by replay and reconcile what is still owed.
///
/// The loaded log must be a **byte-prefix** of the regenerated one — not equal:
/// a crash can land between an External append and the flush of the Core
/// records it derived, so the regenerated log may be longer, and that is fine.
/// Anything else is real divergence and refuses with [`ReplayMismatch`].
///
/// Deliberately absent from `pending`: `DeliverControl` — a logged
/// `ControlRequested{Deliver}` made the state reproducible, but the payload is
/// not re-forwarded; the resumed step waits again and the host re-sends what
/// its own store says is outstanding.
pub fn resume(graph: Graph, log: &EventLog) -> Result<ResumePoint, ReplayMismatch> {
    let mut replay = Replay::new(graph);
    for event in log.external_events() {
        replay.apply(event.clone());
    }
    verify_prefix(log, &replay.state.log)?;
    Ok(replay.resume_point())
}

/// A replay that can be continued: the state after the records replayed so
/// far, and the last `StartStep` and `ScheduleRetry` of each firing, which is
/// all [`resume`] reads from the command stream.
///
/// A caller that keeps a long log can keep this too, and extend it by the
/// records appended since instead of replaying the whole log again. The result
/// is the one a full replay gives, because replay is this same fold.
#[derive(Clone, Debug, PartialEq)]
pub struct Replay {
    state:      EngineState,
    last_start: BTreeMap<FiringId, Command>,
    last_retry: BTreeMap<FiringId, Command>,
}

impl Replay {
    /// Nothing replayed yet.
    pub fn new(graph: Graph) -> Self {
        Self {
            state:      EngineState::new(graph),
            last_start: BTreeMap::new(),
            last_retry: BTreeMap::new(),
        }
    }

    /// [`verify_replay`], keeping what a continuation needs.
    pub fn verified(graph: Graph, log: &EventLog) -> Result<Self, ReplayMismatch> {
        let mut replay = Self::new(graph);
        replay.extend(log.records())?;
        Ok(replay)
    }

    /// The state after every record replayed so far.
    pub fn state(&self) -> &EngineState {
        &self.state
    }

    /// Apply one external event, as replay feeds it, and return its commands.
    pub fn apply(&mut self, event: Event) -> Vec<Command> {
        let state = mem::replace(&mut self.state, EngineState::new(Graph::default()));
        let (next, commands) = apply(state, event);
        self.state = next;
        for command in &commands {
            match command {
                Command::StartStep(resolved) => {
                    self.last_start.insert(resolved.id(), command.clone());
                }
                Command::ScheduleRetry { firing, .. } => {
                    self.last_retry.insert(*firing, command.clone());
                }
                // Everything else is reconciled from the final state (scopes)
                // or deliberately not re-issued (deliveries).
                Command::DeliverControl { .. }
                | Command::Admit { .. }
                | Command::ResolveRouting { .. }
                | Command::ExpandNode { .. }
                | Command::AcquireScope { .. }
                | Command::ReleaseScope { .. }
                | Command::FinishExecution { .. } => {}
            }
        }
        commands
    }

    /// Replay the stored records that follow the ones already replayed, and
    /// check them as [`verify_replay`] does: the regenerated records must equal
    /// them byte for byte, and no more. `records` starts at the next sequence
    /// number and ends on a whole host event. On a mismatch the replay is left
    /// part-applied; drop it.
    pub fn extend(&mut self, records: &[EventRecord]) -> Result<(), ReplayMismatch> {
        let start = self.state.log.len();
        let mismatch = |replay: &Self, first_divergence| ReplayMismatch {
            original_records: start + records.len(),
            replayed_records: replay.state.log.len(),
            first_divergence,
        };
        for (offset, record) in records.iter().enumerate() {
            if record.seq != (start + offset) as u64 {
                return Err(mismatch(self, Some(record.seq)));
            }
            if record.origin == EventOrigin::External {
                self.apply(record.event.clone());
            }
        }
        let rebuilt = &self.state.log.records()[start.min(self.state.log.len())..];
        for (original, regenerated) in records.iter().zip(rebuilt) {
            let original_bytes = serde_json::to_vec(original).expect("a record always encodes");
            let regenerated_bytes =
                serde_json::to_vec(regenerated).expect("a record always encodes");
            if original_bytes != regenerated_bytes {
                return Err(mismatch(self, Some(original.seq)));
            }
        }
        if rebuilt.len() != records.len() {
            return Err(mismatch(self, None));
        }
        Ok(())
    }

    /// What [`resume`] answers for the records replayed so far.
    pub fn resume_point(&self) -> ResumePoint {
        let state = &self.state;
        let mut pending: Vec<Command> = state
            .held_scopes()
            .map(|scope| Command::AcquireScope { scope })
            .collect();
        pending.extend(
            state
                .pending_admissions()
                .map(|(decision_id, _)| Command::Admit { decision_id }),
        );
        pending.extend(
            state
                .pending_routings()
                .map(|routing| Command::ResolveRouting {
                    decision_id:     DecisionId::route(routing.firing, routing.attempt),
                    restart_allowed: routing.restart_allowed,
                    groups:          routing.groups.clone(),
                }),
        );
        let mut redispatched = Vec::new();
        for firing in state.live_firings() {
            if state.is_awaiting_admission(firing.id) {
                continue;
            }
            if firing.awaiting_retry {
                let retry =
                    self.last_retry.get(&firing.id).cloned().expect(
                        "an awaiting-retry firing has a ScheduleRetry; apply is deterministic",
                    );
                pending.push(retry);
            } else {
                let start = self
                    .last_start
                    .get(&firing.id)
                    .cloned()
                    .expect("a live firing has a StartStep; apply is deterministic");
                if !firing.cancelling {
                    redispatched.push(firing.id);
                }
                pending.push(start);
            }
        }
        ResumePoint {
            state: state.clone(),
            pending,
            redispatched,
        }
    }
}

/// The loaded log must be a byte-prefix of the regenerated one. Byte-wise per
/// record — record `PartialEq` is weaker (JSON maps compare
/// order-insensitively). `verify_replay` is this plus "and no longer".
fn verify_prefix(loaded: &EventLog, rebuilt: &EventLog) -> Result<(), ReplayMismatch> {
    let mismatch = |first_divergence| ReplayMismatch {
        original_records: loaded.len(),
        replayed_records: rebuilt.len(),
        first_divergence,
    };
    for (a, b) in loaded.records().iter().zip(rebuilt.records()) {
        let original = serde_json::to_vec(a).expect("a record always encodes");
        let regenerated = serde_json::to_vec(b).expect("a record always encodes");
        if original != regenerated {
            return Err(mismatch(Some(a.seq)));
        }
    }
    if rebuilt.len() < loaded.len() {
        return Err(mismatch(None));
    }
    Ok(())
}

/// Replay a log and check that the result is byte-identical to the original.
///
/// This is the determinism canary. Run it wherever a new source of state enters
/// the core.
pub fn verify_replay(graph: Graph, log: &EventLog) -> Result<EngineState, ReplayMismatch> {
    let state = replay(graph, log);
    verify_prefix(log, &state.log)?;
    if state.log.len() > log.len() {
        return Err(ReplayMismatch {
            original_records: log.len(),
            replayed_records: state.log.len(),
            first_divergence: None,
        });
    }
    Ok(state)
}
