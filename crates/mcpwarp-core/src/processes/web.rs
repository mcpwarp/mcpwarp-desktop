//! Servers that serve HTTP themselves (docs/PHASE3.md §10): their port,
//! telling when they listen, finding their MCP endpoint, and reading
//! their output for the address they announce. Shared by the supervisor
//! and the package test.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use url::Url;

use super::packages;
use crate::probe::{self, ProbeResult};

/// The path a web server is reached at until discovery says otherwise.
pub const DEFAULT_PATH: &str = "/mcp";
/// How often [`wait_listening`] looks.
const POLL: Duration = Duration::from_millis(100);
/// One connect attempt.
const CONNECT: Duration = Duration::from_millis(500);

/// Whether a server's output reads like a web server starting (`listening
/// on port 3000`, `Uvicorn running on http://127.0.0.1:8000`, Nest's
/// `Mapped {/, POST} route`): `None` if not, else the first plausible port
/// it names. A bare URL isn't a sign (servers print the APIs they call);
/// lines about stdio, stdin or stdout are a stdio server talking.
pub fn http_chatter(lines: &[String]) -> Option<Option<u16>> {
    const SIGNS: [&str; 7] = [
        "listening",
        "mapped {",
        "started on",
        "server running",
        "running on http",
        "listening on http",
        "available at http",
    ];
    let mut seen = false;
    let mut port = None;
    for line in lines {
        let l = line.to_ascii_lowercase();
        if ["stdio", "stdin", "stdout"].iter().any(|s| l.contains(s)) {
            continue;
        }
        let named = named_port(&l);
        if named.is_some() || SIGNS.iter().any(|s| l.contains(s)) {
            seen = true;
            let in_url = ["http://", "https://"].iter().find_map(|scheme| {
                l.match_indices(scheme)
                    .find_map(|(i, s)| url_port(&l[i + s.len()..]))
            });
            port = port.or(in_url).or(named);
        }
    }
    seen.then_some(port)
}

/// `port 3000` as a word of its own (not `report 2026`, `support 12`).
fn named_port(l: &str) -> Option<u16> {
    l.match_indices("port ").find_map(|(i, s)| {
        let word_start = l[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        word_start.then(|| number(&l[i + s.len()..])).flatten()
    })
}

/// `host:port/…` (also `[::1]:port`) → the port.
fn url_port(rest: &str) -> Option<u16> {
    let authority = rest.split(['/', ' ', ')', ',']).next()?;
    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    number(port)
}

/// 2–5 digits making a port a server would listen on (80 and up).
fn number(s: &str) -> Option<u16> {
    let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
    if !(2..=5).contains(&digits.len()) {
        return None;
    }
    digits.parse::<u16>().ok().filter(|p| *p >= 80)
}

/// The last [`packages::TAIL`] lines of a child's output.
pub(crate) struct Tail(Mutex<VecDeque<String>>);

impl Tail {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(VecDeque::new())))
    }

    pub(crate) fn push(&self, line: &str) {
        let mut t = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if t.len() == packages::TAIL {
            t.pop_front();
        }
        t.push_back(line.to_owned());
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// A free loopback port: `127.0.0.1:0` bound and released at once. The
/// child binds it a moment later; another program taking it in between is
/// rare and shows as the child failing to listen.
pub(crate) fn free_port() -> io::Result<u16> {
    bind_briefly((Ipv4Addr::LOCALHOST, 0))
}

/// Binds `addr` and closes it again with no spawn in between
/// ([`stdio_bridge::FORK_LOCK`]): a server we start at that instant would
/// otherwise keep the socket, and with it the port, open.
fn bind_briefly(addr: impl ToSocketAddrs) -> io::Result<u16> {
    let _no_fork = stdio_bridge::FORK_LOCK
        .read()
        .unwrap_or_else(|e| e.into_inner());
    let l = std::net::TcpListener::bind(addr)?;
    l.local_addr().map(|a| a.port())
}

/// [`free_port`], skipping one [`port_taken`] says is in use after all.
pub(crate) async fn pick_port() -> io::Result<u16> {
    for _ in 0..4 {
        let p = free_port()?;
        if !port_taken(p).await {
            return Ok(p);
        }
    }
    free_port()
}

/// Whether some program holds `port`: something accepts on loopback
/// (v4 or v6), or `0.0.0.0:port` can't be bound. A loopback bind alone
/// isn't enough: std sets `SO_REUSEADDR`, which on macOS lets it succeed
/// next to a socket on `0.0.0.0` or `[::]` (Node's default).
pub(crate) async fn port_taken(port: u16) -> bool {
    listening_on(port).await.is_some() || bind_briefly((Ipv4Addr::UNSPECIFIED, port)).is_err()
}

/// The port a line of output says the program serves on, if one does:
/// a line with a serving sign (`listening`, `running on`, `started on`,
/// `available at`, `server running`) and a port in its URL or as `port N`.
/// Stricter than [`http_chatter`]: lines about connecting to something
/// (`connected to Ollama on port 11434`) or about stdio never count.
pub fn announced_port(lines: &[String]) -> Option<u16> {
    const SERVING: [&str; 6] = [
        "listening",
        "running on",
        "running at",
        "started on",
        "available at",
        "server running",
    ];
    lines.iter().find_map(|line| {
        let l = line.to_ascii_lowercase();
        if ["stdio", "stdin", "stdout", "connect"]
            .iter()
            .any(|s| l.contains(s))
            || !SERVING.iter().any(|s| l.contains(s))
        {
            return None;
        }
        ["http://", "https://"]
            .iter()
            .find_map(|scheme| {
                l.match_indices(scheme)
                    .find_map(|(i, s)| url_port(&l[i + s.len()..]))
            })
            .or_else(|| named_port(&l))
    })
}

/// `http://<addr><path>`; `[::1]` stays bracketed.
pub fn local_url(addr: SocketAddr, path: &str) -> Url {
    format!("http://{addr}{path}")
        .parse()
        .expect("a valid loopback URL")
}

/// Where something accepts connections on `port`: `127.0.0.1` first, then
/// `[::1]` (a server that binds `localhost` may get only the IPv6 one).
/// A connection to itself (the OS picked `port` as the probe's own source
/// port, possible since picked ports come from the same range) isn't a
/// listener.
async fn listening_on(port: u16) -> Option<SocketAddr> {
    for ip in [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ] {
        if let Ok(Ok(s)) = tokio::time::timeout(CONNECT, tokio::net::TcpStream::connect(ip)).await
            && s.local_addr().ok() != Some(ip)
        {
            return Some(ip);
        }
    }
    None
}

/// Waits until the child listens. Each round checks, in this order:
/// `port` (the one in its `PORT`), `hint` (a port an earlier test named),
/// then a port its output announces ([`announced_port`]). Ports in
/// `foreign` (listening before the child started) never count. The
/// caller makes sure `port` itself was free before the launch. `None`
/// after `limit`, which bounds the whole wait.
pub(crate) async fn wait_listening(
    port: u16,
    hint: Option<u16>,
    foreign: &[u16],
    tail: &Tail,
    limit: Duration,
) -> Option<SocketAddr> {
    let wait = async {
        loop {
            if let Some(a) = listening_on(port).await {
                return a;
            }
            let announced = announced_port(&tail.lines());
            for other in [hint, announced].into_iter().flatten() {
                if other != port
                    && !foreign.contains(&other)
                    && let Some(a) = listening_on(other).await
                {
                    return a;
                }
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::time::timeout(limit, wait).await.ok()
}

/// Of `candidates`, the ports something already listens on: checked
/// before a launch, so a port another program holds is never mistaken for
/// the child's.
pub(crate) async fn listening_now(candidates: impl IntoIterator<Item = u16>) -> Vec<u16> {
    let mut out = Vec::new();
    for p in candidates {
        if listening_on(p).await.is_some() {
            out.push(p);
        }
    }
    out
}

/// Where MCP answers at `addr`: `path` as given, or else the first of
/// [`probe::DISCOVERY_PATHS`] that answers an `initialize`. `Err` lists
/// the URLs tried.
pub(crate) async fn find_endpoint(
    addr: SocketAddr,
    path: Option<&str>,
) -> Result<String, Vec<String>> {
    let Ok(client) = crate::tls::loopback_client() else {
        return Err(Vec::new());
    };
    match path {
        Some(p) => {
            let url = local_url(addr, p).to_string();
            match probe::probe_with(&client, &url).await {
                ProbeResult::Ok(_) => Ok(p.to_owned()),
                _ => Err(vec![url]),
            }
        }
        None => {
            let base = local_url(addr, "/").to_string();
            let d = probe::discover_with(&client, &base).await;
            match d.result {
                ProbeResult::Ok(_) => Ok(Url::parse(&d.url)
                    .map(|u| u.path().to_owned())
                    .unwrap_or_else(|_| DEFAULT_PATH.to_owned())),
                _ => Err(d.tried),
            }
        }
    }
}

/// `/mcp, /` from the URLs [`find_endpoint`] tried, for messages.
pub(crate) fn tried_paths(tried: &[String]) -> String {
    let paths: Vec<String> = tried
        .iter()
        .filter_map(|u| Url::parse(u).ok().map(|u| u.path().to_owned()))
        .collect();
    if paths.is_empty() {
        probe::DISCOVERY_PATHS.join(", ")
    } else {
        paths.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &[&str]) -> Vec<String> {
        s.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn web_servers_are_told_from_stdio_servers() {
        let nest = lines(&[
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [NestFactory] Starting Nest application...",
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [RoutesResolver] McpController {/}:",
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [RouterExplorer] Mapped {/, POST} route +2ms",
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [NestApplication] Nest application successfully started +1ms",
        ]);
        assert_eq!(http_chatter(&nest), Some(None));
        let express = lines(&["Loaded 12 tools", "MCP server listening on port 3000"]);
        assert_eq!(http_chatter(&express), Some(Some(3000)));
        let uvicorn = lines(&[
            "INFO:     Started server process [4242]",
            "INFO:     Waiting for application startup.",
            "INFO:     Application startup complete.",
            "INFO:     Uvicorn running on http://127.0.0.1:8000 (Press CTRL+C to quit)",
        ]);
        assert_eq!(http_chatter(&uvicorn), Some(Some(8000)));
        // The address beats a port named elsewhere; IPv6 works too.
        assert_eq!(
            http_chatter(&lines(&[
                "port 99999 is taken, trying another",
                "Server running at http://[::1]:5173/"
            ])),
            Some(Some(5173))
        );
        assert_eq!(
            http_chatter(&lines(&["Started on PORT 8080"])),
            Some(Some(8080))
        );
        // Normal stdio servers, including ones that say "server running".
        let stdio = lines(&[
            "Secure MCP Filesystem Server running on stdio",
            "Allowed directories: [ '/Users/me/Documents' ]",
            "GitHub MCP Server running on stdio",
            "Starting server with 3 tools",
            "Using API key from GITHUB_PERSONAL_ACCESS_TOKEN",
            "Error: missing token, see the README",
        ]);
        assert_eq!(http_chatter(&stdio), None);
        assert_eq!(http_chatter(&[]), None);
        // "port" only as a word of its own, and only a port from 80 up.
        assert_eq!(http_chatter(&lines(&["support 12 file types"])), None);
        assert_eq!(http_chatter(&lines(&["report 2026"])), None);
        assert_eq!(http_chatter(&lines(&["retrying in port 12 s"])), None);
        // A URL it talks to isn't one it serves; `route` alone says nothing.
        assert_eq!(
            http_chatter(&lines(&["Connecting to Ollama at http://localhost:11434"])),
            None
        );
        assert_eq!(http_chatter(&lines(&["registered tool plan_route"])), None);
        assert_eq!(
            http_chatter(&lines(&[
                "Reading requests from stdin, answering on stdout"
            ])),
            None
        );
        // https too.
        assert_eq!(
            http_chatter(&lines(&["Listening on https://0.0.0.0:8443"])),
            Some(Some(8443))
        );
        assert_eq!(
            http_chatter(&lines(&["Docs available at http://localhost:4000/docs"])),
            Some(Some(4000))
        );
    }

    #[tokio::test]
    async fn free_ports_are_free_and_taken_ones_are_not() {
        let p = pick_port().await.unwrap();
        assert!(p > 0);
        assert!(!port_taken(p).await);
        let held = std::net::TcpListener::bind(("127.0.0.1", p)).unwrap();
        assert!(port_taken(p).await);
        drop(held);
        assert_eq!(
            local_url(SocketAddr::from((Ipv6Addr::LOCALHOST, 3000)), "/mcp").as_str(),
            "http://[::1]:3000/mcp"
        );
    }

    /// Node's default: a socket on all interfaces. A plain loopback bind
    /// would succeed next to it on macOS (`SO_REUSEADDR`); this must not.
    #[tokio::test]
    async fn a_port_held_on_all_interfaces_is_taken() {
        let held = {
            let _no_fork = stdio_bridge::FORK_LOCK
                .read()
                .unwrap_or_else(|e| e.into_inner());
            std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap()
        };
        let p = held.local_addr().unwrap().port();
        assert!(port_taken(p).await);
        drop(held);
        // A child forked while it was open has exec'd, closing its copy.
        drop(
            stdio_bridge::FORK_LOCK
                .read()
                .unwrap_or_else(|e| e.into_inner()),
        );
        assert!(!port_taken(p).await);
    }

    #[test]
    fn only_serving_lines_announce_a_port() {
        assert_eq!(
            announced_port(&lines(&["MCP server listening on port 3000"])),
            Some(3000)
        );
        assert_eq!(
            announced_port(&lines(&["Uvicorn running on http://127.0.0.1:8000"])),
            Some(8000)
        );
        // Ports it talks to, or merely names, aren't ones it serves.
        for l in [
            "connected to Ollama on port 11434",
            "Connecting to http://localhost:5432, listening for jobs",
            "retrying port 8080",
            "Docs at http://localhost:4000/docs",
            "listening on stdio",
        ] {
            assert_eq!(announced_port(&lines(&[l])), None, "{l}");
        }
    }

    #[tokio::test]
    async fn listening_is_seen_on_the_port_the_hint_or_the_announcement() {
        let tail = Tail::new();
        let quiet = free_port().unwrap();
        // Nothing listens: gives up after the limit, and not much later.
        let started = std::time::Instant::now();
        assert_eq!(
            wait_listening(quiet, None, &[], &tail, Duration::from_millis(250)).await,
            None
        );
        assert!(started.elapsed() < Duration::from_millis(1000));
        // Ours.
        let ours = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = ours.local_addr().unwrap().port();
        assert_eq!(
            wait_listening(p, None, &[], &tail, Duration::from_secs(2)).await,
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, p)))
        );
        // It ignored PORT: found through a hint, or through what it said.
        assert_eq!(
            wait_listening(quiet, Some(p), &[], &tail, Duration::from_secs(2)).await,
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, p)))
        );
        // ...unless that port was another program's before the start.
        assert_eq!(
            wait_listening(quiet, Some(p), &[p], &tail, Duration::from_millis(250)).await,
            None
        );
        tail.push(&format!("Server listening on http://localhost:{p}"));
        assert_eq!(
            wait_listening(quiet, None, &[], &tail, Duration::from_secs(2)).await,
            Some(SocketAddr::from((Ipv4Addr::LOCALHOST, p)))
        );
        assert_eq!(listening_now([p, quiet]).await, vec![p]);
        assert_eq!(
            tried_paths(&[
                "http://127.0.0.1:1/mcp".into(),
                "http://127.0.0.1:1/".into()
            ]),
            "/mcp, /"
        );
    }
}
