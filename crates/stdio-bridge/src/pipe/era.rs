//! The era verdict as a pure transition function: what the bridge knows
//! about which MCP era the child speaks, and what to do when something
//! happens to that knowledge. No I/O, locks, clock or channels; the shell
//! that carries out the effects is `pipe.rs`.

use std::time::{Duration, Instant};

use serde_json::Value;

#[cfg(test)]
mod tests;

/// First protocol revision without `initialize`.
pub(super) const MODERN: &str = "2026-07-28";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// A `DiscoverResult`, or -32020/-32021/-32022. Dual-era if any
    /// version in `supported` sorts before [`MODERN`].
    Modern { supported: Vec<String> },
    /// Any other error, a result without `supportedVersions`, or no answer.
    Legacy,
}

/// The bridge's own `server/discover` to this child process.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Probe {
    NotSent,
    /// `stale`: the first `initialize` succeeded meanwhile, so the answer
    /// goes to whoever waits but is not kept.
    InFlight {
        id: u64,
        stale: bool,
    },
    /// `soft`: the verdict is [`Verdict::Legacy`] only for now, because no
    /// answer came in time or the child answered with an error that does
    /// not say "no such method" (see [`is_soft`]); not because it said it
    /// does not speak 2026. Only then are the rest set: `late` holds the ids
    /// of the probes still outstanding (oldest first, at most
    /// [`PROBE_IDS`]), any of whose answers may upgrade the verdict or make
    /// it explicit; `since` is when the newest probe that was written timed
    /// out or was answered softly; `reprobe` is the id of a background probe
    /// in flight, if any. `soft_answers` counts the soft answers since the
    /// last timeout, which stretch the interval ([`reprobe_wait`]).
    Done {
        verdict: Verdict,
        soft: bool,
        soft_answers: u32,
        late: Vec<u64>,
        since: Instant,
        reprobe: Option<u64>,
    },
}

impl Probe {
    /// A verdict the child gave for good, not one taken from its silence or
    /// from an error that may pass.
    pub(super) fn settled_at(verdict: Verdict, now: Instant) -> Self {
        Probe::Done {
            verdict,
            soft: false,
            soft_answers: 0,
            late: Vec::new(),
            since: now,
            reprobe: None,
        }
    }
}

/// Outstanding probe ids kept for late answers.
pub(super) const PROBE_IDS: usize = 4;
/// The longest a soft verdict waits to be asked again, however many soft
/// answers came in a row.
pub(super) const MAX_REPROBE_WAIT: Duration = Duration::from_secs(600);

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn classify(msg: &Value) -> Verdict {
    if let Some(v) = msg
        .pointer("/result/supportedVersions")
        .filter(|v| v.is_array())
    {
        return Verdict::Modern {
            supported: strings(v),
        };
    }
    match msg.pointer("/error/code").and_then(error_code) {
        Some(-32022) => Verdict::Modern {
            supported: strings(msg.pointer("/error/data/supported").unwrap_or(&Value::Null)),
        },
        Some(-32020 | -32021) => Verdict::Modern {
            supported: Vec::new(),
        },
        _ => Verdict::Legacy,
    }
}

/// How long a soft verdict waits to be asked again: `base` after silence
/// and after the first soft answer, then doubled with each consecutive soft
/// answer, up to [`MAX_REPROBE_WAIT`].
pub(super) fn reprobe_wait(base: Duration, soft_answers: u32) -> Duration {
    let doublings = soft_answers.saturating_sub(1).min(20);
    base.saturating_mul(1 << doublings)
        .min(MAX_REPROBE_WAIT)
        .max(base)
}

/// Whether a legacy answer to the probe may pass: an error other than -32601
/// (a booting modern server can answer -32603 or -32602 once). A result
/// without `supportedVersions` and -32601 are the child saying it has no
/// `server/discover`.
pub(super) fn is_soft(msg: &Value) -> bool {
    msg.get("error").is_some() && msg.pointer("/error/code").and_then(error_code) != Some(-32601)
}

pub(super) fn verdict_note(v: &Verdict) -> String {
    match v {
        Verdict::Modern { supported } if supported.is_empty() => {
            format!("The server speaks MCP {MODERN}.")
        }
        Verdict::Modern { supported } => {
            format!("The server speaks MCP {}.", supported.join(", "))
        }
        Verdict::Legacy => "The server speaks a pre-2026 MCP version.".to_owned(),
    }
}

/// The versions in a `data.supported` list, if there are some and all of
/// them are 2026-07-28 or later.
pub(super) fn modern_versions(v: Option<&Value>) -> Option<Vec<String>> {
    let v = v?;
    let list = strings(v);
    let all_strings = v.as_array().is_some_and(|a| a.len() == list.len());
    (all_strings && !list.is_empty() && list.iter().all(|s| s.as_str() >= MODERN)).then_some(list)
}

/// An `initialize` error that says "there is no `initialize` here": method
/// not found, an unsupported version, or a list of supported versions.
pub(super) fn looks_modern(error: &Value) -> bool {
    matches!(
        error.get("code").and_then(error_code),
        Some(-32601 | -32022)
    ) || error.pointer("/data/supported").is_some()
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
    /// refused, 2026 notifications dropped, and an `initialize` carrying the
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
    /// The child's error to the last forwarded `initialize`; cleared by a
    /// successful one.
    pub(super) init_rejected: &'a mut Option<Value>,
    /// The bridge-wide id counter, bumped only when a probe is started.
    pub(super) next_id: &'a mut u64,
}

/// What [`step`] reads but never changes.
#[derive(Clone, Copy, Debug)]
pub(super) struct EraCtx {
    pub(super) closed: bool,
    /// The re-probe base and the figure in the timeout note.
    pub(super) probe_timeout: Duration,
    pub(super) role: Role,
}

/// The versions a `Modern` bridge names when it refuses 2025 traffic: the
/// 2026 ones its probe listed, else [`MODERN`]; `None` if the probe settled
/// that the server speaks no 2026 version.
fn modern_supported(probe: &Probe) -> Option<Vec<String>> {
    let listed: Vec<String> = match probe {
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: false,
            ..
        } => return None,
        Probe::Done {
            verdict: Verdict::Modern { supported },
            ..
        } => supported
            .iter()
            .filter(|v| v.as_str() >= MODERN)
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    Some(if listed.is_empty() {
        vec![MODERN.to_owned()]
    } else {
        listed
    })
}

/// The versions a child supports, if it is known to be modern-only. In
/// order: a probe answer listing a version before 2026-07-28, or an
/// explicit legacy answer to it, rules it out whatever else was said;
/// the last `initialize` must have been refused in a way that says
/// "there is no `initialize` here" ([`looks_modern`]); then it either
/// names only modern versions itself or, naming none, the probe found no
/// legacy one. A legacy verdict that was only silence or a soft error
/// ([`is_soft`]) does not count.
pub(super) fn modern_only(probe: &Probe, init_rejected: &Option<Value>) -> Option<Vec<String>> {
    match probe {
        Probe::Done {
            verdict: Verdict::Modern { supported },
            ..
        } if supported.iter().any(|v| v.as_str() < MODERN) => return None,
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: false,
            ..
        } => return None,
        _ => {}
    }
    let rejected = init_rejected.as_ref().filter(|e| looks_modern(e))?;
    if let Some(named) = rejected.pointer("/data/supported") {
        return modern_versions(Some(named));
    }
    match probe {
        Probe::Done {
            verdict: Verdict::Modern { supported },
            ..
        } if !supported.is_empty() => Some(supported.clone()),
        _ => None,
    }
}

/// The child's answer to a probe id, classified.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum ProbeReply {
    /// [`classify`] says modern, which wins over [`is_soft`].
    Modern { supported: Vec<String> },
    /// Legacy, and the child said it has no `server/discover`.
    Explicit,
    /// Legacy, but only an error that may pass.
    Soft,
}

impl ProbeReply {
    pub(super) fn of(msg: &Value) -> Self {
        match classify(msg) {
            Verdict::Modern { supported } => ProbeReply::Modern { supported },
            Verdict::Legacy if is_soft(msg) => ProbeReply::Soft,
            Verdict::Legacy => ProbeReply::Explicit,
        }
    }

    fn verdict(&self) -> Verdict {
        match self {
            ProbeReply::Modern { supported } => Verdict::Modern {
                supported: supported.clone(),
            },
            ProbeReply::Explicit | ProbeReply::Soft => Verdict::Legacy,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraEvent {
    /// A 2026 request needs the verdict.
    ModernRequest,
    /// 2025 traffic about to be handled: `initialize`, any non-2026 POST,
    /// GET, DELETE.
    Traffic2025,
    /// A child response with bridge id `id`, before the pending table is
    /// consulted.
    Response { id: u64, reply: ProbeReply },
    /// A probe's deadline passed; `sent`: it reached the stdin queue in time.
    ProbeDeadline { id: u64, sent: bool },
    /// The child's reply to the forwarded `initialize`: its `error`, if any,
    /// and whether it carried a `result`.
    InitReply { error: Option<Value>, ok: bool },
    /// An `initialize` handler is about to relay the child's rejection.
    InitRejectionRelayed { error: Value },
    /// The client of a forwarded 2026 request stopped reading it; `discover`:
    /// it was a `server/discover`.
    Abandoned { discover: bool },
    /// A 2026 notification from a client.
    ModernNotification,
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
    /// Traffic2025 to a modern-only child: refuse.
    RefuseModernOnly { supported: Vec<String> },
    /// Traffic2025 to a `Modern` bridge: refuse; `supported` is `None` when
    /// the probe settled that the server speaks no 2026 version.
    RefuseModernRole { supported: Option<Vec<String>> },
    /// Response: the id is not a probe's; route it through `pending`.
    NotAProbe,
    /// Abandoned: send the child a `notifications/cancelled`, with the 2026
    /// envelope if `enveloped`.
    Cancel { enveloped: bool },
    /// ModernNotification: pass it on.
    Forward,
    /// ModernNotification for a child that is not 2026's: drop it.
    Discard,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum EraNote {
    Verdict(Verdict),
    SoftAnswer,
    LateModern,
    Timeout { after: Duration },
}

impl EraNote {
    pub(super) fn text(&self) -> String {
        match self {
            EraNote::Verdict(v) => verdict_note(v),
            EraNote::SoftAnswer => "The server answered server/discover with an error; taking it for a pre-2026 one for now.".to_owned(),
            EraNote::LateModern => {
                format!("The server answered server/discover late; it speaks MCP {MODERN}.")
            }
            EraNote::Timeout { after } => format!(
                "No answer to server/discover within {} s; taking the server for a pre-2026 one for now.",
                after.as_secs_f64()
            ),
        }
    }
}

/// Applies one event to the era state and says what the shell must do about
/// it, in order. Reads no clock and takes no locks: `now` is the caller's.
pub(super) fn step(
    st: &mut EraState<'_>,
    ev: EraEvent,
    now: Instant,
    ctx: &EraCtx,
) -> Vec<EraEffect> {
    match ev {
        EraEvent::ModernRequest => modern_request(st, now, ctx),
        EraEvent::Traffic2025 => match ctx.role {
            Role::Modern => vec![EraEffect::RefuseModernRole {
                supported: modern_supported(st.probe),
            }],
            Role::Both | Role::Legacy => modern_only(st.probe, st.init_rejected)
                .map(|supported| EraEffect::RefuseModernOnly { supported })
                .into_iter()
                .collect(),
        },
        EraEvent::Abandoned { discover } => match (ctx.role, discover) {
            // A discover costs the child nothing worth cancelling, and a
            // cancellation sent before the child has committed to an era is
            // a message it does not need.
            (Role::Modern, true) => Vec::new(),
            (Role::Modern, false) => vec![EraEffect::Cancel { enveloped: true }],
            (Role::Both | Role::Legacy, _) => vec![EraEffect::Cancel { enveloped: false }],
        },
        EraEvent::ModernNotification => match ctx.role {
            Role::Legacy => vec![EraEffect::Discard],
            Role::Both | Role::Modern => vec![EraEffect::Forward],
        },
        EraEvent::Response { id, reply } => response(st, id, reply, now),
        EraEvent::ProbeDeadline { id, sent } => probe_deadline(st, id, sent, now, ctx),
        EraEvent::InitReply { error, ok } => {
            if let Some(error) = error {
                *st.init_rejected = Some(error);
                st.adopt_init_evidence(now);
            }
            if ok {
                *st.init_rejected = None;
                // A dual-era child may answer differently now: ask again.
                // A verdict that only came from silence or a soft error is
                // as good as none, and the old probes' late answers are no
                // longer evidence.
                match &mut *st.probe {
                    Probe::Done {
                        verdict: Verdict::Modern { .. },
                        ..
                    }
                    | Probe::Done { soft: true, .. } => *st.probe = Probe::NotSent,
                    Probe::InFlight { stale, .. } => *stale = true,
                    _ => {}
                }
            }
            Vec::new()
        }
        EraEvent::InitRejectionRelayed { error } => {
            let may_probe = match ctx.role {
                Role::Legacy => false,
                Role::Both | Role::Modern => true,
            };
            let wanted = !ctx.closed
                && may_probe
                && modern_only(st.probe, st.init_rejected).is_none()
                && error.pointer("/data/supported").is_none()
                && looks_modern(&error);
            if !wanted {
                return Vec::new();
            }
            let id = if matches!(*st.probe, Probe::NotSent) {
                let id = st.alloc_id();
                *st.probe = Probe::InFlight { id, stale: false };
                Some(id)
            } else {
                // A verdict that is only silence is asked again.
                st.reprobe(ctx.probe_timeout, true, now, ctx.closed)
            };
            id.map(|id| EraEffect::SendProbe { id })
                .into_iter()
                .collect()
        }
    }
}

fn modern_request(st: &mut EraState<'_>, now: Instant, ctx: &EraCtx) -> Vec<EraEffect> {
    if ctx.closed {
        return vec![EraEffect::Unavailable];
    }
    match ctx.role {
        Role::Legacy => return vec![EraEffect::Answer(Verdict::Legacy)],
        Role::Both | Role::Modern => {}
    }
    match &*st.probe {
        // A verdict that is only silence is answered from the cache, never
        // waited for; it may start a probe in the background.
        Probe::Done { verdict, .. } => {
            let mut fx = vec![EraEffect::Answer(verdict.clone())];
            if let Some(id) = st.reprobe(ctx.probe_timeout, false, now, ctx.closed) {
                fx.push(EraEffect::SendProbe { id });
            }
            fx
        }
        Probe::InFlight { id, .. } => vec![EraEffect::Wait { id: *id }],
        Probe::NotSent => {
            let id = st.alloc_id();
            *st.probe = Probe::InFlight { id, stale: false };
            vec![EraEffect::Wait { id }, EraEffect::SendProbe { id }]
        }
    }
}

fn response(st: &mut EraState<'_>, id: u64, reply: ProbeReply, now: Instant) -> Vec<EraEffect> {
    match &*st.probe {
        Probe::InFlight { id: pid, stale } if *pid == id => {
            let stale = *stale;
            let verdict = reply.verdict();
            let soft = reply == ProbeReply::Soft;
            let note = if soft {
                EraNote::SoftAnswer
            } else {
                EraNote::Verdict(verdict.clone())
            };
            *st.probe = if stale {
                Probe::NotSent
            } else if soft {
                // The verdict is legacy at once, for whoever waits, and
                // asked again after the interval.
                Probe::Done {
                    verdict: Verdict::Legacy,
                    soft: true,
                    soft_answers: 1,
                    late: Vec::new(),
                    since: now,
                    reprobe: None,
                }
            } else {
                Probe::settled_at(verdict.clone(), now)
            };
            vec![EraEffect::Publish { id, verdict }, EraEffect::Note(note)]
        }
        // Any outstanding probe's modern or explicit answer settles the
        // verdict once; the others' are then no probe's answers at all. A
        // soft answer only consumes its own probe: the others stay valid.
        Probe::Done { late, .. } if late.contains(&id) => match reply {
            ProbeReply::Modern { supported } => {
                *st.probe = Probe::settled_at(Verdict::Modern { supported }, now);
                vec![EraEffect::Note(EraNote::LateModern)]
            }
            ProbeReply::Soft => {
                if let Probe::Done {
                    late,
                    since,
                    reprobe,
                    soft_answers,
                    ..
                } = &mut *st.probe
                {
                    late.retain(|l| *l != id);
                    if *reprobe == Some(id) {
                        *reprobe = None;
                    }
                    *since = now;
                    *soft_answers = soft_answers.saturating_add(1);
                }
                Vec::new()
            }
            ProbeReply::Explicit => {
                *st.probe = Probe::settled_at(Verdict::Legacy, now);
                Vec::new()
            }
        },
        _ => vec![EraEffect::NotAProbe],
    }
}

fn probe_deadline(
    st: &mut EraState<'_>,
    id: u64,
    sent: bool,
    now: Instant,
    ctx: &EraCtx,
) -> Vec<EraEffect> {
    if ctx.closed {
        return Vec::new();
    }
    let stale = match &mut *st.probe {
        Probe::InFlight { id: pid, stale } if *pid == id => *stale,
        Probe::Done {
            late,
            since,
            reprobe,
            soft_answers,
            ..
        } if *reprobe == Some(id) => {
            // A background probe went unanswered: the verdict stays as it
            // was, and a later request may probe again. One that never left
            // the bridge does not count as sent. Silence ends a run of soft
            // answers.
            *reprobe = None;
            if sent {
                *since = now;
                *soft_answers = 0;
            } else {
                late.retain(|l| *l != id);
            }
            return Vec::new();
        }
        _ => return Vec::new(),
    };
    // A probe that never left the bridge can never be answered late: the
    // next request asks again.
    *st.probe = if stale || !sent {
        Probe::NotSent
    } else {
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: true,
            soft_answers: 0,
            late: vec![id],
            since: now,
            reprobe: None,
        }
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

impl EraState<'_> {
    fn alloc_id(&mut self) -> u64 {
        *self.next_id += 1;
        *self.next_id
    }

    /// An `initialize` rejection that names only modern versions settles a
    /// verdict that was only silence or a soft error.
    fn adopt_init_evidence(&mut self, now: Instant) {
        let Some(supported) = self
            .init_rejected
            .as_ref()
            .and_then(|e| modern_versions(e.pointer("/data/supported")))
        else {
            return;
        };
        if matches!(
            *self.probe,
            Probe::Done {
                verdict: Verdict::Legacy,
                soft: true,
                ..
            }
        ) {
            *self.probe = Probe::settled_at(Verdict::Modern { supported }, now);
        }
    }

    /// Starts a background probe for a soft verdict, if none is in flight
    /// and the last one timed out or was answered at least `wait` ago.
    /// Returns its id, to be sent outside the lock.
    pub(super) fn reprobe(
        &mut self,
        base: Duration,
        at_once: bool,
        now: Instant,
        closed: bool,
    ) -> Option<u64> {
        let due = match &*self.probe {
            Probe::Done {
                verdict: Verdict::Legacy,
                soft: true,
                reprobe: None,
                soft_answers,
                since,
                ..
            } => {
                // `at_once`: a modern-looking `initialize` rejection asks
                // without waiting, unless the child has already answered
                // softly, which a client repeating rejected calls must not
                // be able to turn into a probe per call.
                let wait = if at_once && *soft_answers == 0 {
                    Duration::ZERO
                } else {
                    reprobe_wait(base, *soft_answers)
                };
                now.saturating_duration_since(*since) >= wait
            }
            _ => false,
        };
        if !due || closed {
            return None;
        }
        let id = self.alloc_id();
        if let Probe::Done { late, reprobe, .. } = &mut *self.probe {
            if late.len() >= PROBE_IDS {
                late.remove(0);
            }
            late.push(id);
            *reprobe = Some(id);
        }
        Some(id)
    }
}
