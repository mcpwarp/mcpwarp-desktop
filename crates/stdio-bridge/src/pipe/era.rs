//! The era verdict as a pure transition function: what the bridge knows
//! about which MCP version its child process speaks, and what to do when
//! something happens to that knowledge. One process is served as one
//! version, MCP v1 if it speaks both. Unless the setting decided it at the
//! start, the child's answer to the first `initialize` does: the first
//! client's, or the bridge's own when a 2026 client comes first. Only if
//! such answers show nothing is the child asked with `server/discover`.
//! No I/O, locks, clock or channels; the shell that carries out the effects
//! is `pipe.rs`.

use std::time::Duration;

use serde_json::Value;

use crate::{McpVersion, VersionChoice};

#[cfg(test)]
mod tests;

/// First protocol revision without `initialize`.
pub(super) const MODERN: &str = "2026-07-28";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// MCP v2; `supported` holds the versions of 2026-07-28 or later that the
    /// child named.
    Modern { supported: Vec<String> },
    /// MCP v1, which a child that speaks both is served as; also one that
    /// has not answered in time.
    Legacy,
}

impl Verdict {
    pub(super) fn version(&self) -> McpVersion {
        match self {
            Verdict::Modern { .. } => McpVersion::V2,
            Verdict::Legacy => McpVersion::V1,
        }
    }
}

/// The id of the bridge's own `server/discover`: the first bridge id, which
/// the allocator never hands out, so no other bridge id is ever it.
pub(super) const PROBE_ID: u64 = super::FIRST_ID;

/// What the bridge asks the child itself, in this order, each at most once
/// per process and only while the answers so far have shown nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Question {
    /// An `initialize` in the name of the 2026 client that came first.
    Initialize,
    /// One in the bridge's own name, in case the child disliked the client's.
    PlainInitialize,
    /// A `server/discover`, which may lock a child that speaks both to MCP v2.
    Discover,
}

/// How far the bridge is with finding out what this child process speaks.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Probe {
    /// Nothing known, and no 2026 message has come. A client's `initialize`
    /// may be in flight.
    Undecided,
    /// A 2026 message waits for the answer to the `initialize` in flight, the
    /// bridge's own or a client's; the deadline is ahead.
    Initializing,
    /// No `initialize` showed anything, and the bridge's `server/discover` is
    /// written; the deadline is ahead.
    Discovering,
    /// The deadline passed with no answer; the child is served as
    /// [`Verdict::Legacy`] until one comes.
    Silent,
    /// The child's answer decided the verdict.
    Settled(Verdict),
    /// The setting decided the verdict at the start; the child is asked nothing.
    /// `refuted`: the child has shown it does not speak that version, which
    /// was reported once.
    Forced { verdict: Verdict, refuted: bool },
}

/// The state a new bridge starts in under `choice`.
pub(super) fn start(choice: VersionChoice) -> Probe {
    let forced = |verdict| Probe::Forced {
        verdict,
        refuted: false,
    };
    match choice {
        VersionChoice::Automatic => Probe::Undecided,
        VersionChoice::V1 => forced(Verdict::Legacy),
        VersionChoice::V2 => forced(Verdict::Modern {
            supported: vec![MODERN.to_owned()],
        }),
    }
}

/// Logged once per process set to MCP v2 whose child answers a client's
/// `server/discover` as one that does not speak it.
const NOT_V2: &str = "This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings.";

/// Whether `v` is a `YYYY-MM-DD` date.
fn is_date(v: &str) -> bool {
    v.len() == 10
        && v.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

fn is_modern_version(v: &str) -> bool {
    is_date(v) && v >= MODERN
}

/// The strings in a list of versions that are dates of 2026-07-28 or later.
fn modern_versions(list: &Value) -> Vec<String> {
    list.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|v| is_modern_version(v))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// What an answer to `server/discover` shows: MCP v2 if it is a
/// `DiscoverResult` listing, or a -32022 error naming, a 2026 version.
pub(super) fn classify(msg: &Value) -> Verdict {
    let supported = if let Some(list) = msg.pointer("/result/supportedVersions") {
        modern_versions(list)
    } else if msg.pointer("/error/code").and_then(error_code) == Some(-32022) {
        msg.pointer("/error/data/supported")
            .map(modern_versions)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if supported.is_empty() {
        Verdict::Legacy
    } else {
        Verdict::Modern { supported }
    }
}

/// `MCP v2 (protocol 2026-07-28)`, or `(protocols a, b)` for several.
pub(super) fn protocols(supported: &[String]) -> String {
    let noun = if supported.len() == 1 {
        "protocol"
    } else {
        "protocols"
    };
    format!("MCP v2 ({noun} {})", supported.join(", "))
}

fn verdict_note(v: &Verdict) -> String {
    match v {
        Verdict::Modern { supported } => format!("The server speaks {}.", protocols(supported)),
        Verdict::Legacy => "The server speaks MCP v1 (protocol 2025-11-25 and earlier).".to_owned(),
    }
}

/// What an `initialize` error shows by the versions in its `data.supported`:
/// MCP v1 if one is before 2026-07-28, MCP v2 if all are that or later.
fn classify_rejection(error: &Value) -> Option<Verdict> {
    let named = error.pointer("/data/supported")?;
    let all = named.as_array()?;
    if all
        .iter()
        .filter_map(Value::as_str)
        .any(|v| is_date(v) && v < MODERN)
    {
        return Some(Verdict::Legacy);
    }
    let supported = modern_versions(named);
    (!supported.is_empty() && supported.len() == all.len()).then_some(Verdict::Modern { supported })
}

/// What an answer to `initialize` shows, if anything. A success is MCP v1
/// unless it names a 2026 version as the one negotiated.
fn classify_init(result: Option<&Value>, error: Option<&Value>) -> Option<Verdict> {
    let Some(result) = result else {
        return error.and_then(classify_rejection);
    };
    let version = result.get("protocolVersion").and_then(Value::as_str);
    Some(match version.filter(|v| is_modern_version(v)) {
        Some(v) => Verdict::Modern {
            supported: vec![v.to_owned()],
        },
        None => Verdict::Legacy,
    })
}

/// A JSON-RPC error code: an integer, or a float with exactly that integer
/// value (`-32601.0`, from a child that went through a double).
pub(super) fn error_code(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
            .map(|f| f as i64)
    })
}

/// What [`step`] reads but never changes.
#[derive(Clone, Copy, Debug)]
pub(super) struct EraCtx {
    pub(super) closed: bool,
    /// The figure in the timeout note.
    pub(super) probe_timeout: Duration,
    /// An `initialize` is on its way to the child or awaiting its reply.
    pub(super) init_in_flight: bool,
    /// The first question the bridge has not asked.
    pub(super) next: Option<Question>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraEvent {
    /// A 2026 message needs the verdict before anything is forwarded.
    NeedVerdict,
    /// A 2025 `initialize` is about to be forwarded, queued or answered.
    Initialize,
    /// Other 2025 traffic about to be handled: a POST, GET, DELETE or any
    /// other HTTP method. It asks whether the verdict already refuses it.
    Traffic2025,
    /// A child response with bridge id `id`, before the pending table is
    /// consulted; `verdict` is [`classify`] of it.
    Response { id: u64, verdict: Verdict },
    /// The deadline passed.
    ProbeDeadline,
    /// The child's reply to the `initialize` in flight; `joined`: it was the
    /// bridge's, and a client whose own was held back waits for it.
    InitReply {
        result: Option<Value>,
        error: Option<Value>,
        joined: bool,
    },
    /// The client's `initialize` in flight ended without reaching the child.
    InitUnsent,
    /// The child's reply to a client's forwarded `server/discover`;
    /// `verdict` is [`classify`] of it.
    DiscoverReply { verdict: Verdict },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraEffect {
    /// NeedVerdict while closed.
    Unavailable,
    /// NeedVerdict answered from the state.
    Answer(Verdict),
    /// NeedVerdict or Initialize waits for a [`Wake`](EraEffect::Wake) and
    /// asks again.
    Wait,
    /// Whoever waits asks again.
    Wake,
    /// Write this question of the bridge's; an `initialize` is in flight from
    /// now on.
    Ask(Question),
    /// Write the `initialize` of a client that joined the bridge's, in flight
    /// from now on; the others that joined wait for its reply.
    ForwardJoined,
    /// Start the deadline, the only one of this process.
    StartDeadline,
    /// A log line.
    Note(EraNote),
    /// Traffic2025 or Initialize on an MCP v2 process: refuse it, naming
    /// `supported`.
    Refuse2025 { supported: Vec<String> },
    /// Response: the id is not a probe's; route it through `pending`.
    NotAProbe,
    /// The version the child is served as, which may be the one already
    /// reported, or that a child set to MCP v1 does not speak it; never
    /// while closed.
    Version(McpVersion),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraNote {
    Verdict(Verdict),
    /// A silent child turned out to speak MCP v2.
    Late {
        supported: Vec<String>,
    },
    Timeout {
        after: Duration,
    },
    /// A child set to MCP v2 does not speak it.
    NotV2,
    /// A child set to MCP v1 does not speak it; `supported` are the versions
    /// its rejection names.
    NotV1 {
        supported: Vec<String>,
    },
}

impl EraNote {
    pub(super) fn text(&self) -> String {
        match self {
            EraNote::Verdict(v) => verdict_note(v),
            EraNote::Late { supported } => {
                format!(
                    "The server answered late; it speaks {}.",
                    protocols(supported)
                )
            }
            EraNote::Timeout { after } => format!(
                "No answer from the server within {} s; serving it as MCP v1 until it answers.",
                after.as_secs_f64()
            ),
            EraNote::NotV2 => NOT_V2.to_owned(),
            EraNote::NotV1 { supported } => format!(
                "This server is set to MCP v1, but it does not speak it: it accepts only {}. Set its MCP version to Automatic in Settings.",
                protocols(supported)
            ),
        }
    }
}

/// Applies one event to the probe and says what the shell must do about it,
/// in order. Reads no clock and takes no locks.
pub(super) fn step(probe: &mut Probe, ev: EraEvent, ctx: &EraCtx) -> Vec<EraEffect> {
    let mut fx = match ev {
        EraEvent::NeedVerdict => need_verdict(probe, ctx),
        EraEvent::Initialize => match probe {
            Probe::Discovering => vec![EraEffect::Wait],
            // Sent before a late `server/discover` answer; its success would
            // make the child MCP v1.
            Probe::Settled(Verdict::Modern { .. }) if ctx.init_in_flight => vec![EraEffect::Wait],
            _ => traffic_2025(probe),
        },
        EraEvent::Traffic2025 => traffic_2025(probe),
        EraEvent::Response { id, verdict } => response(probe, id, verdict),
        EraEvent::ProbeDeadline => probe_deadline(probe, ctx),
        EraEvent::InitReply {
            result,
            error,
            joined,
        } => init_reply(probe, result, error, joined, ctx),
        EraEvent::InitUnsent => ask_next(probe, ctx),
        EraEvent::DiscoverReply { verdict } => discover_reply(probe, &verdict),
    };
    // A closed bridge's child is gone or going: no version is reported for it.
    if ctx.closed {
        fx.retain(|e| !matches!(e, EraEffect::Version(_)));
    }
    fx
}

fn traffic_2025(probe: &Probe) -> Vec<EraEffect> {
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

/// Where the child's answer decides the verdict.
fn settle(probe: &mut Probe, verdict: Verdict) -> Vec<EraEffect> {
    let note = match (&*probe, &verdict) {
        (Probe::Silent, Verdict::Modern { supported }) => EraNote::Late {
            supported: supported.clone(),
        },
        _ => EraNote::Verdict(verdict.clone()),
    };
    let version = verdict.version();
    *probe = Probe::Settled(verdict);
    vec![
        EraEffect::Version(version),
        EraEffect::Note(note),
        EraEffect::Wake,
    ]
}

/// The `initialize` in flight is over and showed nothing. If a 2026 message
/// has come, the bridge goes on to its next question, under the deadline that
/// runs; a silent child stays served as MCP v1 meanwhile. A settled verdict
/// stands, and an `initialize` that waited goes by it.
fn ask_next(probe: &mut Probe, ctx: &EraCtx) -> Vec<EraEffect> {
    match probe {
        Probe::Undecided | Probe::Discovering | Probe::Forced { .. } => return Vec::new(),
        Probe::Settled(_) => return vec![EraEffect::Wake],
        Probe::Initializing if ctx.next == Some(Question::Discover) => *probe = Probe::Discovering,
        Probe::Initializing | Probe::Silent => {}
    }
    ctx.next.map(EraEffect::Ask).into_iter().collect()
}

fn need_verdict(probe: &mut Probe, ctx: &EraCtx) -> Vec<EraEffect> {
    if ctx.closed {
        return vec![EraEffect::Unavailable];
    }
    match probe {
        Probe::Undecided => {
            *probe = Probe::Initializing;
            let ask = ctx.next.filter(|_| !ctx.init_in_flight);
            ask.map(EraEffect::Ask)
                .into_iter()
                .chain([EraEffect::StartDeadline, EraEffect::Wait])
                .collect()
        }
        Probe::Initializing | Probe::Discovering => vec![EraEffect::Wait],
        Probe::Silent => vec![EraEffect::Answer(Verdict::Legacy)],
        Probe::Settled(verdict) | Probe::Forced { verdict, .. } => {
            vec![EraEffect::Answer(verdict.clone())]
        }
    }
}

fn response(probe: &mut Probe, id: u64, verdict: Verdict) -> Vec<EraEffect> {
    if id == PROBE_ID && matches!(probe, Probe::Discovering | Probe::Silent) {
        settle(probe, verdict)
    } else {
        vec![EraEffect::NotAProbe]
    }
}

fn probe_deadline(probe: &mut Probe, ctx: &EraCtx) -> Vec<EraEffect> {
    if ctx.closed || !matches!(probe, Probe::Initializing | Probe::Discovering) {
        return Vec::new();
    }
    *probe = Probe::Silent;
    vec![
        EraEffect::Version(McpVersion::V1),
        EraEffect::Note(EraNote::Timeout {
            after: ctx.probe_timeout,
        }),
        EraEffect::Wake,
    ]
}

/// The child's reply to the `initialize` in flight, which decides the
/// verdict if it shows one, over an answer to `server/discover` too. Under
/// the setting nothing changes, but a child set to MCP v1 that rejects it
/// naming only 2026 versions is reported once as not speaking MCP v1. A
/// client that joined the bridge's gets to send its own if a rejection leaves
/// MCP v1 possible, and before a `server/discover` can take that away.
fn init_reply(
    probe: &mut Probe,
    result: Option<Value>,
    error: Option<Value>,
    joined: bool,
    ctx: &EraCtx,
) -> Vec<EraEffect> {
    let forward = (joined && result.is_none()).then_some(EraEffect::ForwardJoined);
    let shown = classify_init(result.as_ref(), error.as_ref());
    match (&mut *probe, shown) {
        (Probe::Forced { refuted, .. }, Some(Verdict::Modern { supported }))
            if result.is_none() && !*refuted =>
        {
            *refuted = true;
            vec![
                EraEffect::Version(McpVersion::NotV1),
                EraEffect::Note(EraNote::NotV1 { supported }),
            ]
        }
        (Probe::Forced { .. }, _) => Vec::new(),
        (Probe::Settled(now), Some(verdict)) if *now == verdict => vec![EraEffect::Wake],
        (_, Some(Verdict::Legacy)) => {
            let mut fx = settle(probe, Verdict::Legacy);
            fx.extend(forward);
            fx
        }
        (_, Some(verdict)) => settle(probe, verdict),
        (_, None) => match forward {
            Some(forward) => vec![forward],
            None => ask_next(probe, ctx),
        },
    }
}

/// A client's `server/discover` is forwarded only on an MCP v2 verdict; a
/// child set to MCP v2 that answers it as one that does not speak it is
/// noted once.
fn discover_reply(probe: &mut Probe, verdict: &Verdict) -> Vec<EraEffect> {
    match (probe, verdict) {
        (
            Probe::Forced {
                verdict: Verdict::Modern { .. },
                refuted: refuted @ false,
            },
            Verdict::Legacy,
        ) => {
            *refuted = true;
            vec![EraEffect::Note(EraNote::NotV2)]
        }
        _ => Vec::new(),
    }
}
