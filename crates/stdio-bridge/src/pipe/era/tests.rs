use serde_json::json;

use super::*;

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

fn ctx_for(closed: bool, init_in_flight: bool, next: Option<Question>) -> EraCtx {
    EraCtx {
        closed,
        probe_timeout: PROBE_TIMEOUT,
        init_in_flight,
        next,
    }
}

/// What is left to ask after `fx`, if it was `next` before.
fn next_after(next: Option<Question>, fx: &[EraEffect]) -> Option<Question> {
    let asked = fx.iter().find_map(|e| match e {
        EraEffect::Ask(question) => Some(*question),
        _ => None,
    });
    match asked {
        None => next,
        Some(Question::Initialize) => Some(Question::PlainInitialize),
        Some(Question::PlainInitialize) => Some(Question::Discover),
        Some(Question::Discover) => None,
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
    next: Option<Question>,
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
    Undecided,
    Initializing,
    Discovering,
    Silent,
    SettledModern,
    SettledLegacy,
    /// The setting said MCP v2, or MCP v1, from the start.
    ForcedModern,
    ForcedLegacy,
    /// The same, after the child showed it does not speak that version.
    ForcedModernRefuted,
    ForcedLegacyRefuted,
}

const STATE_KINDS: [StateKind; 10] = [
    StateKind::Undecided,
    StateKind::Initializing,
    StateKind::Discovering,
    StateKind::Silent,
    StateKind::SettledModern,
    StateKind::SettledLegacy,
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
    /// An undecided child, with a client's `initialize` in flight.
    NeedVerdictInit,
    Initialize,
    Traffic2025,
    /// The id is [`PROBE_ID`] and the state still takes the probe's answer;
    /// the verdict is modern or legacy.
    ResponseToProbeModern,
    ResponseToProbeLegacy,
    ResponseOther,
    Deadline,
    /// The reply to the bridge's own `initialize`, which a client joined: a
    /// success naming a 2025 or a 2026 version, a rejection naming only 2026
    /// ones or a 2025 one, or any other.
    JoinedOk,
    JoinedOkModern,
    JoinedRejectedModern,
    JoinedRejectedLegacy,
    JoinedRejected,
    /// The same, to a client's, or to the bridge's own with nobody joined.
    InitOk,
    InitOkModern,
    InitRejectedModern,
    InitRejectedLegacy,
    InitRejected,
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
const RESPONSES_TO_PROBE: [EventKind; 2] = [
    EventKind::ResponseToProbeModern,
    EventKind::ResponseToProbeLegacy,
];

const JOINED_REPLIES: [EventKind; 5] = [
    EventKind::JoinedOk,
    EventKind::JoinedOkModern,
    EventKind::JoinedRejectedModern,
    EventKind::JoinedRejectedLegacy,
    EventKind::JoinedRejected,
];

/// The kinds that are the reply to, or the end of, an `initialize` in flight
/// that no client joined, or that is a client's.
const INIT_ENDS: [EventKind; 6] = [
    EventKind::InitOk,
    EventKind::InitOkModern,
    EventKind::InitRejectedModern,
    EventKind::InitRejectedLegacy,
    EventKind::InitRejected,
    EventKind::InitUnsent,
];

const EVENT_KINDS: [EventKind; 21] = [
    EventKind::NeedVerdict,
    EventKind::NeedVerdictInit,
    EventKind::Initialize,
    EventKind::Traffic2025,
    EventKind::ResponseToProbeModern,
    EventKind::ResponseToProbeLegacy,
    EventKind::ResponseOther,
    EventKind::Deadline,
    EventKind::JoinedOk,
    EventKind::JoinedOkModern,
    EventKind::JoinedRejectedModern,
    EventKind::JoinedRejectedLegacy,
    EventKind::JoinedRejected,
    EventKind::InitOk,
    EventKind::InitOkModern,
    EventKind::InitRejectedModern,
    EventKind::InitRejectedLegacy,
    EventKind::InitRejected,
    EventKind::InitUnsent,
    EventKind::DiscoverReplyModern,
    EventKind::DiscoverReplyLegacy,
];

/// `close()` drains `pending` under the lock, so a reply to an `initialize`
/// or a forwarded `server/discover` can no longer be matched to it, nor an
/// `initialize` found unsent; the same drain ends the handshake in flight,
/// so nothing arrives closed with one. A client's `initialize` to a closed
/// bridge is answered before it gets here. These never arrive closed.
fn never_closed(event: EventKind) -> bool {
    matches!(event, EventKind::NeedVerdictInit | EventKind::Initialize)
        || JOINED_REPLIES.contains(&event)
        || INIT_ENDS.contains(&event)
        || DISCOVER_REPLIES.contains(&event)
}

fn state_kind(probe: &Probe) -> StateKind {
    match probe {
        Probe::Undecided => StateKind::Undecided,
        Probe::Initializing => StateKind::Initializing,
        Probe::Discovering => StateKind::Discovering,
        Probe::Silent => StateKind::Silent,
        Probe::Settled(Verdict::Modern { .. }) => StateKind::SettledModern,
        Probe::Settled(Verdict::Legacy) => StateKind::SettledLegacy,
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
        EraEvent::NeedVerdict if init && *probe == Probe::Undecided => EventKind::NeedVerdictInit,
        EraEvent::NeedVerdict => EventKind::NeedVerdict,
        EraEvent::Initialize => EventKind::Initialize,
        EraEvent::Traffic2025 => EventKind::Traffic2025,
        EraEvent::Response { id, verdict } => {
            let ours = *id == PROBE_ID && matches!(probe, Probe::Discovering | Probe::Silent);
            match (ours, matches!(verdict, Verdict::Modern { .. })) {
                (false, _) => EventKind::ResponseOther,
                (true, true) => EventKind::ResponseToProbeModern,
                (true, false) => EventKind::ResponseToProbeLegacy,
            }
        }
        EraEvent::ProbeDeadline => EventKind::Deadline,
        EraEvent::InitReply {
            result,
            error,
            joined,
        } => {
            let shown = classify_init(result.as_ref(), error.as_ref());
            match (joined, result.is_some(), shown) {
                (true, true, Some(Verdict::Legacy)) => EventKind::JoinedOk,
                (true, true, _) => EventKind::JoinedOkModern,
                (true, false, Some(Verdict::Modern { .. })) => EventKind::JoinedRejectedModern,
                (true, false, Some(Verdict::Legacy)) => EventKind::JoinedRejectedLegacy,
                (true, false, None) => EventKind::JoinedRejected,
                (false, true, Some(Verdict::Legacy)) => EventKind::InitOk,
                (false, true, _) => EventKind::InitOkModern,
                (false, false, Some(Verdict::Modern { .. })) => EventKind::InitRejectedModern,
                (false, false, Some(Verdict::Legacy)) => EventKind::InitRejectedLegacy,
                (false, false, None) => EventKind::InitRejected,
            }
        }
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
            let mut next = Some(Question::Initialize);
            let mut cells = Vec::new();
            for st in &t.steps {
                cells.push((
                    state_kind(&state),
                    event_kind(&state, &st.event, st.init),
                    st.closed,
                ));
                let ctx = ctx_for(st.closed, st.init, next);
                let (end, fx) = run(&state, st.event.clone(), &ctx);
                state = end;
                next = next_after(next, &fx);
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
        next: Some(Question::Initialize),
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

/// A row whose event arrives while an `initialize` is in flight.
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

/// `entry`, a row, with `next` as the first question not asked yet.
fn with_next(next: Option<Question>, entry: Entry) -> Entry {
    let Entry::Row(r) = entry else { unreachable!() };
    Entry::Row(Row { next, ..r })
}

fn go(event: EraEvent, effects: Vec<EraEffect>) -> Step {
    Step {
        closed: false,
        init: false,
        event,
        effects,
    }
}

/// A step that arrives while an `initialize` is in flight.
fn go_init(event: EraEvent, effects: Vec<EraEffect>) -> Step {
    Step {
        init: true,
        ..go(event, effects)
    }
}

/// An id that is not the probe's.
const OTHER_ID: u64 = PROBE_ID + 1;

fn strs(versions: &[&str]) -> Vec<String> {
    versions.iter().map(|v| (*v).to_owned()).collect()
}

fn modern_v(versions: &[&str]) -> Verdict {
    Verdict::Modern {
        supported: strs(versions),
    }
}

fn modern(versions: &[&str]) -> Probe {
    Probe::Settled(modern_v(versions))
}

fn legacy() -> Probe {
    Probe::Settled(Verdict::Legacy)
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

fn resp(id: u64, verdict: Verdict) -> EraEvent {
    EraEvent::Response { id, verdict }
}

fn note(n: EraNote) -> EraEffect {
    EraEffect::Note(n)
}

/// What an answer that decides the verdict does.
fn settled(v: Verdict) -> Vec<EraEffect> {
    vec![
        EraEffect::Version(v.version()),
        note(EraNote::Verdict(v)),
        EraEffect::Wake,
    ]
}

/// The same for a silent child that turns out to speak `versions`.
fn settled_late(versions: &[&str]) -> Vec<EraEffect> {
    vec![
        EraEffect::Version(McpVersion::V2),
        note(EraNote::Late {
            supported: strs(versions),
        }),
        EraEffect::Wake,
    ]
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
        EraEffect::Version(McpVersion::V1),
        note(EraNote::Timeout {
            after: PROBE_TIMEOUT,
        }),
        EraEffect::Wake,
    ]
}

/// The bridge sends its own `initialize` for the 2026 message that waits.
fn ask_fx() -> Vec<EraEffect> {
    vec![
        EraEffect::Ask(Question::Initialize),
        EraEffect::StartDeadline,
        EraEffect::Wait,
    ]
}

fn init_result(version: &str) -> Value {
    json!({"protocolVersion": version, "capabilities": {}})
}

fn reply(joined: bool, result: Option<Value>, error: Option<Value>) -> EraEvent {
    EraEvent::InitReply {
        result,
        error,
        joined,
    }
}

fn accepted(joined: bool) -> EraEvent {
    reply(joined, Some(init_result("2025-11-25")), None)
}

fn accepted_as_modern(joined: bool) -> EraEvent {
    reply(joined, Some(init_result(MODERN)), None)
}

fn rejected(joined: bool, error: Value) -> EraEvent {
    reply(joined, None, Some(error))
}

/// One probe state of each kind, named, in [`STATE_KINDS`] order.
fn state_samples() -> [(&'static str, Probe); 10] {
    [
        ("undecided", Probe::Undecided),
        ("initializing", Probe::Initializing),
        ("discovering", Probe::Discovering),
        ("silent", Probe::Silent),
        ("settled_modern", modern(M26)),
        ("settled_legacy", legacy()),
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
    use EraEffect::{Answer, StartDeadline, Unavailable, Wait};
    use EraEvent::NeedVerdict;
    let mut entries = vec![
        row(
            "a_2026_message_first_has_the_bridge_ask",
            Probe::Undecided,
            NeedVerdict,
            ask_fx(),
            Probe::Initializing,
        ),
        init_row(
            "a_2026_message_behind_a_clients_initialize_waits_for_its_reply",
            Probe::Undecided,
            NeedVerdict,
            vec![StartDeadline, Wait],
            Probe::Initializing,
        ),
    ];
    for (state, probe) in state_samples() {
        let fx = match &probe {
            Probe::Undecided => Vec::new(),
            Probe::Initializing | Probe::Discovering => vec![Wait],
            Probe::Silent => vec![Answer(Verdict::Legacy)],
            Probe::Settled(verdict) | Probe::Forced { verdict, .. } => {
                vec![Answer(verdict.clone())]
            }
        };
        if probe != Probe::Undecided {
            entries.push(row(
                named("a_2026_message", state),
                probe.clone(),
                NeedVerdict,
                fx,
                probe.clone(),
            ));
        }
        entries.push(closed_row(
            named("closed_is_unavailable", state),
            probe.clone(),
            NeedVerdict,
            vec![Unavailable],
            probe,
        ));
    }
    entries
}

/// What 2025 traffic meets: a refusal with the verdict's versions, only from
/// a process whose verdict is MCP v2.
fn refused_by(probe: &Probe) -> Vec<EraEffect> {
    match probe {
        Probe::Settled(Verdict::Modern { supported })
        | Probe::Forced {
            verdict: Verdict::Modern { supported },
            ..
        } => vec![EraEffect::Refuse2025 {
            supported: supported.clone(),
        }],
        _ => Vec::new(),
    }
}

fn section_traffic() -> Vec<Entry> {
    let mut entries = in_every_state("traffic_2025", EraEvent::Traffic2025, refused_by);
    // An `initialize` also waits for the answer to the bridge's
    // `server/discover`; before that it is the question itself.
    entries.extend(in_every_state(
        "an_initialize",
        EraEvent::Initialize,
        |p| match p {
            Probe::Discovering => vec![EraEffect::Wait],
            _ => refused_by(p),
        },
    ));
    entries.extend([
        init_row(
            "an_initialize_behind_one_still_in_flight_on_v2_waits_for_its_reply",
            modern(M26),
            EraEvent::Initialize,
            vec![EraEffect::Wait],
            modern(M26),
        ),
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
    let mut entries = vec![
        row(
            "probe_answered_modern",
            Probe::Discovering,
            resp(PROBE_ID, modern_v(M26)),
            settled(modern_v(M26)),
            modern(M26),
        ),
        row(
            "probe_answered_modern_with_several_versions",
            Probe::Discovering,
            resp(PROBE_ID, modern_v(M27)),
            settled(modern_v(M27)),
            modern(M27),
        ),
        row(
            "probe_answered_legacy",
            Probe::Discovering,
            resp(PROBE_ID, Verdict::Legacy),
            settled(Verdict::Legacy),
            legacy(),
        ),
        row(
            "silent_probe_answered_modern_late_upgrades",
            Probe::Silent,
            resp(PROBE_ID, modern_v(M26)),
            settled_late(M26),
            modern(M26),
        ),
        row(
            "silent_probe_answered_legacy_late_settles_legacy",
            Probe::Silent,
            resp(PROBE_ID, Verdict::Legacy),
            settled(Verdict::Legacy),
            legacy(),
        ),
        init_row(
            "silent_probe_answered_while_an_initialize_is_in_flight_settles_too",
            Probe::Silent,
            resp(PROBE_ID, modern_v(M26)),
            settled_late(M26),
            modern(M26),
        ),
        // A closed bridge reports no version for a child that is gone or going.
        closed_row(
            "closed_bridge_still_takes_a_probe_answer",
            Probe::Discovering,
            resp(PROBE_ID, modern_v(M26)),
            settled(modern_v(M26))[1..].to_vec(),
            modern(M26),
        ),
        closed_row(
            "closed_bridge_still_takes_a_legacy_probe_answer",
            Probe::Discovering,
            resp(PROBE_ID, Verdict::Legacy),
            settled(Verdict::Legacy)[1..].to_vec(),
            legacy(),
        ),
        closed_row(
            "closed_bridge_still_does_not_take_other_ids_for_probes",
            Probe::Discovering,
            resp(OTHER_ID, modern_v(M26)),
            vec![EraEffect::NotAProbe],
            Probe::Discovering,
        ),
    ];
    entries.extend(in_every_state(
        "other_id_is_not_a_probe",
        resp(OTHER_ID, modern_v(M26)),
        |_| vec![EraEffect::NotAProbe],
    ));
    entries
}

fn section_deadline() -> Vec<Entry> {
    let mut entries = Vec::new();
    for (state, probe) in [
        ("initializing", Probe::Initializing),
        ("discovering", Probe::Discovering),
    ] {
        entries.push(row(
            named("no_answer_serves_legacy_for_now", state),
            probe.clone(),
            deadline(),
            timeout_fx(),
            Probe::Silent,
        ));
        entries.push(closed_row(
            named("closed_deadline_does_nothing", state),
            probe.clone(),
            deadline(),
            vec![],
            probe,
        ));
    }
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

/// What the reply to, or the unsent end of, an `initialize` does where one
/// can be in flight, unless the setting decided.
fn section_init() -> Vec<Entry> {
    let mut entries = Vec::new();
    for (who, joined, states) in [
        (
            "a_joined",
            true,
            vec![
                ("initializing", Probe::Initializing),
                ("silent", Probe::Silent),
            ],
        ),
        (
            "an",
            false,
            vec![
                ("undecided", Probe::Undecided),
                ("initializing", Probe::Initializing),
                ("silent", Probe::Silent),
                ("settled_modern", modern(M26)),
                ("settled_legacy", legacy()),
            ],
        ),
    ] {
        for (state, probe) in states {
            let name = |what: &str| named(&format!("{who}_initialize_{what}"), state);
            let to_modern = |versions: &[&str]| {
                if probe == modern(versions) {
                    vec![EraEffect::Wake]
                } else if probe == Probe::Silent {
                    settled_late(versions)
                } else {
                    settled(modern_v(versions))
                }
            };
            let to_legacy = if probe == legacy() {
                vec![EraEffect::Wake]
            } else {
                settled(Verdict::Legacy)
            };
            let mut forwarded = to_legacy.clone();
            forwarded.extend(joined.then_some(EraEffect::ForwardJoined));
            entries.extend([
                row(
                    name("accepted"),
                    probe.clone(),
                    accepted(joined),
                    to_legacy.clone(),
                    legacy(),
                ),
                row(
                    name("answered_with_both_a_result_and_an_error"),
                    probe.clone(),
                    reply(joined, Some(init_result("2025-11-25")), Some(rej_modern())),
                    to_legacy.clone(),
                    legacy(),
                ),
                row(
                    name("accepted_naming_no_version"),
                    probe.clone(),
                    reply(joined, Some(json!({})), None),
                    to_legacy,
                    legacy(),
                ),
                row(
                    name("accepted_as_2026"),
                    probe.clone(),
                    accepted_as_modern(joined),
                    to_modern(M26),
                    modern(M26),
                ),
                row(
                    name("rejected_naming_2026"),
                    probe.clone(),
                    rejected(joined, rej_modern()),
                    to_modern(M26),
                    modern(M26),
                ),
                row(
                    name("rejected_naming_several_2026_versions"),
                    probe.clone(),
                    rejected(joined, rej_modern_several()),
                    to_modern(M27),
                    modern(M27),
                ),
                row(
                    name("rejected_naming_both_eras"),
                    probe.clone(),
                    rejected(joined, rej_dual()),
                    forwarded.clone(),
                    legacy(),
                ),
                row(
                    name("rejected_naming_a_2025_version"),
                    probe.clone(),
                    rejected(joined, rej_legacy_list()),
                    forwarded,
                    legacy(),
                ),
            ]);
            if joined {
                entries.push(row(
                    name("rejected_bare"),
                    probe.clone(),
                    rejected(true, rej_bare()),
                    vec![EraEffect::ForwardJoined],
                    probe.clone(),
                ));
            }
        }
    }
    entries
}

/// An `initialize` nobody joined that ends showing nothing: the next question
/// follows if a 2026 message has come and nothing is settled; a settled
/// verdict only releases who waited.
fn section_ask_next() -> Vec<Entry> {
    use Question::{Discover, Initialize, PlainInitialize};
    let mut entries = Vec::new();
    for (state, probe, nexts) in [
        ("undecided", Probe::Undecided, vec![Some(Initialize)]),
        (
            "initializing",
            Probe::Initializing,
            vec![Some(Initialize), Some(PlainInitialize), Some(Discover)],
        ),
        (
            "silent",
            Probe::Silent,
            vec![
                Some(Initialize),
                Some(PlainInitialize),
                Some(Discover),
                None,
            ],
        ),
        ("settled_modern", modern(M26), vec![None]),
        ("settled_legacy", legacy(), vec![Some(Initialize)]),
    ] {
        for next in nexts {
            let fx: Vec<_> = match probe {
                Probe::Initializing | Probe::Silent => {
                    next.map(EraEffect::Ask).into_iter().collect()
                }
                Probe::Settled(_) => vec![EraEffect::Wake],
                _ => Vec::new(),
            };
            let end = if probe == Probe::Initializing && next == Some(Discover) {
                Probe::Discovering
            } else {
                probe.clone()
            };
            for (what, event) in [
                ("rejected_bare", rejected(false, rej_bare())),
                ("unsent", EraEvent::InitUnsent),
            ] {
                let name = named(&format!("an_initialize_{what}_with_{next:?}_next"), state);
                entries.push(with_next(
                    next,
                    row(name, probe.clone(), event, fx.clone(), end.clone()),
                ));
            }
        }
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
            rejected(false, rej_modern()),
            not_v1(M26),
            forced_legacy(true),
        ),
        row(
            "rejection_naming_several_2026_versions_reports_it_too",
            forced_legacy(false),
            rejected(false, rej_modern_several()),
            not_v1(&["2026-07-28", "2027-01-15"]),
            forced_legacy(true),
        ),
    ];
    for (state, probe) in [
        ("forced_legacy", forced_legacy(false)),
        ("forced_legacy_refuted", forced_legacy(true)),
    ] {
        for (what, event) in [
            ("ok", accepted(false)),
            ("ok_as_2026", accepted_as_modern(false)),
            (
                "both",
                reply(false, Some(init_result("2025-11-25")), Some(rej_modern())),
            ),
            ("bare_rejection", rejected(false, rej_bare())),
            ("both_eras_rejection", rejected(false, rej_dual())),
            ("legacy_list_rejection", rejected(false, rej_legacy_list())),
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
        rejected(false, rej_modern()),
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
    use EraEffect::{Answer, Ask, ForwardJoined, NotAProbe, StartDeadline, Wait};
    use EraEvent::{Initialize, NeedVerdict, Traffic2025};
    use Question::{Discover, PlainInitialize};

    let v1_first = trace(
        "a_2025_client_first_decides_v1",
        start(VersionChoice::Automatic),
        vec![
            go(Initialize, vec![]),
            go(accepted(false), settled(Verdict::Legacy)),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(Initialize, vec![]),
        ],
        legacy(),
    );

    let v2_first = trace(
        "a_2026_client_first_decides_v1_and_a_2025_client_joins",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go_init(NeedVerdict, vec![Wait]),
            go_init(Initialize, vec![]),
            go(accepted(true), settled(Verdict::Legacy)),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(deadline(), vec![]),
        ],
        legacy(),
    );

    let v2_only = trace(
        "a_2026_only_child_decides_v2_for_the_2026_client_that_came_first",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go(rejected(false, rej_modern()), settled(modern_v(M26))),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
            go(Initialize, vec![refuse(M26)]),
            go(Traffic2025, vec![refuse(M26)]),
        ],
        modern(M26),
    );

    let behind_a_client = trace(
        "a_2026_message_behind_an_initialize_rejected_unclearly_has_the_bridge_ask",
        start(VersionChoice::Automatic),
        vec![
            go(Initialize, vec![]),
            go_init(NeedVerdict, vec![StartDeadline, Wait]),
            go(rejected(false, rej_bare()), vec![Ask(Question::Initialize)]),
            go_init(NeedVerdict, vec![Wait]),
            go(accepted(false), settled(Verdict::Legacy)),
        ],
        legacy(),
    );

    let joined = trace(
        "a_client_that_joined_goes_before_the_bridges_next_question",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go_init(Initialize, vec![]),
            go(rejected(true, rej_bare()), vec![ForwardJoined]),
            go_init(NeedVerdict, vec![Wait]),
            go(rejected(false, rej_bare()), vec![Ask(PlainInitialize)]),
            go(accepted(false), settled(Verdict::Legacy)),
        ],
        legacy(),
    );

    let discover = trace(
        "unclear_answers_to_the_bridges_initializes_lead_to_a_discover",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go(rejected(false, rej_bare()), vec![Ask(PlainInitialize)]),
            go(rejected(false, rej_bare()), vec![Ask(Discover)]),
            go(NeedVerdict, vec![Wait]),
            go(Initialize, vec![Wait]),
            go(resp(PROBE_ID, modern_v(M26)), settled(modern_v(M26))),
            go(resp(PROBE_ID, modern_v(M26)), vec![NotAProbe]),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
        ],
        modern(M26),
    );

    let late_success = trace(
        "silence_then_a_late_success_settles_v1",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go_init(deadline(), timeout_fx()),
            go_init(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go_init(Initialize, vec![]),
            go(accepted(true), settled(Verdict::Legacy)),
        ],
        legacy(),
    );

    let late_rejection = trace(
        "silence_then_a_late_rejection_naming_2026_settles_v2",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go_init(deadline(), timeout_fx()),
            go(rejected(false, rej_modern()), settled_late(M26)),
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
        ],
        modern(M26),
    );

    let late_unclear = trace(
        "silence_then_late_unclear_answers_lead_to_each_question_once_and_hold_nobody",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go_init(deadline(), timeout_fx()),
            go(rejected(false, rej_bare()), vec![Ask(PlainInitialize)]),
            go(rejected(false, rej_bare()), vec![Ask(Discover)]),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(Initialize, vec![]),
            go(rejected(false, rej_bare()), vec![]),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(resp(PROBE_ID, modern_v(M26)), settled_late(M26)),
        ],
        modern(M26),
    );

    let overridden = trace(
        "a_success_of_the_initialize_in_flight_overrides_a_late_discover",
        start(VersionChoice::Automatic),
        vec![
            go(NeedVerdict, ask_fx()),
            go(rejected(false, rej_bare()), vec![Ask(PlainInitialize)]),
            go(rejected(false, rej_bare()), vec![Ask(Discover)]),
            go(deadline(), timeout_fx()),
            go(Initialize, vec![]),
            go_init(resp(PROBE_ID, modern_v(M26)), settled_late(M26)),
            go_init(Initialize, vec![Wait]),
            go(accepted(false), settled(Verdict::Legacy)),
        ],
        legacy(),
    );

    let forced_v1 = trace(
        "a_child_set_to_v1_that_rejects_initialize_as_2026_only_stays_v1_reported_once",
        start(VersionChoice::V1),
        vec![
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(Traffic2025, vec![]),
            go(rejected(false, rej_modern()), not_v1(M26)),
            go(NeedVerdict, vec![Answer(Verdict::Legacy)]),
            go(rejected(false, rej_modern()), vec![]),
            go(resp(PROBE_ID, modern_v(M26)), vec![NotAProbe]),
        ],
        forced_legacy(true),
    );

    let forced_v2 = trace(
        "a_child_set_to_v2_refuses_2025_traffic_and_a_v1_discover_reply_is_noted_once",
        start(VersionChoice::V2),
        vec![
            go(NeedVerdict, vec![Answer(modern_v(M26))]),
            go(Traffic2025, vec![refuse(M26)]),
            go(discovered(modern_v(M26)), vec![]),
            go(discovered(Verdict::Legacy), vec![note(EraNote::NotV2)]),
            go(discovered(Verdict::Legacy), vec![]),
            go(resp(PROBE_ID, Verdict::Legacy), vec![NotAProbe]),
        ],
        forced_modern(true),
    );

    vec![
        v1_first,
        v2_first,
        v2_only,
        behind_a_client,
        joined,
        discover,
        late_success,
        late_rejection,
        late_unclear,
        overridden,
        forced_v1,
        forced_v2,
    ]
}

fn section_impossible() -> Vec<Entry> {
    use EventKind::*;
    use StateKind::*;
    const NOT_TAKEN: &str = "only a discovering or silent child's answer to the probe is taken; in any other state it is `ResponseOther`";
    const NO_INIT_MEANWHILE: &str = "the bridge discovers only once no `initialize` is in flight, and a client's waits until it has the answer";
    const INIT_TELLS_NOTHING: &str =
        "whether an `initialize` is in flight counts only while undecided";
    const FIRES_ONCE: &str = "a process has one deadline, and it made the child silent";
    const NO_DEADLINE_YET: &str = "the first 2026 message starts the deadline";
    const NOTHING_ASKED: &str = "under the setting the bridge asks nothing and starts no deadline";
    const NOT_OWN: &str =
        "the bridge's own `initialize` is in flight only while initializing, or silent after that";
    const NO_INIT_TO_V2: &str = "an `initialize` is never forwarded to a child set to MCP v2";
    const NO_DISCOVER_YET: &str = "a client's `server/discover` waits for the verdict";
    const NO_DISCOVER_TO_V1: &str = "a client's `server/discover` is forwarded only on an MCP v2 verdict; MCP v1, for now or for good, refuses it";
    let mut cells = Vec::new();
    for state in STATE_KINDS {
        if state != Undecided {
            cells.push((NeedVerdictInit, state, INIT_TELLS_NOTHING));
        }
        if !matches!(state, Discovering | Silent) {
            for event in RESPONSES_TO_PROBE {
                cells.push((event, state, NOT_TAKEN));
            }
        }
        if !matches!(state, Initializing | Silent) {
            for event in JOINED_REPLIES {
                cells.push((event, state, NOT_OWN));
            }
        }
    }
    cells.push((Deadline, Undecided, NO_DEADLINE_YET));
    cells.push((Deadline, Silent, FIRES_ONCE));
    for state in FORCED {
        cells.push((Deadline, state, NOTHING_ASKED));
    }
    for event in INIT_ENDS {
        cells.push((event, Discovering, NO_INIT_MEANWHILE));
        for state in [ForcedModern, ForcedModernRefuted] {
            cells.push((event, state, NO_INIT_TO_V2));
        }
    }
    for event in DISCOVER_REPLIES {
        for state in [Undecided, Initializing, Discovering] {
            cells.push((event, state, NO_DISCOVER_YET));
        }
        for state in [Silent, SettledLegacy, ForcedLegacy, ForcedLegacyRefuted] {
            cells.push((event, state, NO_DISCOVER_TO_V1));
        }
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
    all.extend(section_ask_next());
    all.extend(section_forced_init());
    all.extend(section_discover());
    all
}

fn check_row(r: &Row) -> Option<String> {
    let ctx = ctx_for(r.closed, r.init, r.next);
    let (end, fx) = run(&r.start, r.event.clone(), &ctx);
    mismatch(r.name, &fx, &r.effects, &end, &r.end)
}

fn check_trace(t: &Trace) -> Option<String> {
    let mut state = t.start.clone();
    let mut next = Some(Question::Initialize);
    for (n, st) in t.steps.iter().enumerate() {
        let ctx = ctx_for(st.closed, st.init, next);
        let (end, fx) = run(&state, st.event.clone(), &ctx);
        let name = format!("{} (step {})", t.name, n + 1);
        if fx != st.effects {
            return Some(format!(
                "{name}: effects\n  got      {fx:#?}\n  expected {:#?}",
                st.effects
            ));
        }
        state = end;
        next = next_after(next, &fx);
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
        if !never_closed(event) && !unreachable && !closed.contains(&event) {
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
fn initialize_results_are_classified_by_the_version_they_name() {
    for (version, want) in [
        (json!("2024-11-05"), Verdict::Legacy),
        (json!("2025-11-25"), Verdict::Legacy),
        (json!("2026-07-27"), Verdict::Legacy),
        (json!("draft"), Verdict::Legacy),
        (json!(20260728), Verdict::Legacy),
        (json!("2026-07-28"), modern_v(M26)),
        (json!("2027-01-15"), modern_v(&["2027-01-15"])),
    ] {
        let result = json!({"protocolVersion": version});
        assert_eq!(classify_init(Some(&result), None), Some(want), "{result}");
    }
}

#[test]
fn rejections_are_classified_by_the_versions_they_name() {
    let v1 = Some(Verdict::Legacy);
    let cases = [
        ("all modern", json!(M27), Some(modern_v(M27))),
        ("mixed", json!(["2026-07-28", "2025-06-18"]), v1.clone()),
        ("only 2025", json!(["2025-06-18"]), v1.clone()),
        ("the day before", json!(["2026-07-27"]), v1.clone()),
        ("2025 beside a non-date", json!(["draft", "2025-06-18"]), v1),
        ("a non-string entry", json!(["2026-07-28", 5]), None),
        ("a non-date entry", json!(["2026-07-28", "1.0"]), None),
        ("only a non-date", json!(["1.0"]), None),
        ("empty", json!([]), None),
        ("not a list", json!("2025-06-18"), None),
    ];
    for (name, list, want) in cases {
        let error = json!({"code": -32601, "data": {"supported": list}});
        assert_eq!(classify_rejection(&error), want, "{name}");
    }
    assert_eq!(classify_rejection(&json!({"code": -32601})), None);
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
    assert_eq!(start(VersionChoice::Automatic), Probe::Undecided);
    assert_eq!(start(VersionChoice::V1), forced_legacy(false));
    assert_eq!(start(VersionChoice::V2), forced_modern(false));
}
