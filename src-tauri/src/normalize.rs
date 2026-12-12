//! Turns what a user types for "Running on my computer" into a local MCP URL.
//! Mirrors `src/lib/normalize.ts`; the UI normalises first, this keeps the
//! commands safe for any caller.

use url::Url;

/// Path appended to an address typed without one.
pub const DEFAULT_MCP_PATH: &str = "/mcp";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalUrl {
    pub url: Url,
    /// The input named a path (even just `/`). Without one, `url` carries
    /// [`DEFAULT_MCP_PATH`] and the real path is worth discovering.
    pub path_explicit: bool,
}

/// [`parse_local`] without the explicit-path flag.
pub fn local_url(input: &str) -> Result<Url, String> {
    parse_local(input).map(|l| l.url)
}

/// `3000` or `:3000` → `http://127.0.0.1:3000/mcp`; `localhost:8080` →
/// `http://localhost:8080/mcp`; a URL with no path gets `/mcp`. A path that
/// is typed, `3000/` or `3000/foo` included, is kept as is. Only `http://`
/// is accepted.
pub fn parse_local(input: &str) -> Result<LocalUrl, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("Enter a port number or an address.".into());
    }
    let after_colon = s.strip_prefix(':').unwrap_or(s);
    let (digits, tail) = match after_colon.find(['/', '?', '#']) {
        Some(i) => after_colon.split_at(i),
        None => (after_colon, ""),
    };
    if is_digits(digits) {
        let port = port_number(digits)?;
        let path_explicit = tail.starts_with('/');
        let path = if path_explicit { "" } else { DEFAULT_MCP_PATH };
        let url = Url::parse(&format!("http://127.0.0.1:{port}{path}{tail}"))
            .map_err(|_| NOT_AN_ADDRESS.to_owned())?;
        return Ok(LocalUrl {
            url: tidy(url),
            path_explicit,
        });
    }
    // `http:/localhost:3000`: a scheme with one slash is a typo.
    if let Some((scheme, after)) = s.split_once(':')
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && after.starts_with('/')
        && !after.starts_with("//")
    {
        return Err(NOT_AN_ADDRESS.into());
    }
    let (with_scheme, rest) = match s.find("://") {
        Some(i) => (s.to_owned(), &s[i + 3..]),
        None => (format!("http://{s}"), s),
    };
    let authority_end = rest.find(['/', '\\', '?', '#']);
    let path_explicit = authority_end.is_some_and(|i| matches!(rest.as_bytes()[i], b'/' | b'\\'));
    let authority = &rest[..authority_end.unwrap_or(rest.len())];
    let host = if authority.starts_with('[') {
        authority
    } else {
        authority.split(':').next().unwrap_or("")
    };
    // No user names or passwords, and no host that the URL parser would turn
    // into an IPv4 address (`3141:80` → 0.0.12.69, `１２３` → 0.0.0.123).
    if authority.contains('@') || !host.is_ascii() || is_digits(host) {
        return Err(NOT_AN_ADDRESS.into());
    }
    let mut url = Url::parse(&with_scheme).map_err(|_| NOT_AN_ADDRESS.to_owned())?;
    match url.scheme() {
        "http" => {}
        "https" => {
            return Err(
                "Use an http:// address. Servers on your computer don't need https.".into(),
            );
        }
        other => return Err(format!("Only http:// addresses work here, not {other}://.")),
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("The address needs a host, like localhost.".into());
    }
    if url.port() == Some(0) {
        return Err(PORT_RANGE.into());
    }
    if !path_explicit && matches!(url.path(), "" | "/") {
        url.set_path(DEFAULT_MCP_PATH);
    }
    Ok(LocalUrl {
        url: tidy(url),
        path_explicit,
    })
}

/// Drops a fragment and an empty `?`: neither reaches the server.
fn tidy(mut url: Url) -> Url {
    url.set_fragment(None);
    if url.query() == Some("") {
        url.set_query(None);
    }
    url
}

const PORT_RANGE: &str = "Port numbers go from 1 to 65535.";
const NOT_AN_ADDRESS: &str = "That doesn't look like a web address or a port number.";

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn port_number(digits: &str) -> Result<u16, String> {
    match digits.parse::<u32>() {
        Ok(p) if (1..=65535).contains(&p) => Ok(p as u16),
        _ => Err(PORT_RANGE.into()),
    }
}

/// Only http(s) links leave the app.
pub fn external_url(input: &str) -> Result<Url, String> {
    let url = Url::parse(input.trim()).map_err(|_| "That link is not valid.".to_owned())?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        _ => Err("Only web links can be opened.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(input: &str) -> String {
        local_url(input).unwrap().to_string()
    }

    /// Shared with `src/lib/normalize.test.ts`, so both sides agree.
    #[test]
    fn shared_fixture() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../tests/fixtures/normalize.json")).unwrap();
        assert!(cases.len() > 20);
        for c in cases {
            let input = c["input"].as_str().unwrap();
            match (c["url"].as_str(), c["error"].as_str()) {
                (Some(url), None) => assert_eq!(
                    parse_local(input).map(|l| (l.url.to_string(), l.path_explicit)),
                    Ok((
                        url.to_owned(),
                        c["path_explicit"].as_bool().expect("path_explicit")
                    )),
                    "input {input:?}"
                ),
                (None, Some(err)) => {
                    let got = local_url(input);
                    assert!(
                        got.as_ref().is_err_and(|e| e.contains(err)),
                        "input {input:?}: expected an error containing {err:?}, got {got:?}"
                    );
                }
                _ => panic!("bad fixture case {c}"),
            }
        }
    }

    #[test]
    fn ports_become_loopback_urls() {
        assert_eq!(ok("3000"), "http://127.0.0.1:3000/mcp");
        assert_eq!(ok(" :8080 "), "http://127.0.0.1:8080/mcp");
        assert!(local_url("0").is_err());
        assert!(local_url("65536").is_err());
        assert!(local_url("99999999999").is_err());
    }

    #[test]
    fn missing_scheme_and_path_are_filled_in() {
        assert_eq!(ok("localhost:3000"), "http://localhost:3000/mcp");
        assert_eq!(ok("http://127.0.0.1:3000"), "http://127.0.0.1:3000/mcp");
        assert!(!parse_local("localhost:3000").unwrap().path_explicit);
        assert_eq!(
            ok("http://localhost:9000/api/mcp"),
            "http://localhost:9000/api/mcp"
        );
        assert_eq!(ok("http://[::1]:3000"), "http://[::1]:3000/mcp");
        assert_eq!(ok("http://box.lan/x?y=1"), "http://box.lan/x?y=1");
    }

    #[test]
    fn a_typed_path_is_kept() {
        for (input, url) in [
            ("3141/", "http://127.0.0.1:3141/"),
            (":3141/foo", "http://127.0.0.1:3141/foo"),
            ("localhost:3141/", "http://localhost:3141/"),
            ("http://127.0.0.1:3000/", "http://127.0.0.1:3000/"),
        ] {
            let l = parse_local(input).unwrap();
            assert_eq!((l.url.as_str(), l.path_explicit), (url, true), "{input}");
        }
        assert!(local_url("0/").is_err());
    }

    #[test]
    fn rejects_non_http() {
        assert!(local_url("").is_err());
        assert!(local_url("   ").is_err());
        assert!(
            local_url("https://localhost:3000")
                .unwrap_err()
                .contains("http://")
        );
        assert!(local_url("ftp://localhost").is_err());
        assert!(local_url("http://").is_err());
        assert!(local_url("not a url at all").is_err());
    }

    #[test]
    fn external_urls_are_web_only() {
        assert!(external_url("https://web.mcpwarp.io/settings").is_ok());
        assert!(external_url("http://localhost:1/").is_ok());
        assert!(external_url("file:///etc/passwd").is_err());
        assert!(external_url("javascript:alert(1)").is_err());
        assert!(external_url("nope").is_err());
    }
}
