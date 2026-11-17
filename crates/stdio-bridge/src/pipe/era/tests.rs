use std::sync::OnceLock;

use serde_json::json;

use super::*;

/// Every time in the table is an offset in seconds from one base instant.
fn at(secs: u64) -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    *BASE.get_or_init(Instant::now) + Duration::from_secs(secs)
}

/// Every start state has handed out ids up to here, so allocations read as
/// 101, 102, ...
const NEXT: u64 = 100;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

fn ctx(closed: bool) -> EraCtx {
    ctx_for(Role::Both, closed)
}

fn ctx_for(role: Role, closed: bool) -> EraCtx {
    EraCtx {
        closed,
        probe_timeout: PROBE_TIMEOUT,
        role,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Snap {
    probe: Probe,
    init_rejected: Option<Value>,
    next_id: u64,
}

impl Snap {
    fn run(&self, ev: EraEvent, now: Instant, ctx: &EraCtx) -> (Snap, Vec<EraEffect>) {
        let mut s = self.clone();
        let fx = step(
            &mut EraState {
                probe: &mut s.probe,
                init_rejected: &mut s.init_rejected,
                next_id: &mut s.next_id,
            },
            ev,
            now,
            ctx,
        );
        (s, fx)
    }
}

struct Row {
    name: &'static str,
    start: Snap,
    role: Role,
    closed: bool,
    at: u64,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Snap,
}

struct Step {
    at: u64,
    closed: bool,
    event: EraEvent,
    effects: Vec<EraEffect>,
}

struct Trace {
    name: &'static str,
    start: Snap,
    steps: Vec<Step>,
    end: Snap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StateKind {
    NotSent,
    InFlight,
    InFlightStale,
    SettledModern,
    SettledLegacy,
    /// Silence or a soft error, no background probe out.
    SoftIdle,
    /// Silence or a soft error, a background probe out.
    SoftProbing,
}

const STATE_KINDS: [StateKind; 7] = [
    StateKind::NotSent,
    StateKind::InFlight,
    StateKind::InFlightStale,
    StateKind::SettledModern,
    StateKind::SettledLegacy,
    StateKind::SoftIdle,
    StateKind::SoftProbing,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EventKind {
    ModernRequest,
    Traffic2025,
    /// The id is the in-flight probe's, or one of `late`.
    ResponseToProbe,
    ResponseOther,
    /// The id is the in-flight probe's, or the background probe's.
    DeadlineOfProbe,
    DeadlineOther,
    InitReplyError,
    InitReplyOk,
    InitReplyBoth,
    InitRejectionRelayed,
    Abandoned,
    ModernNotification,
}

const EVENT_KINDS: [EventKind; 12] = [
    EventKind::ModernRequest,
    EventKind::Traffic2025,
    EventKind::ResponseToProbe,
    EventKind::ResponseOther,
    EventKind::DeadlineOfProbe,
    EventKind::DeadlineOther,
    EventKind::InitReplyError,
    EventKind::InitReplyOk,
    EventKind::InitReplyBoth,
    EventKind::InitRejectionRelayed,
    EventKind::Abandoned,
    EventKind::ModernNotification,
];

/// The events whose handling reads the bridge's role.
const ROLE_EVENT_KINDS: [EventKind; 5] = [
    EventKind::ModernRequest,
    EventKind::Traffic2025,
    EventKind::InitRejectionRelayed,
    EventKind::Abandoned,
    EventKind::ModernNotification,
];

/// `close()` drains `pending` under the lock, so a reply to the forwarded
/// `initialize` can no longer be matched to it, and a request can no longer
/// be abandoned: these never arrive closed.
const NEVER_CLOSED: [EventKind; 4] = [
    EventKind::InitReplyError,
    EventKind::InitReplyOk,
    EventKind::InitReplyBoth,
    EventKind::Abandoned,
];

fn state_kind(probe: &Probe) -> StateKind {
    match probe {
        Probe::NotSent => StateKind::NotSent,
        Probe::InFlight { stale: false, .. } => StateKind::InFlight,
        Probe::InFlight { stale: true, .. } => StateKind::InFlightStale,
        Probe::Done {
            verdict: Verdict::Modern { .. },
            ..
        } => StateKind::SettledModern,
        Probe::Done { soft: false, .. } => StateKind::SettledLegacy,
        Probe::Done {
            reprobe: Some(_), ..
        } => StateKind::SoftProbing,
        Probe::Done { reprobe: None, .. } => StateKind::SoftIdle,
    }
}

fn event_kind(probe: &Probe, event: &EraEvent) -> EventKind {
    match event {
        EraEvent::ModernRequest => EventKind::ModernRequest,
        EraEvent::Traffic2025 => EventKind::Traffic2025,
        EraEvent::Response { id, .. } => {
            let ours = match probe {
                Probe::InFlight { id: pid, .. } => pid == id,
                Probe::Done { late, .. } => late.contains(id),
                Probe::NotSent => false,
            };
            if ours {
                EventKind::ResponseToProbe
            } else {
                EventKind::ResponseOther
            }
        }
        EraEvent::ProbeDeadline { id, .. } => {
            let ours = match probe {
                Probe::InFlight { id: pid, .. } => pid == id,
                Probe::Done { reprobe, .. } => *reprobe == Some(*id),
                Probe::NotSent => false,
            };
            if ours {
                EventKind::DeadlineOfProbe
            } else {
                EventKind::DeadlineOther
            }
        }
        EraEvent::InitReply { error, ok } => match (error.is_some(), ok) {
            (true, false) => EventKind::InitReplyError,
            (false, true) => EventKind::InitReplyOk,
            (true, true) => EventKind::InitReplyBoth,
            (false, false) => panic!("the shell never sends a reply with neither"),
        },
        EraEvent::InitRejectionRelayed { .. } => EventKind::InitRejectionRelayed,
        EraEvent::Abandoned { .. } => EventKind::Abandoned,
        EraEvent::ModernNotification => EventKind::ModernNotification,
    }
}

enum Entry {
    Row(Row),
    Trace(Trace),
    /// A cell no sequence of events can reach, and why.
    Impossible {
        role: Role,
        state: StateKind,
        event: EventKind,
        why: &'static str,
    },
}

/// Every (role, state, event, closed) a row or trace runs through.
fn visited(entry: &Entry) -> Vec<(Role, StateKind, EventKind, bool)> {
    match entry {
        Entry::Row(r) => vec![(
            r.role,
            state_kind(&r.start.probe),
            event_kind(&r.start.probe, &r.event),
            r.closed,
        )],
        Entry::Trace(t) => {
            let mut state = t.start.clone();
            let mut cells = Vec::new();
            for st in &t.steps {
                cells.push((
                    Role::Both,
                    state_kind(&state.probe),
                    event_kind(&state.probe, &st.event),
                    st.closed,
                ));
                state = state.run(st.event.clone(), at(st.at), &ctx(st.closed)).0;
            }
            cells
        }
        Entry::Impossible { .. } => Vec::new(),
    }
}

fn name_of(entry: &Entry) -> String {
    match entry {
        Entry::Row(r) => r.name.to_owned(),
        Entry::Trace(t) => t.name.to_owned(),
        Entry::Impossible {
            role, state, event, ..
        } => format!("{role:?} {state:?} x {event:?}"),
    }
}

fn row(
    name: &'static str,
    start: Snap,
    now: u64,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Snap,
) -> Entry {
    Entry::Row(Row {
        name,
        start,
        role: Role::Both,
        closed: false,
        at: now,
        event,
        effects,
        end,
    })
}

fn closed_row(
    name: &'static str,
    start: Snap,
    now: u64,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Snap,
) -> Entry {
    let Entry::Row(r) = row(name, start, now, event, effects, end) else {
        unreachable!()
    };
    Entry::Row(Row { closed: true, ..r })
}

fn go(at: u64, event: EraEvent, effects: Vec<EraEffect>) -> Step {
    Step {
        at,
        closed: false,
        event,
        effects,
    }
}

fn ns() -> Probe {
    Probe::NotSent
}

fn fly(id: u64) -> Probe {
    Probe::InFlight { id, stale: false }
}

fn stale(id: u64) -> Probe {
    Probe::InFlight { id, stale: true }
}

fn modern_v(versions: &[&str]) -> Verdict {
    Verdict::Modern {
        supported: versions.iter().map(|v| (*v).to_owned()).collect(),
    }
}

fn modern(versions: &[&str], now: u64) -> Probe {
    Probe::settled_at(modern_v(versions), at(now))
}

fn explicit(now: u64) -> Probe {
    Probe::settled_at(Verdict::Legacy, at(now))
}

fn soft(soft_answers: u32, late: &[u64], since: u64, reprobe: Option<u64>) -> Probe {
    Probe::Done {
        verdict: Verdict::Legacy,
        soft: true,
        soft_answers,
        late: late.to_vec(),
        since: at(since),
        reprobe,
    }
}

fn snap(probe: Probe, init_rejected: Option<Value>, next_id: u64) -> Snap {
    Snap {
        probe,
        init_rejected,
        next_id,
    }
}

/// A state with no rejection and no ids handed out since the start.
fn s(probe: Probe) -> Snap {
    snap(probe, None, NEXT)
}

fn rej_bare() -> Value {
    json!({"code": -32601, "message": "Method not found"})
}

fn rej_modern() -> Value {
    json!({"code": -32601, "message": "Method not found", "data": {"supported": ["2026-07-28"]}})
}

fn rej_dual() -> Value {
    json!({"code": -32601, "message": "Method not found",
        "data": {"supported": ["2025-06-18", "2026-07-28"]}})
}

fn rej_other() -> Value {
    json!({"code": -32602, "message": "Invalid params"})
}

fn resp(id: u64, reply: ProbeReply) -> EraEvent {
    EraEvent::Response { id, reply }
}

fn reply_modern(versions: &[&str]) -> ProbeReply {
    ProbeReply::Modern {
        supported: versions.iter().map(|v| (*v).to_owned()).collect(),
    }
}

fn publish(id: u64, verdict: Verdict) -> EraEffect {
    EraEffect::Publish { id, verdict }
}

fn note(n: EraNote) -> EraEffect {
    EraEffect::Note(n)
}

const M26: &[&str] = &["2026-07-28"];

fn section_c() -> Vec<Entry> {
    use EraNote::{LateModern, SoftAnswer, Verdict as Said};
    vec![
        row(
            "probe_answered_modern",
            s(fly(100)),
            7,
            resp(100, reply_modern(M26)),
            vec![publish(100, modern_v(M26)), note(Said(modern_v(M26)))],
            s(modern(M26, 7)),
        ),
        row(
            "probe_answered_explicit_legacy",
            s(fly(100)),
            7,
            resp(100, ProbeReply::Explicit),
            vec![publish(100, Verdict::Legacy), note(Said(Verdict::Legacy))],
            s(explicit(7)),
        ),
        row(
            "probe_answered_softly",
            s(fly(100)),
            7,
            resp(100, ProbeReply::Soft),
            vec![publish(100, Verdict::Legacy), note(SoftAnswer)],
            s(soft(1, &[], 7, None)),
        ),
        row(
            "probe_answered_modern_with_no_versions",
            s(fly(100)),
            7,
            resp(100, reply_modern(&[])),
            vec![publish(100, modern_v(&[])), note(Said(modern_v(&[])))],
            s(modern(&[], 7)),
        ),
        row(
            "stale_probe_answered_modern_is_published_not_kept",
            s(stale(100)),
            7,
            resp(100, reply_modern(M26)),
            vec![publish(100, modern_v(M26)), note(Said(modern_v(M26)))],
            s(ns()),
        ),
        row(
            "stale_probe_answered_explicit_is_published_not_kept",
            s(stale(100)),
            7,
            resp(100, ProbeReply::Explicit),
            vec![publish(100, Verdict::Legacy), note(Said(Verdict::Legacy))],
            s(ns()),
        ),
        row(
            "stale_probe_answered_softly_is_published_not_kept",
            s(stale(100)),
            7,
            resp(100, ProbeReply::Soft),
            vec![publish(100, Verdict::Legacy), note(SoftAnswer)],
            s(ns()),
        ),
        row(
            "other_id_while_in_flight_is_not_a_probe",
            s(fly(100)),
            7,
            resp(99, reply_modern(M26)),
            vec![EraEffect::NotAProbe],
            s(fly(100)),
        ),
        row(
            "other_id_while_stale_is_not_a_probe",
            s(stale(100)),
            7,
            resp(99, reply_modern(M26)),
            vec![EraEffect::NotAProbe],
            s(stale(100)),
        ),
        row(
            "any_id_with_nothing_sent_is_not_a_probe",
            s(ns()),
            7,
            resp(100, reply_modern(M26)),
            vec![EraEffect::NotAProbe],
            s(ns()),
        ),
        row(
            "any_id_after_settled_modern_is_not_a_probe",
            s(modern(M26, 1)),
            7,
            resp(100, ProbeReply::Explicit),
            vec![EraEffect::NotAProbe],
            s(modern(M26, 1)),
        ),
        row(
            "any_id_after_settled_legacy_is_not_a_probe",
            s(explicit(1)),
            7,
            resp(100, reply_modern(M26)),
            vec![EraEffect::NotAProbe],
            s(explicit(1)),
        ),
        row(
            "late_modern_upgrades_once",
            s(soft(0, &[100], 0, None)),
            20,
            resp(100, reply_modern(M26)),
            vec![note(LateModern)],
            s(modern(M26, 20)),
        ),
        row(
            "late_explicit_settles_legacy",
            s(soft(0, &[100], 0, None)),
            20,
            resp(100, ProbeReply::Explicit),
            vec![],
            s(explicit(20)),
        ),
        row(
            "late_soft_spends_only_its_id",
            s(soft(0, &[99, 100], 0, None)),
            20,
            resp(100, ProbeReply::Soft),
            vec![],
            s(soft(1, &[99], 20, None)),
        ),
        row(
            "id_not_in_late_is_not_a_probe",
            s(soft(0, &[99, 100], 0, None)),
            20,
            resp(98, ProbeReply::Soft),
            vec![EraEffect::NotAProbe],
            s(soft(0, &[99, 100], 0, None)),
        ),
        row(
            "id_not_in_late_during_a_background_probe_is_not_a_probe",
            s(soft(0, &[99, 100], 0, Some(100))),
            20,
            resp(98, ProbeReply::Soft),
            vec![EraEffect::NotAProbe],
            s(soft(0, &[99, 100], 0, Some(100))),
        ),
        row(
            "soft_answer_to_the_background_probe_frees_it",
            s(soft(0, &[99, 100], 0, Some(100))),
            20,
            resp(100, ProbeReply::Soft),
            vec![],
            s(soft(1, &[99], 20, None)),
        ),
        row(
            "soft_answer_to_an_older_id_keeps_the_background_probe",
            s(soft(0, &[99, 100], 0, Some(100))),
            20,
            resp(99, ProbeReply::Soft),
            vec![],
            s(soft(1, &[100], 20, Some(100))),
        ),
        row(
            "modern_answer_to_the_background_probe_upgrades",
            s(soft(0, &[99, 100], 0, Some(100))),
            20,
            resp(100, reply_modern(M26)),
            vec![note(LateModern)],
            s(modern(M26, 20)),
        ),
        row(
            "explicit_answer_to_an_older_id_drops_the_background_probe",
            s(soft(0, &[99, 100], 0, Some(100))),
            20,
            resp(99, ProbeReply::Explicit),
            vec![],
            s(explicit(20)),
        ),
        row(
            "soft_answer_count_saturates",
            s(soft(u32::MAX, &[100], 0, None)),
            20,
            resp(100, ProbeReply::Soft),
            vec![],
            s(soft(u32::MAX, &[], 20, None)),
        ),
        closed_row(
            "closed_bridge_still_takes_a_probe_answer",
            s(fly(100)),
            7,
            resp(100, reply_modern(M26)),
            vec![publish(100, modern_v(M26)), note(Said(modern_v(M26)))],
            s(modern(M26, 7)),
        ),
        closed_row(
            "closed_bridge_still_does_not_take_other_ids_for_probes",
            s(fly(100)),
            7,
            resp(99, reply_modern(M26)),
            vec![EraEffect::NotAProbe],
            s(fly(100)),
        ),
    ]
}

fn deadline(id: u64, sent: bool) -> EraEvent {
    EraEvent::ProbeDeadline { id, sent }
}

fn timeout_fx(id: u64) -> Vec<EraEffect> {
    vec![
        publish(id, Verdict::Legacy),
        note(EraNote::Timeout {
            after: PROBE_TIMEOUT,
        }),
    ]
}

fn section_d() -> Vec<Entry> {
    vec![
        row(
            "first_probe_silent_is_soft_legacy",
            s(fly(100)),
            15,
            deadline(100, true),
            timeout_fx(100),
            s(soft(0, &[100], 15, None)),
        ),
        row(
            "first_probe_never_written_resets",
            s(fly(100)),
            15,
            deadline(100, false),
            timeout_fx(100),
            s(ns()),
        ),
        row(
            "stale_probe_silent_resets",
            s(stale(100)),
            15,
            deadline(100, true),
            timeout_fx(100),
            s(ns()),
        ),
        row(
            "stale_probe_never_written_resets",
            s(stale(100)),
            15,
            deadline(100, false),
            timeout_fx(100),
            s(ns()),
        ),
        row(
            "other_id_while_in_flight_changes_nothing",
            s(fly(100)),
            15,
            deadline(99, true),
            vec![],
            s(fly(100)),
        ),
        row(
            "other_id_while_stale_changes_nothing",
            s(stale(100)),
            15,
            deadline(99, true),
            vec![],
            s(stale(100)),
        ),
        row(
            "old_timer_with_nothing_sent_changes_nothing",
            s(ns()),
            15,
            deadline(100, true),
            vec![],
            s(ns()),
        ),
        row(
            "old_timer_after_settled_modern_changes_nothing",
            s(modern(M26, 1)),
            15,
            deadline(100, true),
            vec![],
            s(modern(M26, 1)),
        ),
        row(
            "old_timer_after_settled_legacy_changes_nothing",
            s(explicit(1)),
            15,
            deadline(100, true),
            vec![],
            s(explicit(1)),
        ),
        row(
            "first_probes_own_timer_after_a_soft_answer_changes_nothing",
            s(soft(1, &[], 5, None)),
            15,
            deadline(100, true),
            vec![],
            s(soft(1, &[], 5, None)),
        ),
        row(
            "background_probe_silent_restarts_the_interval_and_ends_the_run",
            s(soft(2, &[99, 100], 0, Some(100))),
            30,
            deadline(100, true),
            vec![],
            s(soft(0, &[99, 100], 30, None)),
        ),
        row(
            "background_probe_never_written_is_forgotten",
            s(soft(2, &[99, 100], 0, Some(100))),
            30,
            deadline(100, false),
            vec![],
            s(soft(2, &[99], 0, None)),
        ),
        row(
            "other_timer_during_background_probe_changes_nothing",
            s(soft(2, &[99, 100], 0, Some(100))),
            30,
            deadline(99, true),
            vec![],
            s(soft(2, &[99, 100], 0, Some(100))),
        ),
        closed_row(
            "closed_first_probe_timer_does_nothing",
            s(fly(100)),
            15,
            deadline(100, true),
            vec![],
            s(fly(100)),
        ),
        closed_row(
            "closed_old_timer_does_nothing",
            s(soft(0, &[100], 0, None)),
            30,
            deadline(100, true),
            vec![],
            s(soft(0, &[100], 0, None)),
        ),
        closed_row(
            "closed_background_probe_timer_does_nothing",
            s(soft(2, &[99, 100], 0, Some(100))),
            30,
            deadline(100, true),
            vec![],
            s(soft(2, &[99, 100], 0, Some(100))),
        ),
    ]
}

fn send(id: u64) -> EraEffect {
    EraEffect::SendProbe { id }
}

fn section_a() -> Vec<Entry> {
    use EraEffect::{Answer, Unavailable, Wait};
    use EraEvent::ModernRequest;
    let dual = &["2025-06-18", "2026-07-28"];
    vec![
        row(
            "not_sent_starts_the_probe_and_waits",
            s(ns()),
            0,
            ModernRequest,
            vec![Wait { id: 101 }, send(101)],
            snap(fly(101), None, 101),
        ),
        row(
            "in_flight_joins_the_probe",
            s(fly(100)),
            0,
            ModernRequest,
            vec![Wait { id: 100 }],
            s(fly(100)),
        ),
        row(
            "stale_in_flight_is_joined_not_reprobed",
            s(stale(100)),
            0,
            ModernRequest,
            vec![Wait { id: 100 }],
            s(stale(100)),
        ),
        row(
            "settled_modern_answers_from_cache",
            s(modern(dual, 0)),
            5,
            ModernRequest,
            vec![Answer(modern_v(dual))],
            s(modern(dual, 0)),
        ),
        row(
            "settled_legacy_answers_from_cache_and_never_probes",
            s(explicit(0)),
            86_400,
            ModernRequest,
            vec![Answer(Verdict::Legacy)],
            s(explicit(0)),
        ),
        row(
            "silence_not_yet_due",
            s(soft(0, &[100], 0, None)),
            14,
            ModernRequest,
            vec![Answer(Verdict::Legacy)],
            s(soft(0, &[100], 0, None)),
        ),
        row(
            "silence_due_exactly_at_base",
            s(soft(0, &[100], 0, None)),
            15,
            ModernRequest,
            vec![Answer(Verdict::Legacy), send(101)],
            snap(soft(0, &[100, 101], 0, Some(101)), None, 101),
        ),
        row(
            "one_soft_answer_due_at_base",
            s(soft(1, &[], 0, None)),
            15,
            ModernRequest,
            vec![Answer(Verdict::Legacy), send(101)],
            snap(soft(1, &[101], 0, Some(101)), None, 101),
        ),
        row(
            "three_soft_answers_not_due_before_four_bases",
            s(soft(3, &[], 0, None)),
            59,
            ModernRequest,
            vec![Answer(Verdict::Legacy)],
            s(soft(3, &[], 0, None)),
        ),
        row(
            "three_soft_answers_due_at_four_bases",
            s(soft(3, &[], 0, None)),
            60,
            ModernRequest,
            vec![Answer(Verdict::Legacy), send(101)],
            snap(soft(3, &[101], 0, Some(101)), None, 101),
        ),
        row(
            "many_soft_answers_capped_at_600_s",
            s(soft(30, &[], 0, None)),
            600,
            ModernRequest,
            vec![Answer(Verdict::Legacy), send(101)],
            snap(soft(30, &[101], 0, Some(101)), None, 101),
        ),
        row(
            "many_soft_answers_not_due_before_600_s",
            s(soft(30, &[], 0, None)),
            599,
            ModernRequest,
            vec![Answer(Verdict::Legacy)],
            s(soft(30, &[], 0, None)),
        ),
        row(
            "full_late_list_drops_the_oldest",
            s(soft(0, &[96, 97, 98, 99], 0, None)),
            15,
            ModernRequest,
            vec![Answer(Verdict::Legacy), send(101)],
            snap(soft(0, &[97, 98, 99, 101], 0, Some(101)), None, 101),
        ),
        row(
            "background_probe_in_flight_is_not_repeated",
            s(soft(0, &[99, 100], 0, Some(100))),
            86_400,
            ModernRequest,
            vec![Answer(Verdict::Legacy)],
            s(soft(0, &[99, 100], 0, Some(100))),
        ),
        row(
            "clock_before_since_is_not_due",
            s(soft(0, &[100], 10, None)),
            5,
            ModernRequest,
            vec![Answer(Verdict::Legacy)],
            s(soft(0, &[100], 10, None)),
        ),
        closed_row(
            "closed_not_sent_is_unavailable_and_allocates_nothing",
            s(ns()),
            0,
            ModernRequest,
            vec![Unavailable],
            s(ns()),
        ),
        closed_row(
            "closed_due_soft_is_unavailable_and_does_not_probe",
            s(soft(0, &[100], 0, None)),
            15,
            ModernRequest,
            vec![Unavailable],
            s(soft(0, &[100], 0, None)),
        ),
    ]
}

fn rejected(error: Value) -> EraEvent {
    EraEvent::InitReply {
        error: Some(error),
        ok: false,
    }
}

fn accepted() -> EraEvent {
    EraEvent::InitReply {
        error: None,
        ok: true,
    }
}

fn error_and_result(error: Value) -> EraEvent {
    EraEvent::InitReply {
        error: Some(error),
        ok: true,
    }
}

fn section_e() -> Vec<Entry> {
    let remembered = Some(rej_bare());
    vec![
        row(
            "rejection_with_nothing_sent_is_remembered",
            s(ns()),
            9,
            rejected(rej_bare()),
            vec![],
            snap(ns(), Some(rej_bare()), NEXT),
        ),
        row(
            "rejection_naming_2026_with_nothing_sent_leaves_the_probe",
            s(ns()),
            9,
            rejected(rej_modern()),
            vec![],
            snap(ns(), Some(rej_modern()), NEXT),
        ),
        row(
            "rejection_naming_2026_during_probe_leaves_it",
            s(fly(100)),
            9,
            rejected(rej_modern()),
            vec![],
            snap(fly(100), Some(rej_modern()), NEXT),
        ),
        row(
            "rejection_after_settled_modern_is_remembered",
            s(modern(M26, 1)),
            9,
            rejected(rej_bare()),
            vec![],
            snap(modern(M26, 1), Some(rej_bare()), NEXT),
        ),
        row(
            "rejection_naming_2026_never_overrides_explicit_legacy",
            s(explicit(1)),
            9,
            rejected(rej_modern()),
            vec![],
            snap(explicit(1), Some(rej_modern()), NEXT),
        ),
        row(
            "rejection_naming_2026_settles_a_soft_verdict",
            s(soft(0, &[100], 0, None)),
            9,
            rejected(rej_modern()),
            vec![],
            snap(modern(M26, 9), Some(rej_modern()), NEXT),
        ),
        row(
            "bare_rejection_keeps_a_soft_verdict_soft",
            s(soft(0, &[100], 0, None)),
            9,
            rejected(rej_bare()),
            vec![],
            snap(soft(0, &[100], 0, None), Some(rej_bare()), NEXT),
        ),
        row(
            "rejection_naming_both_eras_keeps_a_soft_verdict_soft",
            s(soft(0, &[100], 0, None)),
            9,
            rejected(rej_dual()),
            vec![],
            snap(soft(0, &[100], 0, None), Some(rej_dual()), NEXT),
        ),
        row(
            "rejection_naming_2026_settles_during_a_background_probe",
            s(soft(0, &[99, 100], 0, Some(100))),
            9,
            rejected(rej_modern()),
            vec![],
            snap(modern(M26, 9), Some(rej_modern()), NEXT),
        ),
        row(
            "a_new_rejection_replaces_the_old_one",
            snap(ns(), remembered.clone(), NEXT),
            9,
            rejected(rej_other()),
            vec![],
            snap(ns(), Some(rej_other()), NEXT),
        ),
        row(
            "success_with_nothing_sent_clears_the_rejection",
            snap(ns(), remembered.clone(), NEXT),
            9,
            accepted(),
            vec![],
            s(ns()),
        ),
        row(
            "success_during_the_probe_marks_it_stale",
            snap(fly(100), remembered.clone(), NEXT),
            9,
            accepted(),
            vec![],
            s(stale(100)),
        ),
        row(
            "success_forgets_a_modern_verdict",
            snap(modern(M26, 1), remembered.clone(), NEXT),
            9,
            accepted(),
            vec![],
            s(ns()),
        ),
        row(
            "success_keeps_an_explicit_legacy_verdict",
            snap(explicit(1), remembered.clone(), NEXT),
            9,
            accepted(),
            vec![],
            s(explicit(1)),
        ),
        row(
            "success_forgets_a_soft_verdict",
            snap(soft(0, &[100], 0, None), remembered.clone(), NEXT),
            9,
            accepted(),
            vec![],
            s(ns()),
        ),
        row(
            "success_forgets_a_soft_verdict_with_a_background_probe",
            snap(soft(0, &[99, 100], 0, Some(100)), remembered.clone(), NEXT),
            9,
            accepted(),
            vec![],
            s(ns()),
        ),
        row(
            "reply_with_both_error_and_result_ends_as_success",
            s(soft(0, &[100], 0, None)),
            9,
            error_and_result(rej_modern()),
            vec![],
            s(ns()),
        ),
        row(
            "reply_with_both_during_probe_is_stale_and_clear",
            s(fly(100)),
            9,
            error_and_result(rej_modern()),
            vec![],
            s(stale(100)),
        ),
        row(
            "reply_with_both_with_nothing_sent_is_clear",
            s(ns()),
            9,
            error_and_result(rej_bare()),
            vec![],
            s(ns()),
        ),
        row(
            "reply_with_both_forgets_a_modern_verdict",
            s(modern(M26, 1)),
            9,
            error_and_result(rej_bare()),
            vec![],
            s(ns()),
        ),
        row(
            "reply_with_both_keeps_an_explicit_legacy_verdict",
            s(explicit(1)),
            9,
            error_and_result(rej_modern()),
            vec![],
            s(explicit(1)),
        ),
        row(
            "reply_with_both_forgets_a_soft_verdict_with_a_background_probe",
            s(soft(0, &[99, 100], 0, Some(100))),
            9,
            error_and_result(rej_bare()),
            vec![],
            s(ns()),
        ),
    ]
}

fn relayed(error: Value) -> EraEvent {
    EraEvent::InitRejectionRelayed { error }
}

/// The state `InitReply` leaves behind for a rejection, ready to be relayed.
fn after_rejection(probe: Probe, error: Value) -> Snap {
    snap(probe, Some(error), NEXT)
}

fn section_f() -> Vec<Entry> {
    let float = || json!({"code": -32601.0, "message": "Method not found"});
    let no_versions = || json!({"code": -32022, "message": "Unsupported version"});
    vec![
        row(
            "bare_rejection_with_nothing_sent_probes",
            after_rejection(ns(), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![send(101)],
            snap(fly(101), Some(rej_bare()), 101),
        ),
        row(
            "float_minus_32601_probes",
            after_rejection(ns(), float()),
            0,
            relayed(float()),
            vec![send(101)],
            snap(fly(101), Some(float()), 101),
        ),
        row(
            "minus_32022_without_versions_probes",
            after_rejection(ns(), no_versions()),
            0,
            relayed(no_versions()),
            vec![send(101)],
            snap(fly(101), Some(no_versions()), 101),
        ),
        row(
            "rejection_naming_versions_does_not_probe",
            after_rejection(ns(), rej_modern()),
            0,
            relayed(rej_modern()),
            vec![],
            after_rejection(ns(), rej_modern()),
        ),
        row(
            "rejection_naming_both_eras_does_not_probe",
            after_rejection(ns(), rej_dual()),
            0,
            relayed(rej_dual()),
            vec![],
            after_rejection(ns(), rej_dual()),
        ),
        row(
            "non_modern_rejection_never_probes",
            after_rejection(ns(), rej_other()),
            0,
            relayed(rej_other()),
            vec![],
            after_rejection(ns(), rej_other()),
        ),
        row(
            "probe_in_flight_is_not_doubled",
            after_rejection(fly(100), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![],
            after_rejection(fly(100), rej_bare()),
        ),
        row(
            "stale_probe_is_not_doubled",
            s(stale(100)),
            0,
            relayed(rej_bare()),
            vec![],
            s(stale(100)),
        ),
        row(
            "known_modern_only_does_not_probe",
            after_rejection(modern(M26, 0), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![],
            after_rejection(modern(M26, 0), rej_bare()),
        ),
        row(
            "settled_modern_without_versions_does_not_probe",
            after_rejection(modern(&[], 0), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![],
            after_rejection(modern(&[], 0), rej_bare()),
        ),
        row(
            "explicit_legacy_does_not_probe",
            after_rejection(explicit(0), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![],
            after_rejection(explicit(0), rej_bare()),
        ),
        row(
            "silence_is_asked_again_at_once",
            after_rejection(soft(0, &[100], 0, None), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![send(101)],
            snap(soft(0, &[100, 101], 0, Some(101)), Some(rej_bare()), 101),
        ),
        row(
            "after_a_soft_answer_it_waits_for_the_interval",
            after_rejection(soft(1, &[], 0, None), rej_bare()),
            1,
            relayed(rej_bare()),
            vec![],
            after_rejection(soft(1, &[], 0, None), rej_bare()),
        ),
        row(
            "after_a_soft_answer_it_asks_at_the_interval",
            after_rejection(soft(1, &[], 0, None), rej_bare()),
            15,
            relayed(rej_bare()),
            vec![send(101)],
            snap(soft(1, &[101], 0, Some(101)), Some(rej_bare()), 101),
        ),
        row(
            "after_three_soft_answers_it_waits_four_bases",
            after_rejection(soft(3, &[], 0, None), rej_bare()),
            59,
            relayed(rej_bare()),
            vec![],
            after_rejection(soft(3, &[], 0, None), rej_bare()),
        ),
        row(
            "after_three_soft_answers_it_asks_at_four_bases",
            after_rejection(soft(3, &[], 0, None), rej_bare()),
            60,
            relayed(rej_bare()),
            vec![send(101)],
            snap(soft(3, &[101], 0, Some(101)), Some(rej_bare()), 101),
        ),
        row(
            "background_probe_in_flight_is_not_doubled",
            after_rejection(soft(0, &[99, 100], 0, Some(100)), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![],
            after_rejection(soft(0, &[99, 100], 0, Some(100)), rej_bare()),
        ),
        row(
            "full_late_list_drops_the_oldest_for_a_rejection",
            after_rejection(soft(0, &[96, 97, 98, 99], 0, None), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![send(101)],
            snap(
                soft(0, &[97, 98, 99, 101], 0, Some(101)),
                Some(rej_bare()),
                101,
            ),
        ),
        closed_row(
            "closed_with_nothing_sent_does_not_probe",
            after_rejection(ns(), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![],
            after_rejection(ns(), rej_bare()),
        ),
        closed_row(
            "closed_soft_does_not_probe",
            after_rejection(soft(0, &[100], 0, None), rej_bare()),
            0,
            relayed(rej_bare()),
            vec![],
            after_rejection(soft(0, &[100], 0, None), rej_bare()),
        ),
    ]
}

fn refuse(versions: &[&str]) -> Vec<EraEffect> {
    vec![EraEffect::RefuseModernOnly {
        supported: versions.iter().map(|v| (*v).to_owned()).collect(),
    }]
}

/// What a `Role::Modern` bridge refuses with: `None` names no version.
fn refuse_role(versions: Option<&[&str]>) -> Vec<EraEffect> {
    vec![EraEffect::RefuseModernRole {
        supported: versions.map(|v| v.iter().map(|v| (*v).to_owned()).collect()),
    }]
}

/// 2025 traffic against `probe` and the child's last rejection: the state
/// never changes.
fn gate(
    name: &'static str,
    probe: Probe,
    rejection: Option<Value>,
    effects: Vec<EraEffect>,
) -> Entry {
    let state = snap(probe, rejection, NEXT);
    row(
        name,
        state.clone(),
        3,
        EraEvent::Traffic2025,
        effects,
        state,
    )
}

fn section_b() -> Vec<Entry> {
    let dual = &["2025-06-18", "2026-07-28"];
    let named = |versions: Value| json!({"code": -32601, "data": {"supported": versions}});
    let mut entries = vec![
        gate("no_rejection_no_probe_passes", ns(), None, vec![]),
        gate(
            "bare_rejection_no_probe_passes",
            ns(),
            Some(rej_bare()),
            vec![],
        ),
        gate(
            "bare_rejection_probe_found_only_2026_refuses",
            modern(M26, 1),
            Some(rej_bare()),
            refuse(M26),
        ),
        gate(
            "bare_rejection_probe_found_no_versions_passes",
            modern(&[], 1),
            Some(rej_bare()),
            vec![],
        ),
        gate(
            "bare_rejection_dual_probe_passes",
            modern(dual, 1),
            Some(rej_bare()),
            vec![],
        ),
        gate(
            "rejection_naming_2026_with_no_probe_refuses",
            ns(),
            Some(rej_modern()),
            refuse(M26),
        ),
        gate(
            "rejection_naming_2026_during_probe_refuses",
            fly(100),
            Some(rej_modern()),
            refuse(M26),
        ),
        gate(
            "rejection_naming_2026_over_a_soft_verdict_refuses",
            soft(0, &[100], 0, None),
            Some(rej_modern()),
            refuse(M26),
        ),
        gate(
            "rejection_naming_2026_never_beats_explicit_legacy",
            explicit(1),
            Some(rej_modern()),
            vec![],
        ),
        gate(
            "rejection_naming_2026_never_beats_a_probe_listing_2025",
            modern(&["2025-06-18"], 1),
            Some(rej_modern()),
            vec![],
        ),
        gate(
            "rejection_naming_both_eras_passes",
            ns(),
            Some(rej_dual()),
            vec![],
        ),
        gate(
            "rejection_with_a_non_string_version_passes",
            ns(),
            Some(named(json!(["2026-07-28", 5]))),
            vec![],
        ),
        gate(
            "rejection_with_an_empty_list_passes",
            ns(),
            Some(named(json!([]))),
            vec![],
        ),
        gate(
            "non_modern_rejection_passes_even_if_the_probe_found_2026",
            modern(M26, 1),
            Some(rej_other()),
            vec![],
        ),
        gate(
            "float_minus_32601_counts",
            modern(M26, 1),
            Some(json!({"code": -32601.0})),
            refuse(M26),
        ),
        gate(
            "minus_32022_without_data_counts",
            modern(M26, 1),
            Some(json!({"code": -32022})),
            refuse(M26),
        ),
        gate("stale_probe_after_success_passes", stale(100), None, vec![]),
        gate(
            "modern_only_from_adopted_evidence_refuses",
            modern(M26, 1),
            Some(rej_modern()),
            refuse(M26),
        ),
        gate(
            "rejection_naming_2026_during_a_background_probe_refuses",
            soft(0, &[99, 100], 0, Some(100)),
            Some(rej_modern()),
            refuse(M26),
        ),
    ];
    let start = snap(ns(), Some(rej_modern()), NEXT);
    entries.push(closed_row(
        "closed_does_not_change_the_gate",
        start.clone(),
        3,
        EraEvent::Traffic2025,
        refuse(M26),
        start,
    ));
    entries
}

fn trace(name: &'static str, start: Snap, steps: Vec<Step>, end: Snap) -> Entry {
    Entry::Trace(Trace {
        name,
        start,
        steps,
        end,
    })
}

fn section_traces() -> Vec<Entry> {
    use EraEffect::{Answer, Wait};
    use EraEvent::{ModernRequest, Traffic2025};
    let dual = &["2025-06-18", "2026-07-28"];
    let said = |v: Verdict| note(EraNote::Verdict(v));

    // Pinned as the code behaves today: once the probe is settled Modern with
    // no pre-2026 version, a rejection that says "modern only" is never
    // checked against the child again.
    let hole_a = trace(
        "hole_a_modern_only_from_a_rejection_is_never_rechecked",
        s(soft(0, &[100], 0, None)),
        vec![
            go(1, rejected(rej_modern()), vec![]),
            go(1, relayed(rej_modern()), vec![]),
            go(2, Traffic2025, refuse(M26)),
            go(3_600, ModernRequest, vec![Answer(modern_v(M26))]),
            go(86_400, ModernRequest, vec![Answer(modern_v(M26))]),
            go(86_401, Traffic2025, refuse(M26)),
        ],
        snap(modern(M26, 1), Some(rej_modern()), NEXT),
    );

    // The same evidence while nothing is settled can still be overturned.
    let hole_a_unsettled = trace(
        "modern_only_with_no_probe_yet_is_rechecked_by_the_first_2026_request",
        s(ns()),
        vec![
            go(1, rejected(rej_modern()), vec![]),
            go(2, Traffic2025, refuse(M26)),
            go(3, ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(
                4,
                resp(101, reply_modern(dual)),
                vec![publish(101, modern_v(dual)), said(modern_v(dual))],
            ),
            go(5, Traffic2025, vec![]),
        ],
        snap(modern(dual, 4), Some(rej_modern()), 101),
    );

    let hole_b = trace(
        "hole_b_a_2026_request_after_initialize_joins_the_stale_probe",
        s(ns()),
        vec![
            go(0, ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(1, accepted(), vec![]),
            go(2, ModernRequest, vec![Wait { id: 101 }]),
            go(
                3,
                resp(101, ProbeReply::Explicit),
                vec![publish(101, Verdict::Legacy), said(Verdict::Legacy)],
            ),
        ],
        snap(ns(), None, 101),
    );

    // Rejected `initialize` calls against a child that never answers the
    // probe: one probe per timeout, no backoff, the oldest id dropped once
    // four are outstanding.
    let mut steps = Vec::new();
    for cycle in 0..5u64 {
        let (t, id) = (16 * cycle, 101 + cycle);
        steps.push(go(t, rejected(rej_bare()), vec![]));
        steps.push(go(t, relayed(rej_bare()), vec![send(id)]));
        steps.push(go(t + 1, relayed(rej_bare()), vec![]));
        let fx = if cycle == 0 { timeout_fx(id) } else { vec![] };
        steps.push(go(t + 15, deadline(id, true), fx));
    }
    let silent_child = trace(
        "rejected_initialize_against_a_silent_child_probes_once_per_timeout_with_no_backoff",
        s(ns()),
        steps,
        snap(
            soft(0, &[102, 103, 104, 105], 79, None),
            Some(rej_bare()),
            105,
        ),
    );

    // Mirrors `a_child_answering_every_probe_softly_is_probed_ever_less_often`.
    let mut steps = Vec::new();
    let mut id = 100;
    for t in (5..=105).step_by(5) {
        if [15, 45, 105].contains(&t) {
            id += 1;
            steps.push(go(
                t,
                ModernRequest,
                vec![Answer(Verdict::Legacy), send(id)],
            ));
            steps.push(go(t, resp(id, ProbeReply::Soft), vec![]));
        } else {
            steps.push(go(t, ModernRequest, vec![Answer(Verdict::Legacy)]));
        }
    }
    let backoff = trace(
        "soft_answers_back_off_15_45_105",
        s(soft(1, &[], 0, None)),
        steps,
        snap(soft(4, &[], 105, None), None, 103),
    );

    let late_modern = trace(
        "silent_first_probe_then_late_modern_answer_upgrades",
        s(ns()),
        vec![
            go(0, ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(15, deadline(101, true), timeout_fx(101)),
            go(30, ModernRequest, vec![Answer(Verdict::Legacy), send(102)]),
            go(
                31,
                resp(101, reply_modern(M26)),
                vec![note(EraNote::LateModern)],
            ),
            go(45, deadline(102, true), vec![]),
        ],
        snap(modern(M26, 31), None, 102),
    );

    vec![
        hole_a,
        hole_a_unsettled,
        hole_b,
        silent_child,
        backoff,
        late_modern,
    ]
}

fn section_impossible() -> Vec<Entry> {
    use EventKind::*;
    use StateKind::*;
    let cells = [
        (ResponseToProbe, NotSent, "no current probe id"),
        (
            ResponseToProbe,
            SettledModern,
            "`late` is empty once settled, and there is no probe id to answer",
        ),
        (
            ResponseToProbe,
            SettledLegacy,
            "`late` is empty once settled, and there is no probe id to answer",
        ),
        (DeadlineOfProbe, NotSent, "no probe in flight"),
        (
            DeadlineOfProbe,
            SettledModern,
            "settling drops `reprobe`; an old timer is DeadlineOther",
        ),
        (
            DeadlineOfProbe,
            SettledLegacy,
            "settling drops `reprobe`; an old timer is DeadlineOther",
        ),
        (
            DeadlineOfProbe,
            SoftIdle,
            "`reprobe` is None; an old timer is DeadlineOther",
        ),
        (
            InitReplyError,
            InFlightStale,
            "`stale` is set only by a successful `initialize`, `Init::Done` is permanent, so none is forwarded again",
        ),
        (
            InitReplyOk,
            InFlightStale,
            "`stale` is set only by a successful `initialize`, `Init::Done` is permanent, so none is forwarded again",
        ),
        (
            InitReplyBoth,
            InFlightStale,
            "`stale` is set only by a successful `initialize`, `Init::Done` is permanent, so none is forwarded again",
        ),
    ];
    cells
        .into_iter()
        .map(|(event, state, why)| Entry::Impossible {
            role: Role::Both,
            state,
            event,
            why,
        })
        .collect()
}

fn in_role(role: Role, entry: Entry) -> Entry {
    let Entry::Row(r) = entry else { unreachable!() };
    Entry::Row(Row { role, ..r })
}

/// One probe state of each kind, named.
fn state_samples() -> [(&'static str, Probe); 7] {
    [
        ("not_sent", ns()),
        ("in_flight", fly(100)),
        ("in_flight_stale", stale(100)),
        ("settled_modern", modern(M26, 1)),
        ("settled_legacy", explicit(1)),
        ("soft_idle", soft(1, &[], 1, None)),
        ("soft_probing", soft(1, &[101], 1, Some(101))),
    ]
}

fn named(prefix: &str, state: &str) -> &'static str {
    Box::leak(format!("{prefix}_{state}").into_boxed_str())
}

/// A row for `event` in every probe state, which it never changes.
fn in_every_state(
    prefix: &str,
    role: Role,
    event: EraEvent,
    effects: Vec<EraEffect>,
) -> Vec<Entry> {
    state_samples()
        .into_iter()
        .map(|(state, probe)| {
            let start = s(probe);
            in_role(
                role,
                row(
                    named(prefix, state),
                    start.clone(),
                    3,
                    event.clone(),
                    effects.clone(),
                    start,
                ),
            )
        })
        .collect()
}

fn section_roles() -> Vec<Entry> {
    use EraEffect::{Answer, Cancel, Discard, Forward};
    use Role::{Both, Legacy, Modern};
    let abandoned = |discover| EraEvent::Abandoned { discover };
    let mut entries = Vec::new();

    // A 2025-only process is never probed: the 2026 request is refused at once.
    entries.extend(in_every_state(
        "legacy_role_refuses_a_2026_request",
        Legacy,
        EraEvent::ModernRequest,
        vec![Answer(Verdict::Legacy)],
    ));
    let start = s(ns());
    entries.push(in_role(
        Legacy,
        closed_row(
            "legacy_role_closed_is_unavailable",
            start.clone(),
            3,
            EraEvent::ModernRequest,
            vec![EraEffect::Unavailable],
            start,
        ),
    ));
    // A rejection of `initialize` that looks modern asks the shared child;
    // a 2025-only process is not asked.
    entries.extend(
        state_samples()
            .into_iter()
            .map(|(state, probe)| {
                let start = after_rejection(probe, rej_bare());
                in_role(
                    Legacy,
                    row(
                        named("legacy_role_never_probes_after_a_rejection", state),
                        start.clone(),
                        3,
                        relayed(rej_bare()),
                        vec![],
                        start,
                    ),
                )
            })
            .collect::<Vec<_>>(),
    );
    // A 2026 process probes first and keeps its verdict as the shared one
    // does, background re-probe included.
    let modern_request = |name, start: Snap, now, effects, end| {
        in_role(
            Modern,
            row(name, start, now, EraEvent::ModernRequest, effects, end),
        )
    };
    entries.extend([
        modern_request(
            "modern_role_probes_first",
            s(ns()),
            0,
            vec![EraEffect::Wait { id: 101 }, send(101)],
            snap(fly(101), None, 101),
        ),
        modern_request(
            "modern_role_joins_the_probe",
            s(fly(100)),
            3,
            vec![EraEffect::Wait { id: 100 }],
            s(fly(100)),
        ),
        modern_request(
            "modern_role_joins_a_stale_probe",
            s(stale(100)),
            3,
            vec![EraEffect::Wait { id: 100 }],
            s(stale(100)),
        ),
        modern_request(
            "modern_role_answers_a_settled_modern_from_cache",
            s(modern(M26, 1)),
            3,
            vec![Answer(modern_v(M26))],
            s(modern(M26, 1)),
        ),
        modern_request(
            "modern_role_answers_a_settled_legacy_from_cache",
            s(explicit(1)),
            3,
            vec![Answer(Verdict::Legacy)],
            s(explicit(1)),
        ),
        modern_request(
            "modern_role_answers_a_soft_verdict_not_yet_due",
            s(soft(1, &[], 1, None)),
            3,
            vec![Answer(Verdict::Legacy)],
            s(soft(1, &[], 1, None)),
        ),
        modern_request(
            "modern_role_answers_a_soft_verdict_and_reprobes_in_the_background",
            s(soft(0, &[100], 0, None)),
            15,
            vec![Answer(Verdict::Legacy), send(101)],
            snap(soft(0, &[100, 101], 0, Some(101)), None, 101),
        ),
        modern_request(
            "modern_role_does_not_repeat_a_background_probe",
            s(soft(1, &[101], 1, Some(101))),
            3,
            vec![Answer(Verdict::Legacy)],
            s(soft(1, &[101], 1, Some(101))),
        ),
    ]);
    let start = s(ns());
    entries.push(in_role(
        Modern,
        closed_row(
            "modern_role_closed_is_unavailable",
            start.clone(),
            3,
            EraEvent::ModernRequest,
            vec![EraEffect::Unavailable],
            start,
        ),
    ));

    // A 2026 process refuses all 2025 traffic, naming only 2026 versions,
    // or none if its probe settled that it speaks none.
    for (state, probe) in state_samples() {
        let effects = match state {
            "settled_legacy" => refuse_role(None),
            _ => refuse_role(Some(M26)),
        };
        entries.push(in_role(
            Modern,
            gate(
                named("modern_role_refuses_2025_traffic", state),
                probe,
                None,
                effects,
            ),
        ));
    }
    entries.push(in_role(
        Modern,
        gate(
            "modern_role_names_only_the_2026_versions_of_a_dual_answer",
            modern(&["2025-06-18", "2026-07-28"], 1),
            None,
            refuse_role(Some(M26)),
        ),
    ));
    entries.push(in_role(
        Modern,
        gate(
            "modern_role_names_the_later_versions_too",
            modern(&["2026-07-28", "2027-01-01"], 1),
            None,
            refuse_role(Some(&["2026-07-28", "2027-01-01"])),
        ),
    ));
    entries.push(in_role(
        Modern,
        gate(
            "modern_role_without_listed_versions_names_2026",
            modern(&[], 1),
            None,
            refuse_role(Some(M26)),
        ),
    ));
    entries.push(in_role(
        Modern,
        gate(
            "modern_role_ignores_the_childs_rejection_of_initialize",
            explicit(1),
            Some(rej_modern()),
            refuse_role(None),
        ),
    ));
    let start = snap(ns(), Some(rej_modern()), NEXT);
    entries.push(in_role(
        Modern,
        closed_row(
            "modern_role_closed_does_not_change_the_gate",
            start.clone(),
            3,
            EraEvent::Traffic2025,
            refuse_role(Some(M26)),
            start,
        ),
    ));

    // A 2025 process only refuses what its child said it refuses itself.
    for (state, probe) in state_samples() {
        entries.push(in_role(
            Legacy,
            gate(
                named("legacy_role_passes_2025_traffic", state),
                probe,
                None,
                vec![],
            ),
        ));
    }
    entries.push(in_role(
        Legacy,
        gate(
            "legacy_role_refuses_after_a_modern_only_rejection_not_sent",
            ns(),
            Some(rej_modern()),
            refuse(M26),
        ),
    ));
    entries.push(in_role(
        Legacy,
        gate(
            "legacy_role_refuses_after_a_modern_only_rejection_in_flight",
            fly(100),
            Some(rej_modern()),
            refuse(M26),
        ),
    ));
    entries.push(in_role(
        Legacy,
        gate(
            "legacy_role_refuses_after_a_modern_only_rejection_in_stale_flight",
            stale(100),
            Some(rej_modern()),
            refuse(M26),
        ),
    ));
    entries.push(in_role(
        Legacy,
        gate(
            "legacy_role_refuses_after_a_modern_only_rejection_settled_modern",
            modern(M26, 1),
            Some(rej_modern()),
            refuse(M26),
        ),
    ));
    entries.push(in_role(
        Legacy,
        gate(
            "legacy_role_passes_after_a_modern_only_rejection_settled_legacy",
            explicit(1),
            Some(rej_modern()),
            vec![],
        ),
    ));
    entries.push(in_role(
        Legacy,
        gate(
            "legacy_role_refuses_after_a_modern_only_rejection_soft_idle",
            soft(1, &[], 1, None),
            Some(rej_modern()),
            refuse(M26),
        ),
    ));
    entries.push(in_role(
        Legacy,
        gate(
            "legacy_role_refuses_after_a_modern_only_rejection_soft_probing",
            soft(1, &[101], 1, Some(101)),
            Some(rej_modern()),
            refuse(M26),
        ),
    ));
    let start = snap(ns(), Some(rej_modern()), NEXT);
    entries.push(in_role(
        Legacy,
        closed_row(
            "legacy_role_closed_does_not_change_the_gate",
            start.clone(),
            3,
            EraEvent::Traffic2025,
            refuse(M26),
            start,
        ),
    ));

    // A stateless request whose client left: cancelled the way the child's
    // era wants it, and a forwarded `server/discover` is let finish.
    entries.extend(in_every_state(
        "shared_cancels_bare",
        Both,
        abandoned(false),
        vec![Cancel { enveloped: false }],
    ));
    entries.extend(in_every_state(
        "shared_cancels_a_discover_too",
        Both,
        abandoned(true),
        vec![Cancel { enveloped: false }],
    ));
    entries.extend(in_every_state(
        "modern_role_cancels_enveloped",
        Modern,
        abandoned(false),
        vec![Cancel { enveloped: true }],
    ));
    entries.extend(in_every_state(
        "modern_role_lets_a_discover_finish",
        Modern,
        abandoned(true),
        vec![],
    ));
    entries.extend(in_every_state(
        "legacy_role_cancels_bare",
        Legacy,
        abandoned(false),
        vec![Cancel { enveloped: false }],
    ));

    // A 2026 notification is dropped by a 2025-only process.
    entries.extend(in_every_state(
        "shared_forwards_a_2026_notification",
        Both,
        EraEvent::ModernNotification,
        vec![Forward],
    ));
    entries.extend(in_every_state(
        "modern_role_forwards_a_2026_notification",
        Modern,
        EraEvent::ModernNotification,
        vec![Forward],
    ));
    entries.extend(in_every_state(
        "legacy_role_discards_a_2026_notification",
        Legacy,
        EraEvent::ModernNotification,
        vec![Discard],
    ));
    let start = s(ns());
    entries.push(closed_row(
        "closed_still_forwards_a_2026_notification",
        start.clone(),
        3,
        EraEvent::ModernNotification,
        vec![Forward],
        start.clone(),
    ));
    entries.push(in_role(
        Modern,
        closed_row(
            "modern_role_closed_still_forwards_a_2026_notification",
            start.clone(),
            3,
            EraEvent::ModernNotification,
            vec![Forward],
            start.clone(),
        ),
    ));
    entries.push(in_role(
        Legacy,
        closed_row(
            "legacy_role_closed_still_discards_a_2026_notification",
            start.clone(),
            3,
            EraEvent::ModernNotification,
            vec![Discard],
            start,
        ),
    ));
    entries.extend(in_every_state(
        "legacy_role_cancels_a_discover_bare_too",
        Legacy,
        abandoned(true),
        vec![Cancel { enveloped: false }],
    ));

    // A rejection of `initialize` is relayed only for a handshake the bridge
    // forwarded, and a `Modern` bridge forwards none.
    let start = after_rejection(ns(), rej_bare());
    entries.push(in_role(
        Legacy,
        closed_row(
            "legacy_role_closed_does_not_probe_after_a_rejection",
            start.clone(),
            3,
            relayed(rej_bare()),
            vec![],
            start,
        ),
    ));
    const NEVER_FORWARDED: &str = "a `Modern` bridge refuses every `initialize` without forwarding it, so no rejection comes back to relay";
    entries.extend(STATE_KINDS.map(|state| Entry::Impossible {
        role: Modern,
        state,
        event: EventKind::InitRejectionRelayed,
        why: NEVER_FORWARDED,
    }));
    entries
}

fn table() -> Vec<Entry> {
    let mut all = Vec::new();
    all.extend(section_traces());
    all.extend(section_impossible());
    all.extend(section_b());
    all.extend(section_a());
    all.extend(section_c());
    all.extend(section_d());
    all.extend(section_e());
    all.extend(section_f());
    all.extend(section_roles());
    all
}

fn check_row(r: &Row) -> Option<String> {
    let (end, fx) = r
        .start
        .run(r.event.clone(), at(r.at), &ctx_for(r.role, r.closed));
    mismatch(r.name, &fx, &r.effects, &end, &r.end)
}

fn check_trace(t: &Trace) -> Option<String> {
    let mut state = t.start.clone();
    for (n, st) in t.steps.iter().enumerate() {
        let (next, fx) = state.run(st.event.clone(), at(st.at), &ctx(st.closed));
        let name = format!("{} (step {})", t.name, n + 1);
        if fx != st.effects {
            return Some(format!(
                "{name}: effects\n  got      {fx:#?}\n  expected {:#?}",
                st.effects
            ));
        }
        state = next;
    }
    (state != t.end).then(|| {
        format!(
            "{}: end state\n  got      {state:#?}\n  expected {:#?}",
            t.name, t.end
        )
    })
}

fn mismatch(
    name: &str,
    fx: &[EraEffect],
    want_fx: &[EraEffect],
    end: &Snap,
    want_end: &Snap,
) -> Option<String> {
    let mut out = String::new();
    if fx != want_fx {
        out += &format!("  effects\n    got      {fx:?}\n    expected {want_fx:?}\n");
    }
    if end != want_end {
        out += &format!("  state\n    got      {end:?}\n    expected {want_end:?}\n");
    }
    (!out.is_empty()).then(|| format!("{name}\n{out}"))
}

#[test]
fn the_table() {
    let failures: Vec<String> = table()
        .iter()
        .filter_map(|e| match e {
            Entry::Row(r) => check_row(r),
            Entry::Trace(t) => check_trace(t),
            Entry::Impossible { .. } => None,
        })
        .collect();
    assert!(
        failures.is_empty(),
        "{} entries differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn the_table_covers_every_state_and_event() {
    use std::collections::BTreeSet;

    let entries = table();
    let mut names = BTreeSet::new();
    for e in &entries {
        let n = name_of(e);
        assert!(names.insert(n.clone()), "two entries are named {n}");
    }

    let mut run: Vec<(Role, StateKind, EventKind)> = Vec::new();
    let mut closed: Vec<(Role, EventKind)> = Vec::new();
    for (role, state, event, was_closed) in entries.iter().flat_map(visited) {
        run.push((role, state, event));
        if was_closed {
            closed.push((role, event));
        }
    }
    let impossible: Vec<(Role, StateKind, EventKind, &str)> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Impossible {
                role,
                state,
                event,
                why,
            } => Some((*role, *state, *event, *why)),
            _ => None,
        })
        .collect();
    let is_impossible = |role, state, event| {
        impossible
            .iter()
            .any(|(r, s, e, _)| (*r, *s, *e) == (role, state, event))
    };

    let mut problems = Vec::new();
    // The shared role takes every event; the others the events that read it.
    let roles: [(Role, &[EventKind]); 3] = [
        (Role::Both, &EVENT_KINDS),
        (Role::Legacy, &ROLE_EVENT_KINDS),
        (Role::Modern, &ROLE_EVENT_KINDS),
    ];
    for (role, events) in roles {
        for state in STATE_KINDS {
            for &event in events {
                match (
                    run.contains(&(role, state, event)),
                    is_impossible(role, state, event),
                ) {
                    (false, false) => {
                        problems.push(format!("{role:?} {state:?} x {event:?} has no entry"));
                    }
                    (true, true) => problems.push(format!(
                        "{role:?} {state:?} x {event:?} is both run and impossible"
                    )),
                    _ => {}
                }
            }
        }
        for &event in events {
            let unreachable = STATE_KINDS.iter().all(|&s| is_impossible(role, s, event));
            if !NEVER_CLOSED.contains(&event) && !unreachable && !closed.contains(&(role, event)) {
                problems.push(format!("{role:?} {event:?} has no closed entry"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(impossible.iter().all(|(_, _, _, why)| !why.is_empty()));
}

#[test]
fn replies_are_classified() {
    let cases: Vec<(&str, Value, ProbeReply)> = vec![
        (
            "supportedVersions array",
            json!({"id": 1, "result": {"supportedVersions": ["2026-07-28"]}}),
            reply_modern(M26),
        ),
        (
            "supportedVersions not an array",
            json!({"id": 1, "result": {"supportedVersions": "2026-07-28"}}),
            ProbeReply::Explicit,
        ),
        (
            "result without supportedVersions",
            json!({"id": 1, "result": {}}),
            ProbeReply::Explicit,
        ),
        (
            "method not found",
            json!({"id": 1, "error": {"code": -32601, "message": "x"}}),
            ProbeReply::Explicit,
        ),
        (
            "method not found as a float",
            json!({"id": 1, "error": {"code": -32601.0, "message": "x"}}),
            ProbeReply::Explicit,
        ),
        (
            "method not found as a string",
            json!({"id": 1, "error": {"code": "-32601", "message": "x"}}),
            ProbeReply::Soft,
        ),
        (
            "invalid params",
            json!({"id": 1, "error": {"code": -32602, "message": "x"}}),
            ProbeReply::Soft,
        ),
        (
            "internal error",
            json!({"id": 1, "error": {"code": -32603, "message": "x"}}),
            ProbeReply::Soft,
        ),
        (
            "invalid request",
            json!({"id": 1, "error": {"code": -32600, "message": "x"}}),
            ProbeReply::Soft,
        ),
        (
            "error without a code",
            json!({"id": 1, "error": {"message": "x"}}),
            ProbeReply::Soft,
        ),
        (
            "unsupported version names its versions",
            json!({"id": 1, "error": {"code": -32022, "message": "x",
                "data": {"supported": ["2026-07-28"]}}}),
            reply_modern(M26),
        ),
        (
            "unsupported version as a float",
            json!({"id": 1, "error": {"code": -32022.0, "message": "x",
                "data": {"supported": ["2026-07-28"]}}}),
            reply_modern(M26),
        ),
        (
            "unsupported version without data",
            json!({"id": 1, "error": {"code": -32022, "message": "x"}}),
            reply_modern(&[]),
        ),
        (
            "header mismatch",
            json!({"id": 1, "error": {"code": -32020, "message": "x"}}),
            reply_modern(&[]),
        ),
        (
            "missing capabilities",
            json!({"id": 1, "error": {"code": -32021, "message": "x"}}),
            reply_modern(&[]),
        ),
        (
            "result with versions beats an error",
            json!({"id": 1, "result": {"supportedVersions": []},
                "error": {"code": -32603, "message": "x"}}),
            reply_modern(&[]),
        ),
    ];
    let wrong: Vec<String> = cases
        .iter()
        .filter(|(_, msg, want)| ProbeReply::of(msg) != *want)
        .map(|(name, msg, want)| format!("{name}: {msg} is not {want:?}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn rejections_are_told_from_ordinary_errors() {
    let cases = [
        ("method not found", json!({"code": -32601}), true),
        ("unsupported version", json!({"code": -32022}), true),
        (
            "versions named under another code",
            json!({"code": -32602, "data": {"supported": []}}),
            true,
        ),
        ("internal error", json!({"code": -32603}), false),
    ];
    for (name, error, want) in cases {
        assert_eq!(looks_modern(&error), want, "{name}");
    }
}

#[test]
fn named_versions_count_only_when_all_are_modern_strings() {
    let cases = [
        ("all modern", json!(["2026-07-28", "2027-01-01"]), Some(2)),
        ("mixed", json!(["2025-06-18", "2026-07-28"]), None),
        ("a non-string entry", json!(["2026-07-28", 5]), None),
        ("empty", json!([]), None),
    ];
    for (name, list, want) in cases {
        let got = modern_versions(Some(&list)).map(|v| v.len());
        assert_eq!(got, want, "{name}");
    }
    assert_eq!(modern_versions(None), None);
}

#[test]
fn notes_read_as_before() {
    assert_eq!(
        EraNote::Verdict(Verdict::Legacy).text(),
        "The server speaks a pre-2026 MCP version."
    );
    assert_eq!(
        EraNote::Verdict(modern_v(&[])).text(),
        "The server speaks MCP 2026-07-28."
    );
    assert_eq!(
        EraNote::Verdict(modern_v(&["2025-06-18", "2026-07-28"])).text(),
        "The server speaks MCP 2025-06-18, 2026-07-28."
    );
    assert_eq!(
        EraNote::SoftAnswer.text(),
        "The server answered server/discover with an error; taking it for a pre-2026 one for now."
    );
    assert_eq!(
        EraNote::LateModern.text(),
        "The server answered server/discover late; it speaks MCP 2026-07-28."
    );
    assert_eq!(
        EraNote::Timeout {
            after: PROBE_TIMEOUT
        }
        .text(),
        "No answer to server/discover within 15 s; taking the server for a pre-2026 one for now."
    );
    assert_eq!(
        EraNote::Timeout {
            after: Duration::from_millis(500)
        }
        .text(),
        "No answer to server/discover within 0.5 s; taking the server for a pre-2026 one for now."
    );
}
