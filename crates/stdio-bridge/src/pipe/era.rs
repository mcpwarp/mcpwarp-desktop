//! The era verdict as a pure transition function: what the bridge knows
//! about which MCP era the child speaks, and what to do when something
//! happens to that knowledge. No I/O, locks, clock or channels; the shell
//! that carries out the effects is `pipe.rs`.

use std::time::Duration;

use serde_json::Value;

#[cfg(test)]
mod tests;

/// First protocol revision without `initialize`.
pub(super) const MODERN: &str = "2026-07-28";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// A `DiscoverResult` listing, or a -32022 error naming, at least one
    /// version of 2026-07-28 or later; `supported` holds those versions only.
    Modern { supported: Vec<String> },
    /// Any other answer, or no answer in time.
    Legacy,
}

/// The bridge's own `server/discover` to this child process.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Probe {
    NotSent,
    InFlight {
        id: u64,
    },
    /// The deadline of probe `id` passed with no answer; the child is served
    /// as [`Verdict::Legacy`] for now. `held`: a modern answer that came
    /// while an `initialize` was in flight, kept until that reply says which
    /// of the two the child honours.
    Silent {
        id: u64,
        held: Option<Vec<String>>,
    },
    /// The verdict is final. `late`: the id of a probe whose answer never
    /// came, so that a later answer to it can be recognised.
    Settled {
        verdict: Verdict,
        late: Option<u64>,
    },
}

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
fn protocols(supported: &[String]) -> String {
    let noun = if supported.len() == 1 {
        "protocol"
    } else {
        "protocols"
    };
    format!("MCP v2 ({noun} {})", supported.join(", "))
}

pub(super) fn verdict_note(v: &Verdict) -> String {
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

/// Which era's traffic a bridge lets through to its child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only tests build one-era bridges")
)]
pub(crate) enum Role {
    /// Both, for a child shared by every client: the era is found out by
    /// probing and by what `initialize` answers.
    Both,
    /// 2025 only (`initialize`, sessions). The first line the child sees is a
    /// client's own `initialize`; the bridge never writes a `server/discover`
    /// of its own, and nothing enveloped is forwarded: 2026 requests are
    /// refused as are 2026 notifications, and an `initialize` carrying the
    /// 2026 envelope is refused with a 400, since a server that locks its era
    /// on the first claim would take it for a 2026 one.
    Legacy,
    /// 2026-07-28 only. Every line the bridge writes carries the 2026
    /// envelope or is a response; 2025 traffic is refused.
    Modern,
}

/// What [`step`] may change, borrowed out of the bridge's state.
pub(super) struct EraState<'a> {
    pub(super) probe: &'a mut Probe,
    /// The bridge-wide id counter, bumped only when a probe is started.
    pub(super) next_id: &'a mut u64,
}

/// What [`step`] reads but never changes.
#[derive(Clone, Copy, Debug)]
pub(super) struct EraCtx {
    pub(super) closed: bool,
    /// The figure in the timeout note.
    pub(super) probe_timeout: Duration,
    pub(super) role: Role,
    /// An `initialize` is on its way to the child or awaiting its reply.
    pub(super) init_in_flight: bool,
}

/// The versions a `Modern` bridge names when it refuses 2025 traffic: the
/// 2026 ones its probe listed, else [`MODERN`]; `None` if the probe settled
/// that the server speaks no 2026 version.
fn modern_supported(probe: &Probe) -> Option<Vec<String>> {
    match probe {
        Probe::Settled {
            verdict: Verdict::Legacy,
            ..
        } => None,
        Probe::Settled {
            verdict: Verdict::Modern { supported },
            ..
        } => Some(supported.clone()),
        _ => Some(vec![MODERN.to_owned()]),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraEvent {
    /// A 2026 request or notification needs the verdict.
    ModernRequest,
    /// 2025 traffic about to be handled: `initialize`, any non-2026 POST,
    /// GET, DELETE.
    Traffic2025,
    /// A child response with bridge id `id`, before the pending table is
    /// consulted; `verdict` is [`classify`] of it.
    Response { id: u64, verdict: Verdict },
    /// A probe's deadline passed; `sent`: it reached the stdin queue in time.
    ProbeDeadline { id: u64, sent: bool },
    /// The child's reply to the forwarded `initialize`: its `error`, if any,
    /// and whether it carried a `result`.
    InitReply { error: Option<Value>, ok: bool },
    /// The client of a forwarded 2026 request stopped reading it; `discover`:
    /// it was a `server/discover`.
    Abandoned { discover: bool },
    /// The in-flight `initialize` ended without reaching the child.
    InitUnsent,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraEffect {
    /// ModernRequest while closed.
    Unavailable,
    /// ModernRequest answered from the cached verdict.
    Answer(Verdict),
    /// ModernRequest waits for the result of probe `id` or a newer one.
    Wait { id: u64 },
    /// Write probe `id` and arm its deadline.
    SendProbe { id: u64 },
    /// Hand probe `id`'s verdict to whoever waits.
    Publish { id: u64, verdict: Verdict },
    /// A log line.
    Note(EraNote),
    /// Traffic2025 to a `Modern` bridge: refuse; `supported` is `None` when
    /// the probe settled that the server speaks no 2026 version.
    RefuseModernRole { supported: Option<Vec<String>> },
    /// Response: the id is not a probe's; route it through `pending`.
    NotAProbe,
    /// Abandoned: send the child a `notifications/cancelled`, with the 2026
    /// envelope if `enveloped`.
    Cancel { enveloped: bool },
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
        }
    }
}

/// Applies one event to the era state and says what the shell must do about
/// it, in order. Reads no clock and takes no locks.
pub(super) fn step(st: &mut EraState<'_>, ev: EraEvent, ctx: &EraCtx) -> Vec<EraEffect> {
    match ev {
        EraEvent::ModernRequest => modern_request(st, ctx),
        EraEvent::Traffic2025 => match ctx.role {
            Role::Modern => vec![EraEffect::RefuseModernRole {
                supported: modern_supported(st.probe),
            }],
            Role::Both | Role::Legacy => Vec::new(),
        },
        EraEvent::Abandoned { discover } => match (ctx.role, discover) {
            // A discover costs the child nothing worth cancelling, and a
            // cancellation sent before the child has committed to an era is
            // a message it does not need.
            (Role::Both | Role::Modern, true) => Vec::new(),
            (Role::Both | Role::Modern, false) => vec![EraEffect::Cancel { enveloped: true }],
            (Role::Legacy, _) => vec![EraEffect::Cancel { enveloped: false }],
        },
        EraEvent::Response { id, verdict } => response(st, id, verdict, ctx),
        EraEvent::ProbeDeadline { id, sent } => probe_deadline(st, id, sent, ctx),
        EraEvent::InitReply { error, ok } => init_reply(st, error.as_ref(), ok),
        EraEvent::InitUnsent => init_unsent(st),
    }
}

fn modern_request(st: &mut EraState<'_>, ctx: &EraCtx) -> Vec<EraEffect> {
    if ctx.closed {
        return vec![EraEffect::Unavailable];
    }
    match ctx.role {
        Role::Legacy => return vec![EraEffect::Answer(Verdict::Legacy)],
        Role::Both | Role::Modern => {}
    }
    match &*st.probe {
        Probe::Settled { verdict, .. } => vec![EraEffect::Answer(verdict.clone())],
        Probe::Silent { .. } => vec![EraEffect::Answer(Verdict::Legacy)],
        Probe::InFlight { id } => vec![EraEffect::Wait { id: *id }],
        Probe::NotSent => {
            let id = st.alloc_id();
            *st.probe = Probe::InFlight { id };
            vec![EraEffect::Wait { id }, EraEffect::SendProbe { id }]
        }
    }
}

fn response(st: &mut EraState<'_>, id: u64, verdict: Verdict, ctx: &EraCtx) -> Vec<EraEffect> {
    match std::mem::replace(st.probe, Probe::NotSent) {
        Probe::InFlight { id: pid } if pid == id => {
            let note = EraNote::Verdict(verdict.clone());
            *st.probe = Probe::Settled {
                verdict: verdict.clone(),
                late: None,
            };
            vec![EraEffect::Publish { id, verdict }, EraEffect::Note(note)]
        }
        Probe::Silent { id: pid, .. } if pid == id => match verdict {
            Verdict::Modern { supported } if ctx.init_in_flight => {
                *st.probe = Probe::Silent {
                    id: pid,
                    held: Some(supported),
                };
                Vec::new()
            }
            Verdict::Modern { supported } => {
                let note = EraNote::Late {
                    supported: supported.clone(),
                };
                *st.probe = Probe::Settled {
                    verdict: Verdict::Modern { supported },
                    late: None,
                };
                vec![EraEffect::Note(note)]
            }
            Verdict::Legacy => {
                *st.probe = Probe::Settled {
                    verdict: Verdict::Legacy,
                    late: None,
                };
                Vec::new()
            }
        },
        Probe::Settled {
            verdict: settled,
            late: Some(late),
        } if late == id => {
            let fx = match (&settled, verdict) {
                (Verdict::Legacy, Verdict::Modern { supported }) => {
                    vec![EraEffect::Note(EraNote::StaysLegacy { supported })]
                }
                _ => Vec::new(),
            };
            *st.probe = Probe::Settled {
                verdict: settled,
                late: None,
            };
            fx
        }
        other => {
            *st.probe = other;
            vec![EraEffect::NotAProbe]
        }
    }
}

fn probe_deadline(st: &mut EraState<'_>, id: u64, sent: bool, ctx: &EraCtx) -> Vec<EraEffect> {
    if ctx.closed {
        return Vec::new();
    }
    if !matches!(&*st.probe, Probe::InFlight { id: pid } if *pid == id) {
        return Vec::new();
    }
    // A probe that never left the bridge can never be answered late: the
    // next request asks again.
    *st.probe = if sent {
        Probe::Silent { id, held: None }
    } else {
        Probe::NotSent
    };
    vec![
        EraEffect::Publish {
            id,
            verdict: Verdict::Legacy,
        },
        EraEffect::Note(EraNote::Timeout {
            after: ctx.probe_timeout,
        }),
    ]
}

/// The child's reply to the forwarded `initialize`. A probe in flight is left
/// to its own answer; a silent child is settled by what the reply shows; a
/// settled verdict never changes.
fn init_reply(st: &mut EraState<'_>, error: Option<&Value>, ok: bool) -> Vec<EraEffect> {
    match std::mem::replace(st.probe, Probe::NotSent) {
        Probe::Silent { id, held } => {
            if ok {
                return match held {
                    Some(supported) => {
                        *st.probe = Probe::Settled {
                            verdict: Verdict::Legacy,
                            late: None,
                        };
                        vec![EraEffect::Note(EraNote::StaysLegacy { supported })]
                    }
                    None => {
                        *st.probe = Probe::Settled {
                            verdict: Verdict::Legacy,
                            late: Some(id),
                        };
                        Vec::new()
                    }
                };
            }
            // Without a held answer the probe has not answered, late or not.
            let answered = held.is_some();
            let supported = match (error.and_then(rejection_versions), held) {
                (Some(named), _) => named,
                (None, Some(held)) => held,
                (None, None) => {
                    *st.probe = Probe::Silent { id, held: None };
                    return Vec::new();
                }
            };
            let verdict = Verdict::Modern {
                supported: supported.clone(),
            };
            let note = if answered {
                EraNote::Late { supported }
            } else {
                EraNote::Verdict(verdict.clone())
            };
            *st.probe = Probe::Settled {
                verdict,
                late: (!answered).then_some(id),
            };
            vec![EraEffect::Note(note)]
        }
        other => {
            *st.probe = other;
            Vec::new()
        }
    }
}

/// The in-flight `initialize` never reached the child, so no reply will
/// settle a held answer: it settles itself.
fn init_unsent(st: &mut EraState<'_>) -> Vec<EraEffect> {
    match std::mem::replace(st.probe, Probe::NotSent) {
        Probe::Silent {
            held: Some(supported),
            ..
        } => {
            *st.probe = Probe::Settled {
                verdict: Verdict::Modern {
                    supported: supported.clone(),
                },
                late: None,
            };
            vec![EraEffect::Note(EraNote::Late { supported })]
        }
        other => {
            *st.probe = other;
            Vec::new()
        }
    }
}

impl EraState<'_> {
    fn alloc_id(&mut self) -> u64 {
        *self.next_id += 1;
        *self.next_id
    }
}
