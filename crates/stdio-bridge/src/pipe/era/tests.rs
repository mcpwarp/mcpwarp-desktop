use serde_json::json;

use super::*;

/// Every start state has handed out ids up to here, so allocations read as
/// 101, 102, ...
const NEXT: u64 = 100;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

fn ctx_for(role: Role, closed: bool, init_in_flight: bool) -> EraCtx {
    EraCtx {
        closed,
        probe_timeout: PROBE_TIMEOUT,
        role,
        init_in_flight,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Snap {
    probe: Probe,
    next_id: u64,
}

impl Snap {
    fn run(&self, ev: EraEvent, ctx: &EraCtx) -> (Snap, Vec<EraEffect>) {
        let mut s = self.clone();
        let fx = step(
            &mut EraState {
                probe: &mut s.probe,
                next_id: &mut s.next_id,
            },
            ev,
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
    init: bool,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Snap,
}

struct Step {
    closed: bool,
    init: bool,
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
    /// The deadline passed, nothing held.
    Silent,
    /// The deadline passed, and a modern answer is held.
    SilentHeld,
    SettledModern,
    SettledLegacy,
    /// Settled modern with the id of a probe whose answer may still come.
    SettledModernLate,
    /// Settled legacy with the id of a probe whose answer may still come.
    SettledLegacyLate,
}

const STATE_KINDS: [StateKind; 8] = [
    StateKind::NotSent,
    StateKind::InFlight,
    StateKind::Silent,
    StateKind::SilentHeld,
    StateKind::SettledModern,
    StateKind::SettledLegacy,
    StateKind::SettledModernLate,
    StateKind::SettledLegacyLate,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EventKind {
    ModernRequest,
    Traffic2025,
    /// The id is the in-flight probe's, the silent one's or `late`; the
    /// verdict is modern or legacy, and `Init`: an `initialize` is in flight.
    ResponseToProbeModern,
    ResponseToProbeLegacy,
    ResponseToProbeModernInit,
    ResponseToProbeLegacyInit,
    ResponseOther,
    /// The id is the in-flight probe's.
    DeadlineOfProbe,
    DeadlineOther,
    InitReplyError,
    InitReplyOk,
    InitReplyBoth,
    Abandoned,
    InitUnsent,
}

/// The kinds of a response to the probe.
const RESPONSES_TO_PROBE: [EventKind; 4] = [
    EventKind::ResponseToProbeModern,
    EventKind::ResponseToProbeLegacy,
    EventKind::ResponseToProbeModernInit,
    EventKind::ResponseToProbeLegacyInit,
];

const EVENT_KINDS: [EventKind; 14] = [
    EventKind::ModernRequest,
    EventKind::Traffic2025,
    EventKind::ResponseToProbeModern,
    EventKind::ResponseToProbeLegacy,
    EventKind::ResponseToProbeModernInit,
    EventKind::ResponseToProbeLegacyInit,
    EventKind::ResponseOther,
    EventKind::DeadlineOfProbe,
    EventKind::DeadlineOther,
    EventKind::InitReplyError,
    EventKind::InitReplyOk,
    EventKind::InitReplyBoth,
    EventKind::Abandoned,
    EventKind::InitUnsent,
];

/// The events whose handling reads the bridge's role.
const ROLE_EVENT_KINDS: [EventKind; 3] = [
    EventKind::ModernRequest,
    EventKind::Traffic2025,
    EventKind::Abandoned,
];

/// `close()` drains `pending` under the lock, so a reply to the forwarded
/// `initialize` can no longer be matched to it, and a request can no longer
/// be abandoned, nor an `initialize` found unsent; the same drain ends the
/// handshake in flight, so no response arrives closed with one: these never
/// arrive closed.
const NEVER_CLOSED: [EventKind; 7] = [
    EventKind::InitReplyError,
    EventKind::InitReplyOk,
    EventKind::InitReplyBoth,
    EventKind::Abandoned,
    EventKind::InitUnsent,
    EventKind::ResponseToProbeModernInit,
    EventKind::ResponseToProbeLegacyInit,
];

fn state_kind(probe: &Probe) -> StateKind {
    match probe {
        Probe::NotSent => StateKind::NotSent,
        Probe::InFlight { .. } => StateKind::InFlight,
        Probe::Silent { held: None, .. } => StateKind::Silent,
        Probe::Silent { held: Some(_), .. } => StateKind::SilentHeld,
        Probe::Settled {
            verdict: Verdict::Modern { .. },
            late: None,
        } => StateKind::SettledModern,
        Probe::Settled {
            verdict: Verdict::Legacy,
            late: None,
        } => StateKind::SettledLegacy,
        Probe::Settled {
            verdict: Verdict::Modern { .. },
            late: Some(_),
        } => StateKind::SettledModernLate,
        Probe::Settled {
            verdict: Verdict::Legacy,
            late: Some(_),
        } => StateKind::SettledLegacyLate,
    }
}

fn event_kind(probe: &Probe, event: &EraEvent, init: bool) -> EventKind {
    match event {
        EraEvent::ModernRequest => EventKind::ModernRequest,
        EraEvent::Traffic2025 => EventKind::Traffic2025,
        EraEvent::Response { id, verdict } => {
            let ours = match probe {
                Probe::InFlight { id: pid } | Probe::Silent { id: pid, .. } => pid == id,
                Probe::Settled { late, .. } => *late == Some(*id),
                Probe::NotSent => false,
            };
            match (ours, matches!(verdict, Verdict::Modern { .. }), init) {
                (false, ..) => EventKind::ResponseOther,
                (true, true, false) => EventKind::ResponseToProbeModern,
                (true, false, false) => EventKind::ResponseToProbeLegacy,
                (true, true, true) => EventKind::ResponseToProbeModernInit,
                (true, false, true) => EventKind::ResponseToProbeLegacyInit,
            }
        }
        EraEvent::ProbeDeadline { id, .. } => {
            if matches!(probe, Probe::InFlight { id: pid } if pid == id) {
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
        EraEvent::Abandoned { .. } => EventKind::Abandoned,
        EraEvent::InitUnsent => EventKind::InitUnsent,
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
            event_kind(&r.start.probe, &r.event, r.init),
            r.closed,
        )],
        Entry::Trace(t) => {
            let mut state = t.start.clone();
            let mut cells = Vec::new();
            for st in &t.steps {
                cells.push((
                    Role::Both,
                    state_kind(&state.probe),
                    event_kind(&state.probe, &st.event, st.init),
                    st.closed,
                ));
                state = state
                    .run(st.event.clone(), &ctx_for(Role::Both, st.closed, st.init))
                    .0;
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
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Snap,
) -> Entry {
    Entry::Row(Row {
        name,
        start,
        role: Role::Both,
        closed: false,
        init: false,
        event,
        effects,
        end,
    })
}

fn closed_row(
    name: &'static str,
    start: Snap,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Snap,
) -> Entry {
    let Entry::Row(r) = row(name, start, event, effects, end) else {
        unreachable!()
    };
    Entry::Row(Row { closed: true, ..r })
}

/// A row whose event arrives while the first `initialize` is in flight.
fn init_row(
    name: &'static str,
    start: Snap,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Snap,
) -> Entry {
    let Entry::Row(r) = row(name, start, event, effects, end) else {
        unreachable!()
    };
    Entry::Row(Row { init: true, ..r })
}

fn go(event: EraEvent, effects: Vec<EraEffect>) -> Step {
    Step {
        closed: false,
        init: false,
        event,
        effects,
    }
}

/// A step that arrives while the first `initialize` is in flight.
fn go_init(event: EraEvent, effects: Vec<EraEffect>) -> Step {
    Step {
        init: true,
        ..go(event, effects)
    }
}

fn ns() -> Probe {
    Probe::NotSent
}

fn fly(id: u64) -> Probe {
    Probe::InFlight { id }
}

fn silent(id: u64) -> Probe {
    Probe::Silent { id, held: None }
}

fn held(id: u64, versions: &[&str]) -> Probe {
    Probe::Silent {
        id,
        held: Some(strs(versions)),
    }
}

fn strs(versions: &[&str]) -> Vec<String> {
    versions.iter().map(|v| (*v).to_owned()).collect()
}

fn modern_v(versions: &[&str]) -> Verdict {
    Verdict::Modern {
        supported: strs(versions),
    }
}

fn modern(versions: &[&str]) -> Probe {
    Probe::Settled {
        verdict: modern_v(versions),
        late: None,
    }
}

fn legacy() -> Probe {
    Probe::Settled {
        verdict: Verdict::Legacy,
        late: None,
    }
}

fn modern_late(versions: &[&str], late: u64) -> Probe {
    Probe::Settled {
        verdict: modern_v(versions),
        late: Some(late),
    }
}

fn legacy_late(late: u64) -> Probe {
    Probe::Settled {
        verdict: Verdict::Legacy,
        late: Some(late),
    }
}

fn snap(probe: Probe, next_id: u64) -> Snap {
    Snap { probe, next_id }
}

/// A state with no ids handed out since the start.
fn s(probe: Probe) -> Snap {
    snap(probe, NEXT)
}

const M26: &[&str] = &["2026-07-28"];
const M27: &[&str] = &["2026-07-28", "2027-01-15"];

fn rej_bare() -> Value {
    json!({"code": -32601, "message": "Method not found"})
}

fn rej_modern() -> Value {
    json!({"code": -32601, "message": "Method not found", "data": {"supported": ["2026-07-28"]}})
}

fn rej_modern_several() -> Value {
    json!({"code": -32602, "message": "Invalid params",
        "data": {"supported": ["2026-07-28", "2027-01-15"]}})
}

fn rej_dual() -> Value {
    json!({"code": -32601, "message": "Method not found",
        "data": {"supported": ["2025-06-18", "2026-07-28"]}})
}

fn rej_legacy_list() -> Value {
    json!({"code": -32022, "message": "Unsupported version",
        "data": {"supported": ["2025-06-18"]}})
}

fn rej_other() -> Value {
    json!({"code": -32602, "message": "Invalid params"})
}

fn resp(id: u64, verdict: Verdict) -> EraEvent {
    EraEvent::Response { id, verdict }
}

fn publish(id: u64, verdict: Verdict) -> EraEffect {
    EraEffect::Publish { id, verdict }
}

fn note(n: EraNote) -> EraEffect {
    EraEffect::Note(n)
}

fn said(v: Verdict) -> EraEffect {
    note(EraNote::Verdict(v))
}

fn late_note(versions: &[&str]) -> EraEffect {
    note(EraNote::Late {
        supported: strs(versions),
    })
}

fn stays_legacy(versions: &[&str]) -> EraEffect {
    note(EraNote::StaysLegacy {
        supported: strs(versions),
    })
}

fn send(id: u64) -> EraEffect {
    EraEffect::SendProbe { id }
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

/// One probe state of each kind, named, in [`STATE_KINDS`] order. Every id in
/// them is 100.
fn state_samples() -> [(&'static str, Probe); 8] {
    [
        ("not_sent", ns()),
        ("in_flight", fly(100)),
        ("silent", silent(100)),
        ("silent_held", held(100, M26)),
        ("settled_modern", modern(M26)),
        ("settled_legacy", legacy()),
        ("settled_modern_late", modern_late(M26, 100)),
        ("settled_legacy_late", legacy_late(100)),
    ]
}

/// Only a successful `initialize` makes this state, and none is in flight,
/// replies or goes unsent after one.
fn is_legacy_late(probe: &Probe) -> bool {
    matches!(
        probe,
        Probe::Settled {
            verdict: Verdict::Legacy,
            late: Some(_),
        }
    )
}

fn named(prefix: &str, state: &str) -> &'static str {
    Box::leak(format!("{prefix}_{state}").into_boxed_str())
}

fn in_role(role: Role, entry: Entry) -> Entry {
    let Entry::Row(r) = entry else { unreachable!() };
    Entry::Row(Row { role, ..r })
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
                    event.clone(),
                    effects.clone(),
                    start,
                ),
            )
        })
        .collect()
}

/// A 2026 request in every probe state, for a role that probes: only a probe
/// not yet sent is started; everything else is joined or answered from the
/// cache, a silent child as MCP v1.
fn modern_request_in_every_state(prefix: &str, role: Role) -> Vec<Entry> {
    use EraEffect::{Answer, Wait};
    state_samples()
        .into_iter()
        .map(|(state, probe)| {
            let (effects, end) = match &probe {
                Probe::NotSent => (vec![Wait { id: 101 }, send(101)], snap(fly(101), 101)),
                Probe::InFlight { id } => (vec![Wait { id: *id }], s(probe.clone())),
                Probe::Silent { .. } => (vec![Answer(Verdict::Legacy)], s(probe.clone())),
                Probe::Settled { verdict, .. } => (vec![Answer(verdict.clone())], s(probe.clone())),
            };
            in_role(
                role,
                row(
                    named(prefix, state),
                    s(probe),
                    EraEvent::ModernRequest,
                    effects,
                    end,
                ),
            )
        })
        .collect()
}

fn section_a() -> Vec<Entry> {
    use EraEffect::Unavailable;
    let mut entries = modern_request_in_every_state("shared_2026_request", Role::Both);
    entries.extend([
        row(
            "silence_never_probes_again_however_late",
            s(silent(100)),
            EraEvent::ModernRequest,
            vec![EraEffect::Answer(Verdict::Legacy)],
            s(silent(100)),
        ),
        closed_row(
            "closed_not_sent_is_unavailable_and_allocates_nothing",
            s(ns()),
            EraEvent::ModernRequest,
            vec![Unavailable],
            s(ns()),
        ),
        closed_row(
            "closed_silent_is_unavailable",
            s(silent(100)),
            EraEvent::ModernRequest,
            vec![Unavailable],
            s(silent(100)),
        ),
    ]);
    entries
}

fn section_c() -> Vec<Entry> {
    let dual = modern_v(M27);
    vec![
        row(
            "probe_answered_modern",
            s(fly(100)),
            resp(100, modern_v(M26)),
            vec![publish(100, modern_v(M26)), said(modern_v(M26))],
            s(modern(M26)),
        ),
        row(
            "probe_answered_modern_with_several_versions",
            s(fly(100)),
            resp(100, dual.clone()),
            vec![publish(100, dual.clone()), said(dual)],
            s(modern(M27)),
        ),
        row(
            "probe_answered_legacy",
            s(fly(100)),
            resp(100, Verdict::Legacy),
            vec![publish(100, Verdict::Legacy), said(Verdict::Legacy)],
            s(legacy()),
        ),
        init_row(
            "probe_answered_legacy_while_initialize_is_in_flight_is_settled_all_the_same",
            s(fly(100)),
            resp(100, Verdict::Legacy),
            vec![publish(100, Verdict::Legacy), said(Verdict::Legacy)],
            s(legacy()),
        ),
        init_row(
            "held_answer_then_the_probes_legacy_answer_while_initialize_is_in_flight",
            s(held(100, M26)),
            resp(100, Verdict::Legacy),
            vec![],
            s(legacy()),
        ),
        init_row(
            "late_legacy_after_a_modern_rejection_while_initialize_is_in_flight_is_silent",
            s(modern_late(M26, 100)),
            resp(100, Verdict::Legacy),
            vec![],
            s(modern(M26)),
        ),
        init_row(
            "late_modern_after_a_modern_rejection_while_initialize_is_in_flight_is_silent",
            s(modern_late(M26, 100)),
            resp(100, modern_v(M26)),
            vec![],
            s(modern(M26)),
        ),
        init_row(
            "probe_answered_while_initialize_is_in_flight_is_settled_all_the_same",
            s(fly(100)),
            resp(100, modern_v(M26)),
            vec![publish(100, modern_v(M26)), said(modern_v(M26))],
            s(modern(M26)),
        ),
        init_row(
            "silent_probe_answered_legacy_while_initialize_is_in_flight",
            s(silent(100)),
            resp(100, Verdict::Legacy),
            vec![],
            s(legacy()),
        ),
        row(
            "silent_probe_answered_modern_late_upgrades",
            s(silent(100)),
            resp(100, modern_v(M26)),
            vec![late_note(M26)],
            s(modern(M26)),
        ),
        row(
            "silent_probe_answered_modern_late_with_several_versions",
            s(silent(100)),
            resp(100, modern_v(M27)),
            vec![late_note(M27)],
            s(modern(M27)),
        ),
        row(
            "silent_probe_answered_legacy_late_settles_legacy",
            s(silent(100)),
            resp(100, Verdict::Legacy),
            vec![],
            s(legacy()),
        ),
        init_row(
            "silent_probe_answered_modern_while_initialize_is_in_flight_is_held",
            s(silent(100)),
            resp(100, modern_v(M26)),
            vec![],
            s(held(100, M26)),
        ),
        init_row(
            "silent_probe_answered_modern_again_replaces_the_held_list",
            s(held(100, M26)),
            resp(100, modern_v(M27)),
            vec![],
            s(held(100, M27)),
        ),
        closed_row(
            "closed_held_answer_then_the_probes_modern_answer_again_upgrades",
            s(held(100, M26)),
            resp(100, modern_v(M27)),
            vec![late_note(M27)],
            s(modern(M27)),
        ),
        closed_row(
            "closed_held_answer_then_the_probes_legacy_answer_settles_legacy",
            s(held(100, M26)),
            resp(100, Verdict::Legacy),
            vec![],
            s(legacy()),
        ),
        row(
            "late_modern_after_an_ok_initialize_stays_legacy_with_one_note",
            s(legacy_late(100)),
            resp(100, modern_v(M26)),
            vec![stays_legacy(M26)],
            s(legacy()),
        ),
        row(
            "late_legacy_after_an_ok_initialize_is_silent",
            s(legacy_late(100)),
            resp(100, Verdict::Legacy),
            vec![],
            s(legacy()),
        ),
        row(
            "late_modern_after_a_modern_rejection_is_silent",
            s(modern_late(M26, 100)),
            resp(100, modern_v(M26)),
            vec![],
            s(modern(M26)),
        ),
        row(
            "late_legacy_after_a_modern_rejection_is_silent",
            s(modern_late(M26, 100)),
            resp(100, Verdict::Legacy),
            vec![],
            s(modern(M26)),
        ),
        closed_row(
            "closed_bridge_still_takes_a_probe_answer",
            s(fly(100)),
            resp(100, modern_v(M26)),
            vec![publish(100, modern_v(M26)), said(modern_v(M26))],
            s(modern(M26)),
        ),
        closed_row(
            "closed_bridge_still_takes_a_legacy_probe_answer",
            s(fly(100)),
            resp(100, Verdict::Legacy),
            vec![publish(100, Verdict::Legacy), said(Verdict::Legacy)],
            s(legacy()),
        ),
        closed_row(
            "closed_bridge_still_does_not_take_other_ids_for_probes",
            s(fly(100)),
            resp(99, modern_v(M26)),
            vec![EraEffect::NotAProbe],
            s(fly(100)),
        ),
    ]
    .into_iter()
    .chain(in_every_state(
        "other_id_is_not_a_probe",
        Role::Both,
        resp(99, modern_v(M26)),
        vec![EraEffect::NotAProbe],
    ))
    .collect()
}

fn section_d() -> Vec<Entry> {
    let mut entries = vec![
        row(
            "first_probe_silent_serves_legacy_for_now",
            s(fly(100)),
            deadline(100, true),
            timeout_fx(100),
            s(silent(100)),
        ),
        row(
            "first_probe_never_written_resets",
            s(fly(100)),
            deadline(100, false),
            timeout_fx(100),
            s(ns()),
        ),
        closed_row(
            "closed_first_probe_timer_does_nothing",
            s(fly(100)),
            deadline(100, true),
            vec![],
            s(fly(100)),
        ),
        closed_row(
            "closed_old_timer_does_nothing",
            s(modern(M26)),
            deadline(100, true),
            vec![],
            s(modern(M26)),
        ),
    ];
    // An answer that came before the deadline settled the probe.
    for (state, probe) in [
        ("settled_modern", modern(M26)),
        ("settled_legacy", legacy()),
    ] {
        let start = s(probe);
        entries.push(row(
            named("other_timer", state),
            start.clone(),
            deadline(99, true),
            vec![],
            start,
        ));
    }
    entries
}

fn section_e() -> Vec<Entry> {
    let float = || json!({"code": -32601.0, "message": "Method not found"});
    let non_string = || json!({"code": -32601, "data": {"supported": ["2026-07-28", 5]}});
    let not_a_date = || json!({"code": -32601, "data": {"supported": ["2026-07-28", "draft"]}});
    let empty = || json!({"code": -32601, "data": {"supported": []}});
    let mut entries = vec![
        // Nothing sent, or a probe on its way: an `initialize` reply never
        // decides anything, and a probe in flight is left to its own answer.
        row(
            "rejection_with_nothing_sent_changes_nothing",
            s(ns()),
            rejected(rej_modern()),
            vec![],
            s(ns()),
        ),
        row(
            "success_with_nothing_sent_changes_nothing",
            s(ns()),
            accepted(),
            vec![],
            s(ns()),
        ),
        row(
            "reply_with_both_with_nothing_sent_changes_nothing",
            s(ns()),
            error_and_result(rej_modern()),
            vec![],
            s(ns()),
        ),
        row(
            "rejection_during_the_probe_leaves_it",
            s(fly(100)),
            rejected(rej_modern()),
            vec![],
            s(fly(100)),
        ),
        row(
            "success_during_the_probe_leaves_it",
            s(fly(100)),
            accepted(),
            vec![],
            s(fly(100)),
        ),
        row(
            "reply_with_both_during_the_probe_leaves_it",
            s(fly(100)),
            error_and_result(rej_modern()),
            vec![],
            s(fly(100)),
        ),
        // A silent child: a success shows it speaks MCP v1.
        row(
            "success_settles_a_silent_child_legacy_and_remembers_the_probe",
            s(silent(100)),
            accepted(),
            vec![],
            s(legacy_late(100)),
        ),
        row(
            "reply_with_both_settles_a_silent_child_legacy",
            s(silent(100)),
            error_and_result(rej_modern()),
            vec![],
            s(legacy_late(100)),
        ),
        // ... a rejection naming only 2026 versions shows it speaks MCP v2.
        row(
            "rejection_naming_2026_settles_a_silent_child_modern",
            s(silent(100)),
            rejected(rej_modern()),
            vec![said(modern_v(M26))],
            s(modern_late(M26, 100)),
        ),
        row(
            "rejection_naming_several_2026_versions_settles_a_silent_child_modern",
            s(silent(100)),
            rejected(rej_modern_several()),
            vec![said(modern_v(M27))],
            s(modern_late(M27, 100)),
        ),
        // ... any other rejection shows nothing.
        row(
            "bare_rejection_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(rej_bare()),
            vec![],
            s(silent(100)),
        ),
        row(
            "float_rejection_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(float()),
            vec![],
            s(silent(100)),
        ),
        row(
            "other_rejection_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(rej_other()),
            vec![],
            s(silent(100)),
        ),
        row(
            "rejection_listing_a_2025_version_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(rej_legacy_list()),
            vec![],
            s(silent(100)),
        ),
        row(
            "rejection_naming_both_eras_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(rej_dual()),
            vec![],
            s(silent(100)),
        ),
        row(
            "rejection_with_a_non_string_version_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(non_string()),
            vec![],
            s(silent(100)),
        ),
        row(
            "rejection_with_a_non_date_version_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(not_a_date()),
            vec![],
            s(silent(100)),
        ),
        row(
            "rejection_with_an_empty_list_leaves_a_silent_child_silent",
            s(silent(100)),
            rejected(empty()),
            vec![],
            s(silent(100)),
        ),
        // A held modern answer.
        row(
            "success_after_a_held_answer_stays_legacy_with_one_note",
            s(held(100, M26)),
            accepted(),
            vec![stays_legacy(M26)],
            s(legacy()),
        ),
        row(
            "reply_with_both_after_a_held_answer_stays_legacy",
            s(held(100, M26)),
            error_and_result(rej_bare()),
            vec![stays_legacy(M26)],
            s(legacy()),
        ),
        row(
            "bare_rejection_after_a_held_answer_settles_modern",
            s(held(100, M27)),
            rejected(rej_bare()),
            vec![late_note(M27)],
            s(modern(M27)),
        ),
        row(
            "other_rejection_after_a_held_answer_settles_modern",
            s(held(100, M26)),
            rejected(rej_other()),
            vec![late_note(M26)],
            s(modern(M26)),
        ),
        row(
            "rejection_naming_both_eras_after_a_held_answer_settles_modern",
            s(held(100, M26)),
            rejected(rej_dual()),
            vec![late_note(M26)],
            s(modern(M26)),
        ),
        row(
            "rejection_naming_2026_after_a_held_answer_settles_modern_on_its_list",
            s(held(100, M26)),
            rejected(rej_modern_several()),
            vec![late_note(M27)],
            s(modern(M27)),
        ),
    ];
    // An `initialize` that never reached the child settles a held answer and
    // changes nothing else.
    for (state, probe) in state_samples() {
        if is_legacy_late(&probe) {
            continue;
        }
        let start = s(probe.clone());
        let (effects, end) = match probe {
            Probe::Silent { held: Some(_), .. } => (vec![late_note(M26)], s(modern(M26))),
            _ => (vec![], start.clone()),
        };
        entries.push(row(
            named("initialize_unsent", state),
            start,
            EraEvent::InitUnsent,
            effects,
            end,
        ));
    }
    // A verdict that was answered never flips.
    for (state, probe) in state_samples() {
        if !matches!(probe, Probe::Settled { .. }) || is_legacy_late(&probe) {
            continue;
        }
        for (what, event) in [
            ("error", rejected(rej_modern())),
            ("ok", accepted()),
            ("both", error_and_result(rej_modern())),
        ] {
            let start = s(probe.clone());
            entries.push(row(
                named(&format!("initialize_{what}_never_flips"), state),
                start.clone(),
                event,
                vec![],
                start,
            ));
        }
    }
    entries
}

fn refuse_role(versions: Option<&[&str]>) -> Vec<EraEffect> {
    vec![EraEffect::RefuseModernRole {
        supported: versions.map(strs),
    }]
}

/// 2025 traffic against `probe`: the state never changes.
fn gate(name: &'static str, probe: Probe, effects: Vec<EraEffect>) -> Entry {
    let state = s(probe);
    row(name, state.clone(), EraEvent::Traffic2025, effects, state)
}

fn section_b() -> Vec<Entry> {
    // A shared child is never refused 2025 traffic by the bridge.
    let mut entries = in_every_state(
        "shared_passes_2025_traffic",
        Role::Both,
        EraEvent::Traffic2025,
        vec![],
    );
    let start = s(silent(100));
    entries.push(closed_row(
        "closed_does_not_change_the_gate",
        start.clone(),
        EraEvent::Traffic2025,
        vec![],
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
    use EraEvent::ModernRequest;

    let answer_after_initialize = trace(
        "a_probe_in_flight_during_a_successful_initialize_settles_on_its_own_answer",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(accepted(), vec![]),
            go(ModernRequest, vec![Wait { id: 101 }]),
            go(
                resp(101, Verdict::Legacy),
                vec![publish(101, Verdict::Legacy), said(Verdict::Legacy)],
            ),
            go(ModernRequest, vec![Answer(Verdict::Legacy)]),
        ],
        snap(legacy(), 101),
    );

    let late_modern = trace(
        "silent_probe_then_late_modern_answer_upgrades",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(deadline(101, true), timeout_fx(101)),
            go(ModernRequest, vec![Answer(Verdict::Legacy)]),
            go(resp(101, modern_v(M26)), vec![late_note(M26)]),
            go(ModernRequest, vec![Answer(modern_v(M26))]),
        ],
        snap(modern(M26), 101),
    );

    let no_second_probe = trace(
        "a_second_2026_request_after_the_deadline_sends_no_second_probe",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(ModernRequest, vec![Wait { id: 101 }]),
            go(deadline(101, true), timeout_fx(101)),
            go(ModernRequest, vec![Answer(Verdict::Legacy)]),
            go(ModernRequest, vec![Answer(Verdict::Legacy)]),
        ],
        snap(silent(101), 101),
    );

    let unsent = trace(
        "a_probe_that_never_left_the_bridge_is_sent_again",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(deadline(101, false), timeout_fx(101)),
            go(ModernRequest, vec![Wait { id: 102 }, send(102)]),
        ],
        snap(fly(102), 102),
    );

    let held_then_success = trace(
        "held_answer_then_successful_initialize_stays_legacy_and_notes_once",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(deadline(101, true), timeout_fx(101)),
            go_init(resp(101, modern_v(M26)), vec![]),
            go_init(ModernRequest, vec![Answer(Verdict::Legacy)]),
            go(accepted(), vec![stays_legacy(M26)]),
            go(resp(101, modern_v(M26)), vec![EraEffect::NotAProbe]),
            go(ModernRequest, vec![Answer(Verdict::Legacy)]),
        ],
        snap(legacy(), 101),
    );

    let held_then_failure = trace(
        "held_answer_then_failed_initialize_becomes_modern",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(deadline(101, true), timeout_fx(101)),
            go_init(resp(101, modern_v(M26)), vec![]),
            go(rejected(rej_bare()), vec![late_note(M26)]),
            go(ModernRequest, vec![Answer(modern_v(M26))]),
        ],
        snap(modern(M26), 101),
    );

    let success_then_late = trace(
        "successful_initialize_then_late_modern_answer_notes_once",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(deadline(101, true), timeout_fx(101)),
            go(accepted(), vec![]),
            go(resp(101, modern_v(M26)), vec![stays_legacy(M26)]),
            go(resp(101, modern_v(M26)), vec![EraEffect::NotAProbe]),
            go(ModernRequest, vec![Answer(Verdict::Legacy)]),
        ],
        snap(legacy(), 101),
    );

    let rejection_flips = trace(
        "a_modern_rejection_flips_a_silent_child_and_a_late_answer_is_quiet",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(deadline(101, true), timeout_fx(101)),
            go(rejected(rej_modern()), vec![said(modern_v(M26))]),
            go(ModernRequest, vec![Answer(modern_v(M26))]),
            go(resp(101, modern_v(M26)), vec![]),
            go(resp(101, modern_v(M26)), vec![EraEffect::NotAProbe]),
        ],
        snap(modern(M26), 101),
    );

    let held_then_unsent = trace(
        "held_answer_then_an_initialize_that_never_reaches_the_child_becomes_modern",
        s(ns()),
        vec![
            go(ModernRequest, vec![Wait { id: 101 }, send(101)]),
            go(deadline(101, true), timeout_fx(101)),
            go_init(resp(101, modern_v(M26)), vec![]),
            go(EraEvent::InitUnsent, vec![late_note(M26)]),
            go(ModernRequest, vec![Answer(modern_v(M26))]),
            go(resp(101, modern_v(M26)), vec![EraEffect::NotAProbe]),
        ],
        snap(modern(M26), 101),
    );

    vec![
        answer_after_initialize,
        held_then_unsent,
        late_modern,
        no_second_probe,
        unsent,
        held_then_success,
        held_then_failure,
        success_then_late,
        rejection_flips,
    ]
}

fn section_impossible() -> Vec<Entry> {
    use EventKind::*;
    use StateKind::*;
    const NO_PROBE: &str = "no probe id to answer: a probe is sent before anything can answer it, and `late` is empty until an `initialize` succeeds on a silent child";
    const FIRES_ONCE: &str = "each probe has exactly one deadline and no second probe exists: a deadline that finds its probe in flight is the only one that fires, and one that finds it no longer in flight fired after an answer settled it, so only in settled-modern or settled-legacy without `late`";
    const NO_INIT_AFTER_OK: &str = "settled-legacy with `late` is made only by a successful `initialize`, after which the handshake is done for good: none is in flight, replies or goes unsent";
    let mut cells = Vec::new();
    for event in RESPONSES_TO_PROBE {
        for state in [NotSent, SettledModern, SettledLegacy] {
            cells.push((event, state, NO_PROBE));
        }
    }
    for state in [
        NotSent,
        Silent,
        SilentHeld,
        SettledModern,
        SettledLegacy,
        SettledModernLate,
        SettledLegacyLate,
    ] {
        cells.push((DeadlineOfProbe, state, FIRES_ONCE));
    }
    for state in [
        NotSent,
        InFlight,
        Silent,
        SilentHeld,
        SettledModernLate,
        SettledLegacyLate,
    ] {
        cells.push((DeadlineOther, state, FIRES_ONCE));
    }
    for event in [
        ResponseToProbeModernInit,
        ResponseToProbeLegacyInit,
        InitReplyError,
        InitReplyOk,
        InitReplyBoth,
        InitUnsent,
    ] {
        cells.push((event, SettledLegacyLate, NO_INIT_AFTER_OK));
    }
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

fn section_roles() -> Vec<Entry> {
    use EraEffect::{Answer, Cancel};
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
            EraEvent::ModernRequest,
            vec![EraEffect::Unavailable],
            start,
        ),
    ));
    // A 2026 process probes first and keeps its verdict as the shared one does.
    entries.extend(modern_request_in_every_state(
        "modern_role_2026_request",
        Modern,
    ));
    let start = s(ns());
    entries.push(in_role(
        Modern,
        closed_row(
            "modern_role_closed_is_unavailable",
            start.clone(),
            EraEvent::ModernRequest,
            vec![EraEffect::Unavailable],
            start,
        ),
    ));

    // A 2026 process refuses all 2025 traffic, naming only 2026 versions,
    // or none if its probe settled that it speaks none.
    for (state, probe) in state_samples() {
        let effects = match &probe {
            Probe::Settled {
                verdict: Verdict::Legacy,
                ..
            } => refuse_role(None),
            _ => refuse_role(Some(M26)),
        };
        entries.push(in_role(
            Modern,
            gate(
                named("modern_role_refuses_2025_traffic", state),
                probe,
                effects,
            ),
        ));
    }
    entries.push(in_role(
        Modern,
        gate(
            "modern_role_names_the_later_versions_too",
            modern(M27),
            refuse_role(Some(M27)),
        ),
    ));
    let start = s(ns());
    entries.push(in_role(
        Modern,
        closed_row(
            "modern_role_closed_does_not_change_the_gate",
            start.clone(),
            EraEvent::Traffic2025,
            refuse_role(Some(M26)),
            start,
        ),
    ));

    // A 2025 process lets all 2025 traffic through.
    entries.extend(in_every_state(
        "legacy_role_passes_2025_traffic",
        Legacy,
        EraEvent::Traffic2025,
        vec![],
    ));
    let start = s(ns());
    entries.push(in_role(
        Legacy,
        closed_row(
            "legacy_role_closed_does_not_change_the_gate",
            start.clone(),
            EraEvent::Traffic2025,
            vec![],
            start,
        ),
    ));

    // A stateless request whose client left: cancelled the way the child's
    // era wants it, and a forwarded `server/discover` is let finish.
    entries.extend(in_every_state(
        "shared_cancels_enveloped",
        Both,
        abandoned(false),
        vec![Cancel { enveloped: true }],
    ));
    entries.extend(in_every_state(
        "shared_lets_a_discover_finish",
        Both,
        abandoned(true),
        vec![],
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
    entries.extend(in_every_state(
        "legacy_role_cancels_a_discover_bare_too",
        Legacy,
        abandoned(true),
        vec![Cancel { enveloped: false }],
    ));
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
    all.extend(section_roles());
    all
}

fn check_row(r: &Row) -> Option<String> {
    let (end, fx) = r
        .start
        .run(r.event.clone(), &ctx_for(r.role, r.closed, r.init));
    mismatch(r.name, &fx, &r.effects, &end, &r.end)
}

fn check_trace(t: &Trace) -> Option<String> {
    let mut state = t.start.clone();
    for (n, st) in t.steps.iter().enumerate() {
        let (next, fx) = state.run(st.event.clone(), &ctx_for(Role::Both, st.closed, st.init));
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
    let cases: Vec<(&str, Value, Verdict)> = vec![
        (
            "supportedVersions with 2026",
            json!({"id": 1, "result": {"supportedVersions": ["2026-07-28"]}}),
            modern_v(M26),
        ),
        (
            "supportedVersions keeps only the 2026 ones",
            json!({"id": 1, "result": {"supportedVersions": ["2025-11-25", "2026-07-28", "2027-01-15"]}}),
            modern_v(M27),
        ),
        (
            "a later date than 2026-07-28",
            json!({"id": 1, "result": {"supportedVersions": ["2027-01-15"]}}),
            modern_v(&["2027-01-15"]),
        ),
        (
            "a non-date string beside a 2026 version",
            json!({"id": 1, "result": {"supportedVersions": ["draft", "2026-07-28"]}}),
            modern_v(M26),
        ),
        (
            "a non-string entry beside a 2026 version",
            json!({"id": 1, "result": {"supportedVersions": [5, "2026-07-28"]}}),
            modern_v(M26),
        ),
        (
            "only 2025 versions",
            json!({"id": 1, "result": {"supportedVersions": ["2025-06-18", "2025-11-25"]}}),
            Verdict::Legacy,
        ),
        (
            "the day before 2026-07-28",
            json!({"id": 1, "result": {"supportedVersions": ["2026-07-27"]}}),
            Verdict::Legacy,
        ),
        (
            "an empty list",
            json!({"id": 1, "result": {"supportedVersions": []}}),
            Verdict::Legacy,
        ),
        (
            "a non-date string",
            json!({"id": 1, "result": {"supportedVersions": ["draft"]}}),
            Verdict::Legacy,
        ),
        (
            "a date that is not YYYY-MM-DD",
            json!({"id": 1, "result": {"supportedVersions": ["2026-7-28", "2026-07-28T00:00", "20260728"]}}),
            Verdict::Legacy,
        ),
        (
            "supportedVersions not an array",
            json!({"id": 1, "result": {"supportedVersions": "2026-07-28"}}),
            Verdict::Legacy,
        ),
        (
            "result without supportedVersions",
            json!({"id": 1, "result": {}}),
            Verdict::Legacy,
        ),
        (
            "method not found",
            json!({"id": 1, "error": {"code": -32601, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "method not found as a float",
            json!({"id": 1, "error": {"code": -32601.0, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "method not found as a string",
            json!({"id": 1, "error": {"code": "-32601", "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "invalid params",
            json!({"id": 1, "error": {"code": -32602, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "internal error",
            json!({"id": 1, "error": {"code": -32603, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "invalid request",
            json!({"id": 1, "error": {"code": -32600, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "error without a code",
            json!({"id": 1, "error": {"message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "header mismatch",
            json!({"id": 1, "error": {"code": -32020, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "missing capabilities",
            json!({"id": 1, "error": {"code": -32021, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "unsupported version names its versions",
            json!({"id": 1, "error": {"code": -32022, "message": "x",
                "data": {"supported": ["2026-07-28"]}}}),
            modern_v(M26),
        ),
        (
            "unsupported version as a float",
            json!({"id": 1, "error": {"code": -32022.0, "message": "x",
                "data": {"supported": ["2026-07-28"]}}}),
            modern_v(M26),
        ),
        (
            "unsupported version names both eras",
            json!({"id": 1, "error": {"code": -32022, "message": "x",
                "data": {"supported": ["2025-11-25", "2026-07-28"]}}}),
            modern_v(M26),
        ),
        (
            "unsupported version without data",
            json!({"id": 1, "error": {"code": -32022, "message": "x"}}),
            Verdict::Legacy,
        ),
        (
            "unsupported version naming only 2025",
            json!({"id": 1, "error": {"code": -32022, "message": "x",
                "data": {"supported": ["2025-11-25"]}}}),
            Verdict::Legacy,
        ),
        (
            "unsupported version with an empty list",
            json!({"id": 1, "error": {"code": -32022, "message": "x",
                "data": {"supported": []}}}),
            Verdict::Legacy,
        ),
        (
            "versions named under another code",
            json!({"id": 1, "error": {"code": -32602, "message": "x",
                "data": {"supported": ["2026-07-28"]}}}),
            Verdict::Legacy,
        ),
        (
            "result with versions beats an error",
            json!({"id": 1, "result": {"supportedVersions": ["2026-07-28"]},
                "error": {"code": -32603, "message": "x"}}),
            modern_v(M26),
        ),
    ];
    let wrong: Vec<String> = cases
        .iter()
        .filter(|(_, msg, want)| classify(msg) != *want)
        .map(|(name, msg, want)| format!("{name}: {msg} is not {want:?}"))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn rejections_count_only_when_all_named_versions_are_modern() {
    let cases = [
        ("all modern", json!(["2026-07-28", "2027-01-01"]), Some(2)),
        ("mixed", json!(["2025-06-18", "2026-07-28"]), None),
        ("a non-string entry", json!(["2026-07-28", 5]), None),
        ("a non-date entry", json!(["2026-07-28", "draft"]), None),
        ("empty", json!([]), None),
        ("not a list", json!("2026-07-28"), None),
    ];
    for (name, list, want) in cases {
        let error = json!({"code": -32601, "data": {"supported": list}});
        let got = rejection_versions(&error).map(|v| v.len());
        assert_eq!(got, want, "{name}");
    }
    assert_eq!(rejection_versions(&json!({"code": -32601})), None);
}

#[test]
fn notes_read_as_approved() {
    assert_eq!(
        EraNote::Verdict(Verdict::Legacy).text(),
        "The server speaks MCP v1 (protocol 2025-11-25 and earlier)."
    );
    assert_eq!(
        EraNote::Verdict(modern_v(M26)).text(),
        "The server speaks MCP v2 (protocol 2026-07-28)."
    );
    assert_eq!(
        EraNote::Verdict(modern_v(&["2026-07-28", "2027-01-15"])).text(),
        "The server speaks MCP v2 (protocols 2026-07-28, 2027-01-15)."
    );
    assert_eq!(
        EraNote::Late {
            supported: strs(M26)
        }
        .text(),
        "The server answered late; it speaks MCP v2 (protocol 2026-07-28)."
    );
    assert_eq!(
        EraNote::StaysLegacy {
            supported: strs(M26)
        }
        .text(),
        "The server said it speaks MCP v2 (protocol 2026-07-28) after an MCP v1 client had connected; it stays MCP v1 until it restarts."
    );
    assert_eq!(
        EraNote::Timeout {
            after: PROBE_TIMEOUT
        }
        .text(),
        "No answer from the server within 15 s; serving it as MCP v1 until it answers."
    );
    assert_eq!(
        EraNote::Timeout {
            after: Duration::from_millis(500)
        }
        .text(),
        "No answer from the server within 0.5 s; serving it as MCP v1 until it answers."
    );
}
