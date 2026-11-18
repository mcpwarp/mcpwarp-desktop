use serde_json::json;

use super::*;

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

fn ctx_for(closed: bool, init_in_flight: bool) -> EraCtx {
    EraCtx {
        closed,
        probe_timeout: PROBE_TIMEOUT,
        init_in_flight,
    }
}

fn run(start: &Probe, ev: EraEvent, ctx: &EraCtx) -> (Probe, Vec<EraEffect>) {
    let mut probe = start.clone();
    let fx = step(&mut probe, ev, ctx);
    (probe, fx)
}

struct Row {
    name: &'static str,
    start: Probe,
    closed: bool,
    init: bool,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Probe,
}

struct Step {
    closed: bool,
    init: bool,
    event: EraEvent,
    effects: Vec<EraEffect>,
}

struct Trace {
    name: &'static str,
    start: Probe,
    steps: Vec<Step>,
    end: Probe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum StateKind {
    Asking,
    /// The deadline passed, nothing held.
    Silent,
    /// The deadline passed, and a modern answer is held.
    SilentHeld,
    SettledModern,
    SettledLegacy,
    /// Settled modern without the probe's answer, which may still come.
    SettledModernUnanswered,
    /// Settled legacy without the probe's answer, which may still come.
    SettledLegacyUnanswered,
    /// The setting said MCP v2, or MCP v1, from the start.
    ForcedModern,
    ForcedLegacy,
    /// The same, after the child showed it does not speak that version.
    ForcedModernRefuted,
    ForcedLegacyRefuted,
}

const STATE_KINDS: [StateKind; 11] = [
    StateKind::Asking,
    StateKind::Silent,
    StateKind::SilentHeld,
    StateKind::SettledModern,
    StateKind::SettledLegacy,
    StateKind::SettledModernUnanswered,
    StateKind::SettledLegacyUnanswered,
    StateKind::ForcedModern,
    StateKind::ForcedLegacy,
    StateKind::ForcedModernRefuted,
    StateKind::ForcedLegacyRefuted,
];

/// The states the setting starts in.
const FORCED: [StateKind; 4] = [
    StateKind::ForcedModern,
    StateKind::ForcedLegacy,
    StateKind::ForcedModernRefuted,
    StateKind::ForcedLegacyRefuted,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EventKind {
    NeedVerdict,
    Traffic2025,
    /// The id is [`PROBE_ID`] and the state still takes the probe's answer;
    /// the verdict is modern or legacy, and `Init`: an `initialize` is in
    /// flight.
    ResponseToProbeModern,
    ResponseToProbeLegacy,
    ResponseToProbeModernInit,
    ResponseToProbeLegacyInit,
    ResponseOther,
    Deadline,
    InitReplyError,
    InitReplyOk,
    InitReplyBoth,
    InitUnsent,
    /// The reply to a client's forwarded `server/discover`, classified
    /// modern or legacy.
    DiscoverReplyModern,
    DiscoverReplyLegacy,
}

const DISCOVER_REPLIES: [EventKind; 2] = [
    EventKind::DiscoverReplyModern,
    EventKind::DiscoverReplyLegacy,
];

/// The kinds of a response to the probe.
const RESPONSES_TO_PROBE: [EventKind; 4] = [
    EventKind::ResponseToProbeModern,
    EventKind::ResponseToProbeLegacy,
    EventKind::ResponseToProbeModernInit,
    EventKind::ResponseToProbeLegacyInit,
];

/// The kinds that exist only while an `initialize` is in flight.
const INIT_RESPONSES_TO_PROBE: [EventKind; 2] = [
    EventKind::ResponseToProbeModernInit,
    EventKind::ResponseToProbeLegacyInit,
];

/// The kinds that are the reply to, or the end of, the in-flight `initialize`.
const INIT_ENDS: [EventKind; 4] = [
    EventKind::InitReplyError,
    EventKind::InitReplyOk,
    EventKind::InitReplyBoth,
    EventKind::InitUnsent,
];

const EVENT_KINDS: [EventKind; 14] = [
    EventKind::NeedVerdict,
    EventKind::Traffic2025,
    EventKind::ResponseToProbeModern,
    EventKind::ResponseToProbeLegacy,
    EventKind::ResponseToProbeModernInit,
    EventKind::ResponseToProbeLegacyInit,
    EventKind::ResponseOther,
    EventKind::Deadline,
    EventKind::InitReplyError,
    EventKind::InitReplyOk,
    EventKind::InitReplyBoth,
    EventKind::InitUnsent,
    EventKind::DiscoverReplyModern,
    EventKind::DiscoverReplyLegacy,
];

/// `close()` drains `pending` under the lock, so a reply to the forwarded
/// `initialize` or `server/discover` can no longer be matched to it, nor an
/// `initialize` found unsent; the same drain ends the handshake in flight,
/// so no response arrives closed with one: these never arrive closed.
const NEVER_CLOSED: [EventKind; 8] = [
    EventKind::DiscoverReplyModern,
    EventKind::DiscoverReplyLegacy,
    EventKind::InitReplyError,
    EventKind::InitReplyOk,
    EventKind::InitReplyBoth,
    EventKind::InitUnsent,
    EventKind::ResponseToProbeModernInit,
    EventKind::ResponseToProbeLegacyInit,
];

fn state_kind(probe: &Probe) -> StateKind {
    match probe {
        Probe::Asking => StateKind::Asking,
        Probe::Silent { held: None } => StateKind::Silent,
        Probe::Silent { held: Some(_) } => StateKind::SilentHeld,
        Probe::Settled {
            verdict: Verdict::Modern { .. },
            unanswered: false,
        } => StateKind::SettledModern,
        Probe::Settled {
            verdict: Verdict::Legacy,
            unanswered: false,
        } => StateKind::SettledLegacy,
        Probe::Settled {
            verdict: Verdict::Modern { .. },
            unanswered: true,
        } => StateKind::SettledModernUnanswered,
        Probe::Settled {
            verdict: Verdict::Legacy,
            unanswered: true,
        } => StateKind::SettledLegacyUnanswered,
        Probe::Forced {
            verdict: Verdict::Modern { .. },
            refuted: false,
        } => StateKind::ForcedModern,
        Probe::Forced {
            verdict: Verdict::Legacy,
            refuted: false,
        } => StateKind::ForcedLegacy,
        Probe::Forced {
            verdict: Verdict::Modern { .. },
            refuted: true,
        } => StateKind::ForcedModernRefuted,
        Probe::Forced {
            verdict: Verdict::Legacy,
            refuted: true,
        } => StateKind::ForcedLegacyRefuted,
    }
}

fn event_kind(probe: &Probe, event: &EraEvent, init: bool) -> EventKind {
    match event {
        EraEvent::NeedVerdict => EventKind::NeedVerdict,
        EraEvent::Traffic2025 => EventKind::Traffic2025,
        EraEvent::Response { id, verdict } => {
            let ours = *id == PROBE_ID
                && match probe {
                    Probe::Settled { unanswered, .. } => *unanswered,
                    Probe::Asking | Probe::Silent { .. } => true,
                    Probe::Forced { .. } => false,
                };
            match (ours, matches!(verdict, Verdict::Modern { .. }), init) {
                (false, ..) => EventKind::ResponseOther,
                (true, true, false) => EventKind::ResponseToProbeModern,
                (true, false, false) => EventKind::ResponseToProbeLegacy,
                (true, true, true) => EventKind::ResponseToProbeModernInit,
                (true, false, true) => EventKind::ResponseToProbeLegacyInit,
            }
        }
        EraEvent::ProbeDeadline => EventKind::Deadline,
        EraEvent::InitReply { error, ok } => match (error.is_some(), ok) {
            (true, false) => EventKind::InitReplyError,
            (false, true) => EventKind::InitReplyOk,
            (true, true) => EventKind::InitReplyBoth,
            (false, false) => panic!("the shell never sends a reply with neither"),
        },
        EraEvent::InitUnsent => EventKind::InitUnsent,
        EraEvent::DiscoverReply { verdict } => match verdict {
            Verdict::Modern { .. } => EventKind::DiscoverReplyModern,
            Verdict::Legacy => EventKind::DiscoverReplyLegacy,
        },
    }
}

enum Entry {
    Row(Row),
    Trace(Trace),
    /// A cell no sequence of events can reach, and why.
    Impossible {
        state: StateKind,
        event: EventKind,
        why: &'static str,
    },
}

/// Every (state, event, closed) a row or trace runs through.
fn visited(entry: &Entry) -> Vec<(StateKind, EventKind, bool)> {
    match entry {
        Entry::Row(r) => vec![(
            state_kind(&r.start),
            event_kind(&r.start, &r.event, r.init),
            r.closed,
        )],
        Entry::Trace(t) => {
            let mut state = t.start.clone();
            let mut cells = Vec::new();
            for st in &t.steps {
                cells.push((
                    state_kind(&state),
                    event_kind(&state, &st.event, st.init),
                    st.closed,
                ));
                state = run(&state, st.event.clone(), &ctx_for(st.closed, st.init)).0;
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
        Entry::Impossible { state, event, .. } => format!("{state:?} x {event:?}"),
    }
}

fn row(
    name: &'static str,
    start: Probe,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Probe,
) -> Entry {
    Entry::Row(Row {
        name,
        start,
        closed: false,
        init: false,
        event,
        effects,
        end,
    })
}

fn closed_row(
    name: &'static str,
    start: Probe,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Probe,
) -> Entry {
    let Entry::Row(r) = row(name, start, event, effects, end) else {
        unreachable!()
    };
    Entry::Row(Row { closed: true, ..r })
}

/// A row whose event arrives while the first `initialize` is in flight.
fn init_row(
    name: &'static str,
    start: Probe,
    event: EraEvent,
    effects: Vec<EraEffect>,
    end: Probe,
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

/// An id that is not the probe's.
const OTHER_ID: u64 = PROBE_ID + 1;

fn asking() -> Probe {
    Probe::Asking
}

fn silent() -> Probe {
    Probe::Silent { held: None }
}

fn held(versions: &[&str]) -> Probe {
    Probe::Silent {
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
        unanswered: false,
    }
}

fn legacy() -> Probe {
    Probe::Settled {
        verdict: Verdict::Legacy,
        unanswered: false,
    }
}

fn modern_unanswered(versions: &[&str]) -> Probe {
    Probe::Settled {
        verdict: modern_v(versions),
        unanswered: true,
    }
}

fn legacy_unanswered() -> Probe {
    Probe::Settled {
        verdict: Verdict::Legacy,
        unanswered: true,
    }
}

/// What the v2 setting starts in, refuted or not.
fn forced_modern(refuted: bool) -> Probe {
    Probe::Forced {
        verdict: modern_v(M26),
        refuted,
    }
}

fn forced_legacy(refuted: bool) -> Probe {
    Probe::Forced {
        verdict: Verdict::Legacy,
        refuted,
    }
}

fn discovered(verdict: Verdict) -> EraEvent {
    EraEvent::DiscoverReply { verdict }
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

fn publish(verdict: Verdict) -> EraEffect {
    EraEffect::Publish { verdict }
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

/// A child set to MCP v1 rejected `initialize` naming only `versions`.
fn not_v1(versions: &[&str]) -> Vec<EraEffect> {
    vec![
        EraEffect::Version(McpVersion::NotV1),
        note(EraNote::NotV1 {
            supported: strs(versions),
        }),
    ]
}

fn stays_legacy(versions: &[&str]) -> EraEffect {
    note(EraNote::StaysLegacy {
        supported: strs(versions),
    })
}

fn v1() -> EraEffect {
    EraEffect::Version(McpVersion::V1)
}

fn v2() -> EraEffect {
    EraEffect::Version(McpVersion::V2)
}

fn refuse(versions: &[&str]) -> EraEffect {
    EraEffect::Refuse2025 {
        supported: strs(versions),
    }
}

fn deadline() -> EraEvent {
    EraEvent::ProbeDeadline
}

fn timeout_fx() -> Vec<EraEffect> {
    vec![
        publish(Verdict::Legacy),
        v1(),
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

/// One probe state of each kind, named, in [`STATE_KINDS`] order.
fn state_samples() -> [(&'static str, Probe); 11] {
    [
        ("asking", asking()),
        ("silent", silent()),
        ("silent_held", held(M26)),
        ("settled_modern", modern(M26)),
        ("settled_legacy", legacy()),
        ("settled_modern_unanswered", modern_unanswered(M26)),
        ("settled_legacy_unanswered", legacy_unanswered()),
        ("forced_modern", forced_modern(false)),
        ("forced_legacy", forced_legacy(false)),
        ("forced_modern_refuted", forced_modern(true)),
        ("forced_legacy_refuted", forced_legacy(true)),
    ]
}

fn named(prefix: &str, state: &str) -> &'static str {
    Box::leak(format!("{prefix}_{state}").into_boxed_str())
}

/// A row for `event` in every probe state, which it never changes; `effects`
/// says what the event does there.
fn in_every_state(
    prefix: &str,
    event: EraEvent,
    effects: impl Fn(&Probe) -> Vec<EraEffect>,
) -> Vec<Entry> {
    state_samples()
        .into_iter()
        .map(|(state, probe)| {
            let fx = effects(&probe);
            row(
                named(prefix, state),
                probe.clone(),
                event.clone(),
                fx,
                probe,
            )
        })
        .collect()
}

fn section_need_verdict() -> Vec<Entry> {
    use EraEffect::{Answer, Unavailable, Wait};
    // A 2026 request and a 2025 `initialize` ask the same question: only an
    // asking probe is waited for, a silent one is MCP v1 for now, and a
    // settled or forced one answers from its verdict.
    let mut entries = in_every_state(
        "a_2026_request_or_an_initialize",
        EraEvent::NeedVerdict,
        |p| match p {
            Probe::Asking => vec![Wait],
            Probe::Silent { .. } => vec![Answer(Verdict::Legacy)],
            Probe::Settled { verdict, .. } | Probe::Forced { verdict, .. } => {
                vec![Answer(verdict.clone())]
            }
        },
    );
    entries.extend([
        closed_row(
            "closed_asking_is_unavailable",
            asking(),
            EraEvent::NeedVerdict,
            vec![Unavailable],
            asking(),
        ),
        closed_row(
            "closed_silent_is_unavailable",
            silent(),
            EraEvent::NeedVerdict,
            vec![Unavailable],
            silent(),
        ),
        closed_row(
            "closed_forced_is_unavailable",
            forced_modern(false),
            EraEvent::NeedVerdict,
            vec![Unavailable],
            forced_modern(false),
        ),
    ]);
    entries
}

fn section_traffic() -> Vec<Entry> {
    // 2025 traffic that does not wait for the verdict is refused only by a
    // process whose verdict is MCP v2, with that verdict's versions.
    let mut entries = in_every_state("traffic_2025", EraEvent::Traffic2025, |p| match p {
        Probe::Settled {
            verdict: Verdict::Modern { supported },
            ..
        }
        | Probe::Forced {
            verdict: Verdict::Modern { supported },
            ..
        } => vec![EraEffect::Refuse2025 {
            supported: supported.clone(),
        }],
        _ => Vec::new(),
    });
    entries.extend([
        row(
            "traffic_2025_names_the_later_versions_too",
            modern(M27),
            EraEvent::Traffic2025,
            vec![refuse(M27)],
            modern(M27),
        ),
        closed_row(
            "closed_does_not_change_the_gate",
            modern(M26),
            EraEvent::Traffic2025,
            vec![refuse(M26)],
            modern(M26),
        ),
    ]);
    entries
}

fn section_responses() -> Vec<Entry> {
    let several = modern_v(M27);
    vec![
        row(
            "probe_answered_modern",
            asking(),
            resp(PROBE_ID, modern_v(M26)),
            vec![publish(modern_v(M26)), v2(), said(modern_v(M26))],
            modern(M26),
        ),
        row(
            "probe_answered_modern_with_several_versions",
            asking(),
            resp(PROBE_ID, several.clone()),
            vec![publish(several.clone()), v2(), said(several)],
            modern(M27),
        ),
        row(
            "probe_answered_legacy",
            asking(),
            resp(PROBE_ID, Verdict::Legacy),
            vec![publish(Verdict::Legacy), v1(), said(Verdict::Legacy)],
            legacy(),
        ),
        init_row(
            "a_child_that_answers_the_probe_twice_modern_then_legacy_while_initialize_is_in_flight",
            held(M26),
            resp(PROBE_ID, Verdict::Legacy),
            vec![said(Verdict::Legacy)],
            legacy(),
        ),
        init_row(
            "silent_probe_answered_legacy_while_initialize_is_in_flight",
            silent(),
            resp(PROBE_ID, Verdict::Legacy),
            vec![said(Verdict::Legacy)],
            legacy(),
        ),
        row(
            "silent_probe_answered_modern_late_upgrades",
            silent(),
            resp(PROBE_ID, modern_v(M26)),
            vec![v2(), late_note(M26)],
            modern(M26),
        ),
        row(
            "silent_probe_answered_modern_late_with_several_versions",
            silent(),
            resp(PROBE_ID, modern_v(M27)),
            vec![v2(), late_note(M27)],
            modern(M27),
        ),
        row(
            "silent_probe_answered_legacy_late_settles_legacy",
            silent(),
            resp(PROBE_ID, Verdict::Legacy),
            vec![said(Verdict::Legacy)],
            legacy(),
        ),
        init_row(
            "silent_probe_answered_modern_while_initialize_is_in_flight_is_held",
            silent(),
            resp(PROBE_ID, modern_v(M26)),
            vec![],
            held(M26),
        ),
        init_row(
            "a_child_that_answers_the_probe_twice_modern_again_replaces_the_held_list",
            held(M26),
            resp(PROBE_ID, modern_v(M27)),
            vec![],
            held(M27),
        ),
        closed_row(
            "closed_a_child_that_answers_the_probe_twice_modern_then_modern_settles_modern",
            held(M26),
            resp(PROBE_ID, modern_v(M27)),
            vec![late_note(M27)],
            modern(M27),
        ),
        closed_row(
            "closed_a_child_that_answers_the_probe_twice_modern_then_legacy_settles_legacy",
            held(M26),
            resp(PROBE_ID, Verdict::Legacy),
            vec![said(Verdict::Legacy)],
            legacy(),
        ),
        row(
            "late_modern_after_an_ok_initialize_stays_legacy_with_one_note",
            legacy_unanswered(),
            resp(PROBE_ID, modern_v(M26)),
            vec![stays_legacy(M26)],
            legacy(),
        ),
        row(
            "late_legacy_after_an_ok_initialize_is_silent",
            legacy_unanswered(),
            resp(PROBE_ID, Verdict::Legacy),
            vec![],
            legacy(),
        ),
        row(
            "late_modern_after_a_modern_rejection_is_silent",
            modern_unanswered(M26),
            resp(PROBE_ID, modern_v(M26)),
            vec![],
            modern(M26),
        ),
        row(
            "late_legacy_after_a_modern_rejection_is_silent",
            modern_unanswered(M26),
            resp(PROBE_ID, Verdict::Legacy),
            vec![],
            modern(M26),
        ),
        // ... and reports no version for a child that is gone or going.
        closed_row(
            "closed_bridge_still_takes_a_probe_answer",
            asking(),
            resp(PROBE_ID, modern_v(M26)),
            vec![publish(modern_v(M26)), said(modern_v(M26))],
            modern(M26),
        ),
        closed_row(
            "closed_bridge_still_takes_a_legacy_probe_answer",
            asking(),
            resp(PROBE_ID, Verdict::Legacy),
            vec![publish(Verdict::Legacy), said(Verdict::Legacy)],
            legacy(),
        ),
        closed_row(
            "closed_bridge_still_does_not_take_other_ids_for_probes",
            asking(),
            resp(OTHER_ID, modern_v(M26)),
            vec![EraEffect::NotAProbe],
            asking(),
        ),
    ]
    .into_iter()
    .chain(in_every_state(
        "other_id_is_not_a_probe",
        resp(OTHER_ID, modern_v(M26)),
        |_| vec![EraEffect::NotAProbe],
    ))
    .collect()
}

fn section_deadline() -> Vec<Entry> {
    let mut entries = vec![
        row(
            "probe_silent_serves_legacy_for_now",
            asking(),
            deadline(),
            timeout_fx(),
            silent(),
        ),
        closed_row(
            "closed_probe_timer_does_nothing",
            asking(),
            deadline(),
            vec![],
            asking(),
        ),
        closed_row(
            "closed_old_timer_does_nothing",
            modern(M26),
            deadline(),
            vec![],
            modern(M26),
        ),
    ];
    // An answer that came before the deadline settled the probe.
    for (state, probe) in [
        ("settled_modern", modern(M26)),
        ("settled_legacy", legacy()),
    ] {
        entries.push(row(
            named("deadline_after_the_answer_changes_nothing", state),
            probe.clone(),
            deadline(),
            vec![],
            probe,
        ));
    }
    entries
}

/// What an `initialize` reply or unsent end does where an `initialize` can be
/// in flight: to a silent child, with or without a held answer, and to a
/// child settled MCP v1 (which it never changes).
fn section_init() -> Vec<Entry> {
    let float = || json!({"code": -32601.0, "message": "Method not found"});
    let non_string = || json!({"code": -32601, "data": {"supported": ["2026-07-28", 5]}});
    let not_a_date = || json!({"code": -32601, "data": {"supported": ["2026-07-28", "draft"]}});
    let empty = || json!({"code": -32601, "data": {"supported": []}});
    let mut entries = vec![
        // A silent child: a success shows it speaks MCP v1.
        row(
            "success_settles_a_silent_child_legacy_and_remembers_the_probe",
            silent(),
            accepted(),
            vec![said(Verdict::Legacy)],
            legacy_unanswered(),
        ),
        row(
            "reply_with_both_settles_a_silent_child_legacy",
            silent(),
            error_and_result(rej_modern()),
            vec![said(Verdict::Legacy)],
            legacy_unanswered(),
        ),
        // ... a rejection naming only 2026 versions shows it speaks MCP v2.
        row(
            "rejection_naming_2026_settles_a_silent_child_modern",
            silent(),
            rejected(rej_modern()),
            vec![v2(), said(modern_v(M26))],
            modern_unanswered(M26),
        ),
        row(
            "rejection_naming_several_2026_versions_settles_a_silent_child_modern",
            silent(),
            rejected(rej_modern_several()),
            vec![v2(), said(modern_v(M27))],
            modern_unanswered(M27),
        ),
        // ... any other rejection shows nothing.
        row(
            "bare_rejection_leaves_a_silent_child_silent",
            silent(),
            rejected(rej_bare()),
            vec![],
            silent(),
        ),
        row(
            "float_rejection_leaves_a_silent_child_silent",
            silent(),
            rejected(float()),
            vec![],
            silent(),
        ),
        row(
            "other_rejection_leaves_a_silent_child_silent",
            silent(),
            rejected(rej_other()),
            vec![],
            silent(),
        ),
        row(
            "rejection_listing_a_2025_version_leaves_a_silent_child_silent",
            silent(),
            rejected(rej_legacy_list()),
            vec![],
            silent(),
        ),
        row(
            "rejection_naming_both_eras_leaves_a_silent_child_silent",
            silent(),
            rejected(rej_dual()),
            vec![],
            silent(),
        ),
        row(
            "rejection_with_a_non_string_version_leaves_a_silent_child_silent",
            silent(),
            rejected(non_string()),
            vec![],
            silent(),
        ),
        row(
            "rejection_with_a_non_date_version_leaves_a_silent_child_silent",
            silent(),
            rejected(not_a_date()),
            vec![],
            silent(),
        ),
        row(
            "rejection_with_an_empty_list_leaves_a_silent_child_silent",
            silent(),
            rejected(empty()),
            vec![],
            silent(),
        ),
        // A held modern answer.
        row(
            "success_after_a_held_answer_stays_legacy_noting_the_verdict_then_the_answer",
            held(M26),
            accepted(),
            vec![said(Verdict::Legacy), stays_legacy(M26)],
            legacy(),
        ),
        row(
            "reply_with_both_after_a_held_answer_stays_legacy",
            held(M26),
            error_and_result(rej_bare()),
            vec![said(Verdict::Legacy), stays_legacy(M26)],
            legacy(),
        ),
        row(
            "bare_rejection_after_a_held_answer_settles_modern",
            held(M27),
            rejected(rej_bare()),
            vec![v2(), late_note(M27)],
            modern(M27),
        ),
        row(
            "other_rejection_after_a_held_answer_settles_modern",
            held(M26),
            rejected(rej_other()),
            vec![v2(), late_note(M26)],
            modern(M26),
        ),
        row(
            "rejection_naming_both_eras_after_a_held_answer_settles_modern",
            held(M26),
            rejected(rej_dual()),
            vec![v2(), late_note(M26)],
            modern(M26),
        ),
        row(
            "rejection_naming_2026_after_a_held_answer_settles_modern_on_its_list",
            held(M26),
            rejected(rej_modern_several()),
            vec![v2(), late_note(M27)],
            modern(M27),
        ),
        // An `initialize` that never reached the child settles a held answer
        // and changes nothing else.
        row(
            "initialize_unsent_settles_a_held_answer",
            held(M26),
            EraEvent::InitUnsent,
            vec![v2(), late_note(M26)],
            modern(M26),
        ),
        row(
            "initialize_unsent_leaves_a_silent_child_silent",
            silent(),
            EraEvent::InitUnsent,
            vec![],
            silent(),
        ),
        row(
            "initialize_unsent_leaves_a_legacy_verdict",
            legacy(),
            EraEvent::InitUnsent,
            vec![],
            legacy(),
        ),
    ];
    // A verdict that was answered never flips.
    for (what, event) in [
        ("error", rejected(rej_modern())),
        ("ok", accepted()),
        ("both", error_and_result(rej_modern())),
    ] {
        entries.push(row(
            named(&format!("initialize_{what}_never_flips"), "settled_legacy"),
            legacy(),
            event,
            vec![],
            legacy(),
        ));
    }
    entries
}

/// An `initialize` to a child set to MCP v1: its reply never changes the
/// verdict; a rejection naming only 2026 versions is reported once.
fn section_forced_init() -> Vec<Entry> {
    let mut entries = vec![
        row(
            "rejection_naming_2026_reports_a_forced_v1_child_does_not_speak_v1",
            forced_legacy(false),
            rejected(rej_modern()),
            not_v1(M26),
            forced_legacy(true),
        ),
        row(
            "rejection_naming_several_2026_versions_reports_it_too",
            forced_legacy(false),
            rejected(rej_modern_several()),
            not_v1(&["2026-07-28", "2027-01-15"]),
            forced_legacy(true),
        ),
    ];
    for (what, error) in [
        ("bare", rej_bare()),
        ("both_eras", rej_dual()),
        ("legacy_list", rej_legacy_list()),
    ] {
        entries.push(row(
            named("rejection_shows_nothing_on_a_forced_v1_child", what),
            forced_legacy(false),
            rejected(error),
            vec![],
            forced_legacy(false),
        ));
    }
    for (state, probe) in [
        ("forced_legacy", forced_legacy(false)),
        ("forced_legacy_refuted", forced_legacy(true)),
    ] {
        for (what, event) in [
            ("ok", accepted()),
            ("both", error_and_result(rej_modern())),
            ("unsent", EraEvent::InitUnsent),
        ] {
            entries.push(row(
                named(&format!("initialize_{what}_changes_nothing"), state),
                probe.clone(),
                event,
                vec![],
                probe.clone(),
            ));
        }
    }
    entries.push(row(
        "a_second_rejection_naming_2026_is_not_reported_again",
        forced_legacy(true),
        rejected(rej_modern()),
        vec![],
        forced_legacy(true),
    ));
    entries
}

/// The reply to a client's `server/discover`, which only an MCP v2 verdict
/// forwards: noted once on a child set to MCP v2 that answers it as one
/// that does not speak it, and nothing anywhere else.
fn section_discover() -> Vec<Entry> {
    let mut entries = vec![row(
        "a_forced_v2_child_answering_a_discover_as_v1_is_noted",
        forced_modern(false),
        discovered(Verdict::Legacy),
        vec![note(EraNote::NotV2)],
        forced_modern(true),
    )];
    for (state, probe, verdicts) in [
        ("forced_modern", forced_modern(false), vec![modern_v(M26)]),
        (
            "forced_modern_refuted",
            forced_modern(true),
            vec![modern_v(M26), Verdict::Legacy],
        ),
        (
            "settled_modern",
            modern(M26),
            vec![modern_v(M26), Verdict::Legacy],
        ),
        (
            "settled_modern_unanswered",
            modern_unanswered(M26),
            vec![modern_v(M26), Verdict::Legacy],
        ),
    ] {
        for verdict in verdicts {
            let what = match verdict {
                Verdict::Modern { .. } => "modern",
                Verdict::Legacy => "legacy",
            };
            entries.push(row(
                named(&format!("a_{what}_discover_reply_changes_nothing"), state),
                probe.clone(),
                discovered(verdict),
                vec![],
                probe.clone(),
            ));
        }
    }
    entries
}

fn trace(name: &'static str, start: Probe, steps: Vec<Step>, end: Probe) -> Entry {
    Entry::Trace(Trace {
        name,
        start,
        steps,
        end,
    })
}

fn section_traces() -> Vec<Entry> {
    use EraEffect::{Answer, Refuse2025, Wait};
    use EraEvent::{NeedVerdict, Traffic2025};

    let waiters_at_the_deadline = trace(
        "a_2026_request_and_an_initialize_waiting_at_the_deadline_are_answered_legacy",
        asking(),
        vec![
            go(NeedVerdict, vec![Wait]),
            go(NeedVerdict, vec![Wait]),
            go(deadline(), timeout_fx()),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(Traffic2025, vec![]),
        ],
        silent(),
    );

    let initialize_meets_v2 = trace(
        "an_initialize_that_waited_for_a_v2_answer_finds_2025_traffic_refused",
        asking(),
        vec![
            go(NeedVerdict, vec![Wait]),
            go(Traffic2025, vec![]),
            go(
                resp(PROBE_ID, modern_v(M26)),
                vec![publish(modern_v(M26)), v2(), said(modern_v(M26))],
            ),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
            go(
                Traffic2025,
                vec![Refuse2025 {
                    supported: strs(M26),
                }],
            ),
        ],
        modern(M26),
    );

    let late_modern = trace(
        "silent_probe_then_late_modern_answer_upgrades",
        asking(),
        vec![
            go(NeedVerdict, vec![Wait]),
            go(deadline(), timeout_fx()),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(resp(PROBE_ID, modern_v(M26)), vec![v2(), late_note(M26)]),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
            go(
                Traffic2025,
                vec![Refuse2025 {
                    supported: strs(M26),
                }],
            ),
        ],
        modern(M26),
    );

    let held_then_success = trace(
        "held_answer_then_successful_initialize_stays_legacy_noting_the_verdict_then_the_answer",
        asking(),
        vec![
            go(deadline(), timeout_fx()),
            go_init(resp(PROBE_ID, modern_v(M26)), vec![]),
            go_init(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(accepted(), vec![said(Verdict::Legacy), stays_legacy(M26)]),
            go(resp(PROBE_ID, modern_v(M26)), vec![EraEffect::NotAProbe]),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
        ],
        legacy(),
    );

    let held_then_failure = trace(
        "held_answer_then_failed_initialize_becomes_modern",
        asking(),
        vec![
            go(deadline(), timeout_fx()),
            go_init(resp(PROBE_ID, modern_v(M26)), vec![]),
            go(rejected(rej_bare()), vec![v2(), late_note(M26)]),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
        ],
        modern(M26),
    );

    let success_then_late = trace(
        "successful_initialize_then_late_modern_answer_notes_the_verdict_then_the_answer",
        asking(),
        vec![
            go(deadline(), timeout_fx()),
            go(accepted(), vec![said(Verdict::Legacy)]),
            go(resp(PROBE_ID, modern_v(M26)), vec![stays_legacy(M26)]),
            go(resp(PROBE_ID, modern_v(M26)), vec![EraEffect::NotAProbe]),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
        ],
        legacy(),
    );

    let rejection_flips = trace(
        "a_modern_rejection_flips_a_silent_child_and_a_late_answer_is_quiet",
        asking(),
        vec![
            go(deadline(), timeout_fx()),
            go(rejected(rej_modern()), vec![v2(), said(modern_v(M26))]),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
            go(resp(PROBE_ID, modern_v(M26)), vec![]),
            go(resp(PROBE_ID, modern_v(M26)), vec![EraEffect::NotAProbe]),
        ],
        modern(M26),
    );

    let held_then_unsent = trace(
        "held_answer_then_an_initialize_that_never_reaches_the_child_becomes_modern",
        asking(),
        vec![
            go(deadline(), timeout_fx()),
            go_init(resp(PROBE_ID, modern_v(M26)), vec![]),
            go(EraEvent::InitUnsent, vec![v2(), late_note(M26)]),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
            go(resp(PROBE_ID, modern_v(M26)), vec![EraEffect::NotAProbe]),
        ],
        modern(M26),
    );

    let forced_v1 = trace(
        "a_child_set_to_v1_that_rejects_initialize_as_2026_only_stays_v1_reported_once",
        start(VersionChoice::V1),
        vec![
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(Traffic2025, vec![]),
            go(rejected(rej_modern()), not_v1(M26)),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(rejected(rej_modern()), vec![]),
            go(resp(PROBE_ID, modern_v(M26)), vec![EraEffect::NotAProbe]),
        ],
        forced_legacy(true),
    );

    let forced_v2 = trace(
        "a_child_set_to_v2_refuses_2025_traffic_and_a_v1_discover_reply_is_noted_once",
        start(VersionChoice::V2),
        vec![
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
            go(
                Traffic2025,
                vec![Refuse2025 {
                    supported: strs(M26),
                }],
            ),
            go(discovered(modern_v(M26)), vec![]),
            go(discovered(Verdict::Legacy), vec![note(EraNote::NotV2)]),
            go(discovered(Verdict::Legacy), vec![]),
            go(resp(PROBE_ID, Verdict::Legacy), vec![EraEffect::NotAProbe]),
        ],
        forced_modern(true),
    );

    vec![
        forced_v1,
        forced_v2,
        waiters_at_the_deadline,
        initialize_meets_v2,
        held_then_unsent,
        late_modern,
        held_then_success,
        held_then_failure,
        success_then_late,
        rejection_flips,
    ]
}

fn section_impossible() -> Vec<Entry> {
    use EventKind::*;
    use StateKind::*;
    const NO_PROBE: &str = "`unanswered` is false only once the probe has answered, and a second answer to it is `ResponseOther`";
    const FIRES_ONCE: &str = "the one deadline is armed at construction: it finds the probe still asking, or arrives after an answer settled it; silent and unanswered states exist only after it fired";
    const NO_INIT_YET: &str = "an `initialize` is forwarded only after the verdict exists, and the probe stops asking when it does";
    const NO_INIT_TO_V2: &str = "an `initialize` is never forwarded to an MCP v2 verdict, and the one that settled it has already been answered";
    const NO_INIT_AFTER_OK: &str = "settled-legacy and unanswered is made only by a successful `initialize`, after which the handshake is done for good: none is in flight, replies or goes unsent";
    const NO_PROBE_SENT: &str = "under the setting no probe is sent and no deadline armed: a response with the probe's id is `ResponseOther`";
    const NO_DISCOVER_YET: &str = "a client's `server/discover` waits for the verdict, and the probe stops asking when it has one";
    const NO_DISCOVER_TO_V1: &str = "a client's `server/discover` is forwarded only on an MCP v2 verdict; MCP v1, for now or for good, refuses it";
    let mut cells = Vec::new();
    for state in FORCED {
        for event in RESPONSES_TO_PROBE {
            cells.push((event, state, NO_PROBE_SENT));
        }
        cells.push((Deadline, state, NO_PROBE_SENT));
    }
    for event in INIT_ENDS {
        cells.push((event, ForcedModern, NO_INIT_TO_V2));
        cells.push((event, ForcedModernRefuted, NO_INIT_TO_V2));
    }
    for event in DISCOVER_REPLIES {
        cells.push((event, Asking, NO_DISCOVER_YET));
        for state in [
            Silent,
            SilentHeld,
            SettledLegacy,
            SettledLegacyUnanswered,
            ForcedLegacy,
            ForcedLegacyRefuted,
        ] {
            cells.push((event, state, NO_DISCOVER_TO_V1));
        }
    }
    for event in RESPONSES_TO_PROBE {
        for state in [SettledModern, SettledLegacy] {
            cells.push((event, state, NO_PROBE));
        }
    }
    for event in INIT_RESPONSES_TO_PROBE.into_iter().chain(INIT_ENDS) {
        cells.push((event, Asking, NO_INIT_YET));
        cells.push((event, SettledLegacyUnanswered, NO_INIT_AFTER_OK));
        cells.push((event, SettledModernUnanswered, NO_INIT_TO_V2));
    }
    for event in INIT_ENDS {
        cells.push((event, SettledModern, NO_INIT_TO_V2));
    }
    for state in [
        Silent,
        SilentHeld,
        SettledModernUnanswered,
        SettledLegacyUnanswered,
    ] {
        cells.push((Deadline, state, FIRES_ONCE));
    }
    cells
        .into_iter()
        .map(|(event, state, why)| Entry::Impossible { state, event, why })
        .collect()
}

fn table() -> Vec<Entry> {
    let mut all = Vec::new();
    all.extend(section_traces());
    all.extend(section_impossible());
    all.extend(section_need_verdict());
    all.extend(section_traffic());
    all.extend(section_responses());
    all.extend(section_deadline());
    all.extend(section_init());
    all.extend(section_forced_init());
    all.extend(section_discover());
    all
}

fn check_row(r: &Row) -> Option<String> {
    let (end, fx) = run(&r.start, r.event.clone(), &ctx_for(r.closed, r.init));
    mismatch(r.name, &fx, &r.effects, &end, &r.end)
}

fn check_trace(t: &Trace) -> Option<String> {
    let mut state = t.start.clone();
    for (n, st) in t.steps.iter().enumerate() {
        let (next, fx) = run(&state, st.event.clone(), &ctx_for(st.closed, st.init));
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
    end: &Probe,
    want_end: &Probe,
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

/// Along every trace the version reported changes at most twice (MCP v1 at
/// the deadline, then MCP v2 once) and is never reported twice in a row.
#[test]
fn traces_report_each_version_once() {
    for entry in table() {
        let Entry::Trace(t) = entry else { continue };
        let versions: Vec<McpVersion> = t
            .steps
            .iter()
            .flat_map(|s| &s.effects)
            .filter_map(|e| match e {
                EraEffect::Version(v) => Some(*v),
                _ => None,
            })
            .collect();
        assert!(
            versions.len() <= 2 && versions.windows(2).all(|w| w[0] != w[1]),
            "{}: {versions:?}",
            t.name
        );
    }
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

    let mut ran: Vec<(StateKind, EventKind)> = Vec::new();
    let mut closed: Vec<EventKind> = Vec::new();
    for (state, event, was_closed) in entries.iter().flat_map(visited) {
        ran.push((state, event));
        if was_closed {
            closed.push(event);
        }
    }
    let impossible: Vec<(StateKind, EventKind, &str)> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Impossible { state, event, why } => Some((*state, *event, *why)),
            _ => None,
        })
        .collect();
    let is_impossible = |state, event| {
        impossible
            .iter()
            .any(|(s, e, _)| (*s, *e) == (state, event))
    };

    let mut problems = Vec::new();
    for state in STATE_KINDS {
        for event in EVENT_KINDS {
            match (ran.contains(&(state, event)), is_impossible(state, event)) {
                (false, false) => problems.push(format!("{state:?} x {event:?} has no entry")),
                (true, true) => {
                    problems.push(format!("{state:?} x {event:?} is both run and impossible"));
                }
                _ => {}
            }
        }
    }
    for event in EVENT_KINDS {
        let unreachable = STATE_KINDS.iter().all(|&s| is_impossible(s, event));
        if !NEVER_CLOSED.contains(&event) && !unreachable && !closed.contains(&event) {
            problems.push(format!("{event:?} has no closed entry"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert!(impossible.iter().all(|(_, _, why)| !why.is_empty()));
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
    assert_eq!(
        EraNote::NotV2.text(),
        "This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings."
    );
    assert_eq!(
        EraNote::NotV1 {
            supported: strs(M26)
        }
        .text(),
        "This server is set to MCP v1, but it does not speak it: it accepts only MCP v2 (protocol 2026-07-28). Set its MCP version to Automatic in Settings."
    );
    assert_eq!(
        EraNote::NotV1 {
            supported: strs(&["2026-07-28", "2027-01-15"])
        }
        .text(),
        "This server is set to MCP v1, but it does not speak it: it accepts only MCP v2 (protocols 2026-07-28, 2027-01-15). Set its MCP version to Automatic in Settings."
    );
}

#[test]
fn the_setting_picks_the_start() {
    assert_eq!(start(VersionChoice::Automatic), asking());
    assert_eq!(start(VersionChoice::V1), forced_legacy(false));
    assert_eq!(start(VersionChoice::V2), forced_modern(false));
}
