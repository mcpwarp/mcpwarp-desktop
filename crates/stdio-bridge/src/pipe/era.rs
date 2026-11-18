//! The era verdict as a pure transition function: what the bridge knows
//! about which MCP version its child process speaks, and what to do when
//! something happens to that knowledge. One process speaks one version; the
//! child's answer to the bridge's own `server/discover`, the first line it
//! ever receives, decides which, unless the setting decided it at the start.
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
    /// MCP v2: a `DiscoverResult` listing, or a -32022 error naming, at least
    /// one version of 2026-07-28 or later; `supported` holds those versions
    /// only.
    Modern { supported: Vec<String> },
    /// MCP v1: any other answer, or no answer in time.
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

/// The bridge's own `server/discover` to this child process.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Probe {
    /// Written, with no answer yet and its deadline still ahead.
    Asking,
    /// The deadline passed with no answer; the child is served as
    /// [`Verdict::Legacy`] for now. `held`: a modern answer that came while
    /// an `initialize` was in flight, kept until that reply says which of the
    /// two the child honours.
    Silent { held: Option<Vec<String>> },
    /// The verdict is final. `unanswered`: it was reached without the probe's
    /// answer, which may still come and is recognised once.
    Settled { verdict: Verdict, unanswered: bool },
    /// The setting decided the verdict at the start; no probe was sent.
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
        VersionChoice::Automatic => Probe::Asking,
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

/// The versions an `initialize` error names in `data.supported`, if there
/// are some and every one is 2026-07-28 or later: the child says it has no
/// `initialize` here.
fn rejection_versions(error: &Value) -> Option<Vec<String>> {
    let named = error.pointer("/data/supported")?;
    let list = modern_versions(named);
    (!list.is_empty() && named.as_array().is_some_and(|a| a.len() == list.len())).then_some(list)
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
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraEvent {
    /// A 2026 request or notification, or a 2025 `initialize`, needs the
    /// verdict before anything is forwarded.
    NeedVerdict,
    /// 2025 traffic about to be handled: a POST other than a 2026 message
    /// (which waits), GET, DELETE, any other HTTP method, or an `initialize`
    /// after the wait. It asks whether the verdict already refuses it.
    Traffic2025,
    /// A child response with bridge id `id`, before the pending table is
    /// consulted; `verdict` is [`classify`] of it.
    Response { id: u64, verdict: Verdict },
    /// The probe's deadline passed.
    ProbeDeadline,
    /// The child's reply to the forwarded `initialize`: its `error`, if any,
    /// and whether it carried a `result`.
    InitReply { error: Option<Value>, ok: bool },
    /// The in-flight `initialize` ended without reaching the child.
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
    /// NeedVerdict waits for the probe's result.
    Wait,
    /// Hand the probe's verdict to whoever waits.
    Publish { verdict: Verdict },
    /// A log line.
    Note(EraNote),
    /// Traffic2025 on an MCP v2 process: refuse it, naming `supported`.
    Refuse2025 { supported: Vec<String> },
    /// Response: the id is not a probe's; route it through `pending`.
    NotAProbe,
    /// The version the child is served as changed (from none, or from the
    /// silent child's MCP v1), or a child set to MCP v1 does not speak it;
    /// never while closed.
    Version(McpVersion),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraNote {
    Verdict(Verdict),
    /// A silent child turned out to speak MCP v2.
    Late {
        supported: Vec<String>,
    },
    /// A child already settled as MCP v1 said it speaks MCP v2.
    StaysLegacy {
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
            EraNote::StaysLegacy { supported } => format!(
                "The server said it speaks {} after an MCP v1 client had connected; it stays MCP v1 until it restarts.",
                protocols(supported)
            ),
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
        EraEvent::Traffic2025 => match probe {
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
        },
        EraEvent::Response { id, verdict } => response(probe, id, verdict, ctx),
        EraEvent::ProbeDeadline => probe_deadline(probe, ctx),
        EraEvent::InitReply { error, ok } => init_reply(probe, error.as_ref(), ok),
        EraEvent::InitUnsent => init_unsent(probe),
        EraEvent::DiscoverReply { verdict } => discover_reply(probe, &verdict),
    };
    // A closed bridge's child is gone or going: no version is reported for it.
    if ctx.closed {
        fx.retain(|e| !matches!(e, EraEffect::Version(_)));
    }
    fx
}

/// The version the child is served as in `probe`; none while it is asking.
fn served(probe: &Probe) -> Option<McpVersion> {
    match probe {
        Probe::Asking => None,
        Probe::Silent { .. } => Some(McpVersion::V1),
        Probe::Settled { verdict, .. } | Probe::Forced { verdict, .. } => Some(verdict.version()),
    }
}

/// Where every verdict becomes final; the [`EraEffect::Version`] to report
/// if the version served changes with it.
fn settle(probe: &mut Probe, verdict: Verdict, unanswered: bool) -> Option<EraEffect> {
    let before = served(probe);
    let now = verdict.version();
    *probe = Probe::Settled {
        verdict,
        unanswered,
    };
    (before != Some(now)).then_some(EraEffect::Version(now))
}

fn need_verdict(probe: &Probe, ctx: &EraCtx) -> Vec<EraEffect> {
    if ctx.closed {
        return vec![EraEffect::Unavailable];
    }
    match probe {
        Probe::Asking => vec![EraEffect::Wait],
        Probe::Silent { .. } => vec![EraEffect::Answer(Verdict::Legacy)],
        Probe::Settled { verdict, .. } | Probe::Forced { verdict, .. } => {
            vec![EraEffect::Answer(verdict.clone())]
        }
    }
}

fn response(probe: &mut Probe, id: u64, verdict: Verdict, ctx: &EraCtx) -> Vec<EraEffect> {
    if id != PROBE_ID {
        return vec![EraEffect::NotAProbe];
    }
    match probe.clone() {
        Probe::Asking => {
            let note = EraNote::Verdict(verdict.clone());
            let mut fx = vec![EraEffect::Publish {
                verdict: verdict.clone(),
            }];
            fx.extend(settle(probe, verdict, false));
            fx.push(EraEffect::Note(note));
            fx
        }
        Probe::Silent { .. } => match verdict {
            Verdict::Modern { supported } if ctx.init_in_flight => {
                *probe = Probe::Silent {
                    held: Some(supported),
                };
                Vec::new()
            }
            Verdict::Modern { supported } => {
                let note = EraNote::Late {
                    supported: supported.clone(),
                };
                settle(probe, Verdict::Modern { supported }, false)
                    .into_iter()
                    .chain([EraEffect::Note(note)])
                    .collect()
            }
            Verdict::Legacy => settle(probe, Verdict::Legacy, false)
                .into_iter()
                .chain([EraEffect::Note(EraNote::Verdict(Verdict::Legacy))])
                .collect(),
        },
        Probe::Settled {
            verdict: settled,
            unanswered: true,
        } => {
            let note = match (&settled, verdict) {
                (Verdict::Legacy, Verdict::Modern { supported }) => {
                    Some(EraEffect::Note(EraNote::StaysLegacy { supported }))
                }
                _ => None,
            };
            settle(probe, settled, false)
                .into_iter()
                .chain(note)
                .collect()
        }
        // Answered already, or never sent because the setting decided.
        Probe::Settled {
            unanswered: false, ..
        }
        | Probe::Forced { .. } => vec![EraEffect::NotAProbe],
    }
}

fn probe_deadline(probe: &mut Probe, ctx: &EraCtx) -> Vec<EraEffect> {
    if ctx.closed || !matches!(probe, Probe::Asking) {
        return Vec::new();
    }
    *probe = Probe::Silent { held: None };
    vec![
        EraEffect::Publish {
            verdict: Verdict::Legacy,
        },
        EraEffect::Version(McpVersion::V1),
        EraEffect::Note(EraNote::Timeout {
            after: ctx.probe_timeout,
        }),
    ]
}

/// The child's reply to the forwarded `initialize`. A silent child is
/// settled by what the reply shows; a settled or forced verdict never
/// changes, but a child set to MCP v1 that rejects it naming only 2026
/// versions is reported once as not speaking MCP v1. No `initialize` is
/// forwarded while the probe is still asking.
fn init_reply(probe: &mut Probe, error: Option<&Value>, ok: bool) -> Vec<EraEffect> {
    if let Probe::Forced {
        verdict: Verdict::Legacy,
        refuted: refuted @ false,
    } = probe
    {
        if !ok && let Some(supported) = error.and_then(rejection_versions) {
            *refuted = true;
            return vec![
                EraEffect::Version(McpVersion::NotV1),
                EraEffect::Note(EraNote::NotV1 { supported }),
            ];
        }
        return Vec::new();
    }
    let Probe::Silent { held } = probe.clone() else {
        return Vec::new();
    };
    // Without a held answer the probe has not answered, late or not.
    let answered = held.is_some();
    if ok {
        let mut fx: Vec<EraEffect> = settle(probe, Verdict::Legacy, !answered)
            .into_iter()
            .collect();
        fx.push(EraEffect::Note(EraNote::Verdict(Verdict::Legacy)));
        if let Some(supported) = held {
            fx.push(EraEffect::Note(EraNote::StaysLegacy { supported }));
        }
        return fx;
    }
    let supported = match (error.and_then(rejection_versions), held) {
        (Some(named), _) => named,
        (None, Some(held)) => held,
        (None, None) => return Vec::new(),
    };
    let verdict = Verdict::Modern {
        supported: supported.clone(),
    };
    let note = if answered {
        EraNote::Late { supported }
    } else {
        EraNote::Verdict(verdict.clone())
    };
    settle(probe, verdict, !answered)
        .into_iter()
        .chain([EraEffect::Note(note)])
        .collect()
}

/// The in-flight `initialize` never reached the child, so no reply will
/// settle a held answer: it settles itself.
fn init_unsent(probe: &mut Probe) -> Vec<EraEffect> {
    match probe.clone() {
        Probe::Silent {
            held: Some(supported),
        } => {
            let version = settle(
                probe,
                Verdict::Modern {
                    supported: supported.clone(),
                },
                false,
            );
            version
                .into_iter()
                .chain([EraEffect::Note(EraNote::Late { supported })])
                .collect()
        }
        _ => Vec::new(),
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
