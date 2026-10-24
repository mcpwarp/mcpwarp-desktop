//! One `register`/`unregister` in flight per connection (MCPWARP.md §2.6
//! Frames in flight, §3.2 One controller per connection). Every session on
//! the shared client assumes it owns the connection, so the engine holds
//! back the inputs that make a session send (welcome, register retry,
//! `enable`, `close`) until the connection's slot is free and that session
//! is first in line, and hands each reply to the sender of the frame on the
//! wire.

use std::collections::VecDeque;

use ws_mixer::ConnId;

/// Whose frame it is.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum Sender {
    /// A session, by its id.
    Session(u64),
    /// The engine's own `unregister` of a stale name.
    Engine,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Slot {
    Free,
    /// A frame is out; the next reply on the connection answers it.
    OnWire(Sender),
    /// `OVERLOADED` dropped this sender's frame; the slot is kept for its
    /// re-send (§2.6 `OVERLOADED` re-send).
    Reserved(Sender),
}

/// Whom a reply on the queue's connection is for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum Reply {
    /// It answers this sender's frame.
    Answers(Sender),
    /// Nothing is on the wire, but this sender holds the slot for an
    /// `OVERLOADED` re-send; a session decides what the reply means.
    Reserved(Sender),
    /// Nothing is outstanding.
    Nothing,
}

/// The slot and the senders waiting for it, on one connection. `T` is what
/// a waiting sender runs once it is its turn.
pub(super) struct FrameQueue<T> {
    conn: Option<ConnId>,
    slot: Slot,
    waiting: VecDeque<(Sender, T)>,
}

impl<T> FrameQueue<T> {
    pub(super) fn new() -> Self {
        Self {
            conn: None,
            slot: Slot::Free,
            waiting: VecDeque::new(),
        }
    }

    /// The connection frames go out on.
    pub(super) fn conn(&self) -> Option<ConnId> {
        self.conn
    }

    /// Starts over on `conn` with a free slot; returns what was waiting.
    pub(super) fn reset(&mut self, conn: Option<ConnId>) -> Vec<(Sender, T)> {
        self.conn = conn;
        self.slot = Slot::Free;
        self.waiting.drain(..).collect()
    }

    pub(super) fn push(&mut self, sender: Sender, item: T) {
        self.waiting.push_back((sender, item));
    }

    /// What may run now: the first waiting entry while the slot is free, or
    /// the reserving session's own first entry (its `close` or `enable`
    /// folds into the re-send it holds the slot for). The engine's own
    /// re-send is not in line: nothing runs while it holds the slot.
    pub(super) fn next(&mut self) -> Option<(Sender, T)> {
        match self.slot {
            Slot::Free => self.waiting.pop_front(),
            Slot::Reserved(holder @ Sender::Session(_)) => {
                let at = self.waiting.iter().position(|(s, _)| *s == holder)?;
                self.waiting.remove(at)
            }
            Slot::Reserved(Sender::Engine) | Slot::OnWire(_) => None,
        }
    }

    /// `sender`'s frame went out. `false` when another sender's frame holds
    /// the slot (the frame went out anyway).
    pub(super) fn sent(&mut self, sender: Sender) -> bool {
        let clean = match self.slot {
            Slot::Free => true,
            Slot::Reserved(holder) => sender == holder,
            Slot::OnWire(_) => false,
        };
        if clean {
            self.slot = Slot::OnWire(sender);
        }
        clean
    }

    /// A `registered`, `unregistered` or whole-frame `error` arrived on the
    /// queue's connection. It answers the frame on the wire, which frees the
    /// slot; `OVERLOADED` instead keeps it for the session's re-send.
    pub(super) fn answer(&mut self, overloaded: bool) -> Reply {
        match self.slot {
            Slot::OnWire(sender) => {
                self.slot = if overloaded {
                    Slot::Reserved(sender)
                } else {
                    Slot::Free
                };
                Reply::Answers(sender)
            }
            Slot::Reserved(holder) => Reply::Reserved(holder),
            Slot::Free => Reply::Nothing,
        }
    }

    /// The sender holding the slot for an `OVERLOADED` re-send.
    pub(super) fn reserved(&self) -> Option<Sender> {
        match self.slot {
            Slot::Reserved(holder) => Some(holder),
            _ => None,
        }
    }

    /// Ends a reservation: the re-send it was kept for will not happen.
    pub(super) fn unreserve(&mut self) {
        if matches!(self.slot, Slot::Reserved(_)) {
            self.slot = Slot::Free;
        }
    }

    /// Takes session `id`'s waiting entries out of line.
    pub(super) fn remove(&mut self, id: u64) -> Vec<T> {
        let mut out = Vec::new();
        let mut kept = VecDeque::with_capacity(self.waiting.len());
        for (s, item) in self.waiting.drain(..) {
            if s == Sender::Session(id) {
                out.push(item);
            } else {
                kept.push_back((s, item));
            }
        }
        self.waiting = kept;
        out
    }

    /// Session `id` is gone: its waiting entries and its reservation go. A
    /// frame of its still on the wire keeps the slot until the edge
    /// answers it.
    pub(super) fn forget(&mut self, id: u64) {
        self.remove(id);
        if self.slot == Slot::Reserved(Sender::Session(id)) {
            self.slot = Slot::Free;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(n: u64) -> Option<ConnId> {
        Some(ConnId::new_for_test(n))
    }

    fn queue() -> FrameQueue<&'static str> {
        let mut q = FrameQueue::new();
        q.reset(conn(1));
        q
    }

    #[test]
    fn one_frame_on_the_wire_and_the_rest_in_order() {
        let mut q = queue();
        q.push(Sender::Session(1), "a");
        q.push(Sender::Session(2), "b");
        assert_eq!(q.next(), Some((Sender::Session(1), "a")));
        assert!(q.sent(Sender::Session(1)));
        assert_eq!(q.next(), None, "the slot is taken");
        assert_eq!(q.answer(false), Reply::Answers(Sender::Session(1)));
        assert_eq!(q.next(), Some((Sender::Session(2), "b")));
    }

    #[test]
    fn a_trigger_that_sends_nothing_leaves_the_slot_free() {
        let mut q = queue();
        q.push(Sender::Session(1), "a");
        q.push(Sender::Session(2), "b");
        assert_eq!(q.next(), Some((Sender::Session(1), "a")));
        assert_eq!(q.next(), Some((Sender::Session(2), "b")));
        assert_eq!(q.next(), None);
    }

    #[test]
    fn a_reply_with_nothing_out_answers_nothing() {
        let mut q = queue();
        assert_eq!(q.answer(false), Reply::Nothing);
        assert_eq!(q.answer(true), Reply::Nothing);
    }

    #[test]
    fn overloaded_keeps_the_slot_for_the_re_send() {
        let mut q = queue();
        q.push(Sender::Session(2), "b");
        q.push(Sender::Session(1), "close");
        assert!(q.sent(Sender::Session(1)));
        assert_eq!(q.answer(true), Reply::Answers(Sender::Session(1)));
        assert_eq!(q.reserved(), Some(Sender::Session(1)));
        // Only the reserving session's own entry may run meanwhile.
        assert_eq!(q.next(), Some((Sender::Session(1), "close")));
        assert_eq!(q.next(), None);
        // A reply during the pause goes to it and changes nothing.
        assert_eq!(q.answer(false), Reply::Reserved(Sender::Session(1)));
        assert!(!q.sent(Sender::Session(2)), "not its slot");
        assert!(q.sent(Sender::Session(1)), "the re-send");
        assert_eq!(q.answer(false), Reply::Answers(Sender::Session(1)));
        assert_eq!(q.next(), Some((Sender::Session(2), "b")));
    }

    #[test]
    fn an_overloaded_engine_frame_keeps_the_slot_for_its_re_send() {
        let mut q = queue();
        q.push(Sender::Engine, "another release");
        q.push(Sender::Session(1), "a");
        assert!(q.sent(Sender::Engine));
        assert_eq!(q.answer(true), Reply::Answers(Sender::Engine));
        assert_eq!(q.reserved(), Some(Sender::Engine));
        // Not even the engine's next waiting entry jumps the re-send.
        assert_eq!(q.next(), None);
        assert!(!q.sent(Sender::Session(1)));
        assert!(q.sent(Sender::Engine), "the re-send");
        assert_eq!(q.answer(false), Reply::Answers(Sender::Engine));
        assert_eq!(q.next(), Some((Sender::Engine, "another release")));
    }

    #[test]
    fn a_gone_sender_keeps_its_frame_on_the_wire_but_not_its_reservation() {
        let mut q = queue();
        q.push(Sender::Session(1), "again");
        q.push(Sender::Session(2), "b");
        assert!(q.sent(Sender::Session(1)));
        q.forget(1);
        assert_eq!(q.next(), None, "its frame is still out");
        assert_eq!(q.answer(false), Reply::Answers(Sender::Session(1)));
        assert_eq!(q.next(), Some((Sender::Session(2), "b")));

        assert!(q.sent(Sender::Session(2)));
        assert_eq!(q.answer(true), Reply::Answers(Sender::Session(2)));
        q.forget(2);
        assert_eq!(q.reserved(), None);
        assert!(q.sent(Sender::Session(3)));
    }

    #[test]
    fn remove_takes_one_senders_entries_and_keeps_the_order_of_the_rest() {
        let mut q = queue();
        q.push(Sender::Session(1), "a");
        q.push(Sender::Session(2), "b");
        q.push(Sender::Session(1), "c");
        q.push(Sender::Engine, "d");
        assert_eq!(q.remove(1), ["a", "c"]);
        assert_eq!(q.next(), Some((Sender::Session(2), "b")));
        assert_eq!(q.next(), Some((Sender::Engine, "d")));
    }

    #[test]
    fn reset_drops_the_slot_and_returns_the_line() {
        let mut q = queue();
        q.push(Sender::Session(2), "b");
        assert!(q.sent(Sender::Session(1)));
        assert_eq!(q.reset(conn(2)), [(Sender::Session(2), "b")]);
        assert_eq!(q.conn(), conn(2));
        assert_eq!(q.answer(false), Reply::Nothing);
        assert!(q.sent(Sender::Session(3)));
    }

    #[test]
    fn unreserve_frees_only_a_reservation() {
        let mut q = queue();
        assert!(q.sent(Sender::Session(1)));
        q.unreserve();
        assert!(!q.sent(Sender::Session(2)));
        assert_eq!(q.answer(true), Reply::Answers(Sender::Session(1)));
        q.unreserve();
        assert!(q.sent(Sender::Session(2)));
    }
}
