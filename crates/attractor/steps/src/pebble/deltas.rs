//! Streamed fragments, recorded a block at a time.
//!
//! Pebble publishes a model's text, its reasoning and a tool's output while
//! they stream: one `TextDelta`, `ReasoningDelta` or `ToolCallOutputDelta`
//! per fragment, often a single token. Recorded one for one, the fragments
//! are most of a run's records, and each costs a durable write on the
//! session's critical path. They carry nothing the stream does not commit
//! again: `AssistantMessage` holds a turn's text and reasoning, and
//! `ToolCallCompleted` a call's output.
//!
//! The node's sink therefore folds them through [`Deltas`]: consecutive
//! fragments of one kind, from one session and tool call, become one event
//! of the same variant whose `delta` is their text joined, under the
//! envelope of the last fragment it holds. A consumer that appends deltas
//! reads the same text; `seq` still rises along the stream, with gaps where
//! fragments were joined.
//!
//! A block is recorded when the stream moves on: any event that is not a
//! fragment, or a fragment of another kind or tool call in a session that
//! already holds a block. Every held block is recorded then, in stream
//! order, ahead of the event that ended it. A block still streaming is
//! recorded in pieces, once it has been held for [`MAX_HELD`] or has grown
//! to [`MAX_BLOCK_BYTES`], so a long answer keeps reaching the log and its
//! observers while it streams. The sink reports each arriving fragment as
//! live activity separately, so buffering cannot exhaust a short stall budget.
//!
//! What this gives up: a fragment is acknowledged to Pebble when it is
//! held, before it is in the log. A node that is killed loses the fragments
//! held at that moment, at most [`MAX_HELD`] of streaming. Every other
//! event is still acknowledged only once it, and each fragment before it,
//! is recorded.

use std::time::Duration;

use pebble_coding_agent::events::{CodingAgentEvent, CodingEvent};
use tokio::time::Instant;

/// How long a block is held before the fragments so far are recorded.
pub(super) const MAX_HELD: Duration = Duration::from_secs(1);

/// How large a held block grows before it is recorded.
pub(super) const MAX_BLOCK_BYTES: usize = 64 * 1024;

/// What the sink does with one event of the stream.
#[derive(Debug, PartialEq)]
pub(super) struct Fold {
    /// The blocks to record now, in stream order, ahead of the event.
    pub blocks: Vec<CodingAgentEvent>,
    /// The event is a fragment and is held: it is not recorded on its own.
    pub held:   bool,
}

/// The blocks of one stream that are still being joined: at most one per
/// session.
#[derive(Debug, Default)]
pub(super) struct Deltas {
    held: Vec<Block>,
}

#[derive(Debug)]
struct Block {
    /// The joined fragments, under the envelope of the last one.
    event: CodingAgentEvent,
    since: Instant,
}

impl Deltas {
    /// Takes in the stream's next event, read at `now`.
    pub(super) fn fold(&mut self, event: &CodingAgentEvent, now: Instant) -> Fold {
        let Some(fragment) = fragment(&event.event) else {
            return Fold {
                blocks: self.take(),
                held:   false,
            };
        };
        let mut blocks = Vec::new();
        if let Some(block) = self.held.iter_mut().find(|block| continues(block, event)) {
            block.append(event, fragment);
        } else {
            if self
                .held
                .iter()
                .any(|block| block.event.session_id == event.session_id)
            {
                blocks = self.take();
            }
            self.held.push(Block {
                event: event.clone(),
                since: now,
            });
        }
        if self.held.iter().any(|block| block.is_due(now)) {
            blocks.extend(self.take());
        }
        Fold { blocks, held: true }
    }

    /// Every held block, in stream order.
    fn take(&mut self) -> Vec<CodingAgentEvent> {
        let mut blocks: Vec<_> = self.held.drain(..).map(|block| block.event).collect();
        blocks.sort_by_key(|event| event.seq);
        blocks
    }
}

impl Block {
    fn append(&mut self, event: &CodingAgentEvent, fragment: &str) {
        if let Some(text) = fragment_mut(&mut self.event.event) {
            text.push_str(fragment);
        }
        self.event.seq = event.seq;
        self.event.timestamp = event.timestamp;
    }

    fn is_due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) >= MAX_HELD
            || fragment(&self.event.event).is_some_and(|text| text.len() >= MAX_BLOCK_BYTES)
    }
}

/// Whether `event` is the next fragment of `block`: the same kind, from the
/// same session and tool call.
fn continues(block: &Block, event: &CodingAgentEvent) -> bool {
    block.event.session_id == event.session_id
        && block.event.tool_call_id == event.tool_call_id
        && matches!(
            (&block.event.event, &event.event),
            (CodingEvent::TextDelta { .. }, CodingEvent::TextDelta { .. })
                | (
                    CodingEvent::ReasoningDelta { .. },
                    CodingEvent::ReasoningDelta { .. }
                )
                | (
                    CodingEvent::ToolCallOutputDelta { .. },
                    CodingEvent::ToolCallOutputDelta { .. }
                )
        )
}

/// The text of a streamed fragment; `None` for every other event.
fn fragment(event: &CodingEvent) -> Option<&str> {
    match event {
        CodingEvent::TextDelta { delta }
        | CodingEvent::ReasoningDelta { delta }
        | CodingEvent::ToolCallOutputDelta { delta } => Some(delta),
        _ => None,
    }
}

fn fragment_mut(event: &mut CodingEvent) -> Option<&mut String> {
    match event {
        CodingEvent::TextDelta { delta }
        | CodingEvent::ReasoningDelta { delta }
        | CodingEvent::ToolCallOutputDelta { delta } => Some(delta),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use pebble_coding_agent::events::{CodingAgentEvent, CodingEvent};
    use tokio::time::Instant;

    use super::{Deltas, Fold, MAX_BLOCK_BYTES, MAX_HELD};

    fn event(seq: u64, session: &str, event: CodingEvent) -> CodingAgentEvent {
        let mut envelope = CodingAgentEvent::new(
            session,
            event,
            SystemTime::UNIX_EPOCH + Duration::from_secs(seq),
        );
        envelope.seq = seq;
        "root".clone_into(&mut envelope.stream_id);
        envelope
    }

    fn text(delta: &str) -> CodingEvent {
        CodingEvent::TextDelta {
            delta: delta.to_owned(),
        }
    }

    fn reasoning(delta: &str) -> CodingEvent {
        CodingEvent::ReasoningDelta {
            delta: delta.to_owned(),
        }
    }

    fn held() -> Fold {
        Fold {
            blocks: Vec::new(),
            held:   true,
        }
    }

    #[test]
    fn fragments_of_one_block_are_recorded_once_ahead_of_what_ends_it() {
        let mut deltas = Deltas::default();
        let now = Instant::now();
        assert_eq!(deltas.fold(&event(1, "a", reasoning("Let")), now), held());
        assert_eq!(deltas.fold(&event(2, "a", reasoning(" me")), now), held());
        assert_eq!(deltas.fold(&event(3, "a", reasoning(" see.")), now), held());

        let fold = deltas.fold(&event(4, "a", CodingEvent::ProcessingEnd), now);

        assert_eq!(fold, Fold {
            blocks: vec![event(3, "a", reasoning("Let me see."))],
            held:   false,
        });
    }

    #[test]
    fn another_kind_in_the_same_session_ends_the_block() {
        let mut deltas = Deltas::default();
        let now = Instant::now();
        deltas.fold(&event(1, "a", reasoning("think")), now);
        deltas.fold(&event(2, "a", reasoning("ing")), now);

        let fold = deltas.fold(&event(3, "a", text("answer")), now);

        assert_eq!(fold, Fold {
            blocks: vec![event(2, "a", reasoning("thinking"))],
            held:   true,
        });
    }

    #[test]
    fn another_tool_call_in_the_same_session_ends_the_block() {
        let output = |seq, call: &str, delta: &str| {
            let mut envelope = event(seq, "a", CodingEvent::ToolCallOutputDelta {
                delta: delta.to_owned(),
            });
            envelope.tool_call_id = Some(call.to_owned());
            envelope
        };
        let mut deltas = Deltas::default();
        let now = Instant::now();
        deltas.fold(&output(1, "one", "a"), now);
        deltas.fold(&output(2, "one", "b"), now);

        let fold = deltas.fold(&output(3, "two", "c"), now);

        assert_eq!(fold, Fold {
            blocks: vec![output(2, "one", "ab")],
            held:   true,
        });
    }

    #[test]
    fn sessions_that_stream_at_once_keep_their_own_blocks_in_stream_order() {
        let mut deltas = Deltas::default();
        let now = Instant::now();
        deltas.fold(&event(1, "child", text("c1")), now);
        deltas.fold(&event(2, "parent", text("p1")), now);
        deltas.fold(&event(3, "parent", text("p2")), now);
        deltas.fold(&event(4, "child", text("c2")), now);

        let fold = deltas.fold(&event(5, "parent", CodingEvent::ProcessingEnd), now);

        assert_eq!(fold.blocks, vec![
            event(3, "parent", text("p1p2")),
            event(4, "child", text("c1c2")),
        ]);
    }

    #[test]
    fn a_block_still_streaming_is_recorded_once_it_was_held_long_enough() {
        let mut deltas = Deltas::default();
        let start = Instant::now();
        deltas.fold(&event(1, "a", text("one")), start);
        let early = deltas.fold(&event(2, "a", text(" two")), start + MAX_HELD / 2);
        assert_eq!(early, held());

        let due = deltas.fold(&event(3, "a", text(" three")), start + MAX_HELD);

        assert_eq!(due, Fold {
            blocks: vec![event(3, "a", text("one two three"))],
            held:   true,
        });
        // The next fragment starts a new piece of the same block.
        assert_eq!(
            deltas.fold(&event(4, "a", text(" four")), start + MAX_HELD),
            held()
        );
    }

    #[test]
    fn a_block_is_recorded_once_it_is_large() {
        let mut deltas = Deltas::default();
        let now = Instant::now();
        let half = "x".repeat(MAX_BLOCK_BYTES / 2);
        assert_eq!(deltas.fold(&event(1, "a", text(&half)), now), held());

        let fold = deltas.fold(&event(2, "a", text(&half)), now);

        assert_eq!(fold.blocks, vec![event(2, "a", text(&half.repeat(2)))]);
    }
}
