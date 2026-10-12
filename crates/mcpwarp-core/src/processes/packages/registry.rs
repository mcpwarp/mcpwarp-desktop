//! Registry lookups (docs/PHASE3.md §4, "Resolving latest"): the public
//! npm and PyPI JSON APIs, for the latest version, recent versions (for the
//! version picker that comes later), a description and npm's program
//! names, plus npm's search for the form's autocomplete. Private registries
//! are out of scope.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::config::{Registry, exact_version, valid_package_name};

/// Where the registries are; tests point these at a local fake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registries {
    pub npm: String,
    pub pypi: String,
}

impl Default for Registries {
    fn default() -> Self {
        Self {
            npm: "https://registry.npmjs.org".into(),
            pypi: "https://pypi.org".into(),
        }
    }
}

/// Versions listed, newest first.
pub const RECENT: usize = 20;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum Lookup {
    Found(Found),
    Missing(Missing),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Found {
    /// Always `true`; the UI tells the two shapes apart by it.
    pub found: bool,
    pub registry: Registry,
    /// The name as the registry spells it.
    pub package: String,
    /// The version asked for, or the latest.
    pub version: String,
    pub latest: String,
    /// Recent stable versions, newest first, at most [`RECENT`].
    pub versions: Vec<String>,
    pub description: Option<String>,
    pub homepage: Option<String>,
    /// npm's program names for `version` (`None` for PyPI, which only
    /// knows them after the install).
    pub bins: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MissReason {
    NotFound,
    NoVersion,
    Offline,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Missing {
    /// Always `false`.
    pub found: bool,
    pub reason: MissReason,
    /// A plain sentence for the form.
    pub detail: String,
}

fn missing(reason: MissReason, detail: impl Into<String>) -> Lookup {
    Lookup::Missing(Missing {
        found: false,
        reason,
        detail: detail.into(),
    })
}

fn label(r: Registry) -> &'static str {
    match r {
        Registry::Npm => "npm",
        Registry::Pypi => "PyPI",
    }
}

/// `1.2.3` → `[1, 2, 3]`; `None` for anything that isn't plain dotted
/// numbers (pre-releases, dev builds), which the list leaves out.
fn stable_key(v: &str) -> Option<Vec<u64>> {
    v.split('.').map(|p| p.parse::<u64>().ok()).collect()
}

/// Stable versions, newest first, at most [`RECENT`].
pub fn recent(versions: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut keyed: Vec<(Vec<u64>, String)> = versions
        .into_iter()
        .filter_map(|v| Some((stable_key(&v)?, v)))
        .collect();
    keyed.sort_by(|a, b| b.0.cmp(&a.0));
    keyed.dedup_by(|a, b| a.0 == b.0);
    keyed.into_iter().take(RECENT).map(|(_, v)| v).collect()
}

/// Looks `package` up; `version` (exact) must exist, else the latest is
/// picked. `client` is the caller's, shared across lookups
/// (`ProcessManager::lookup`).
pub async fn lookup_with(
    client: &reqwest::Client,
    registries: &Registries,
    registry: Registry,
    package: &str,
    version: Option<&str>,
) -> Lookup {
    let package = package.trim();
    if !valid_package_name(registry, package) {
        return missing(
            MissReason::Invalid,
            format!("“{package}” isn't a {} package name.", label(registry)),
        );
    }
    let version = version
        .map(str::trim)
        .filter(|v| !v.is_empty() && *v != "latest");
    if let Some(v) = version
        && !exact_version(registry, v)
    {
        return missing(
            MissReason::Invalid,
            format!("“{v}” isn't an exact version, like 1.2.3."),
        );
    }
    match registry {
        Registry::Npm => npm(client, &registries.npm, package, version).await,
        Registry::Pypi => pypi(client, &registries.pypi, package, version).await,
    }
}

enum Fetch {
    Json(Value),
    NotFound,
    Offline(String),
}

async fn get_json(client: &reqwest::Client, url: &str, accept: &str) -> Fetch {
    fetch_json(client, url, accept, MAX_BODY).await
}

async fn fetch_json(client: &reqwest::Client, url: &str, accept: &str, cap: usize) -> Fetch {
    let resp = match client
        .get(url)
        .timeout(LOOKUP_TIMEOUT)
        .header("accept", accept)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return Fetch::Offline(e.to_string()),
    };
    match resp.status().as_u16() {
        404 => Fetch::NotFound,
        200..=299 => match crate::probe::read_capped(resp, cap).await {
            Some(b) => match serde_json::from_slice(&b) {
                Ok(v) => Fetch::Json(v),
                Err(e) => Fetch::Offline(e.to_string()),
            },
            None => Fetch::Offline(format!("answer larger than {cap} bytes")),
        },
        s => Fetch::Offline(format!("HTTP {s}")),
    }
}

/// The largest registry answer read (the abbreviated npm document of a
/// package with thousands of versions is a few MB).
const MAX_BODY: usize = 32 * 1024 * 1024;

fn bad_latest(registry: Registry, package: &str) -> Lookup {
    missing(
        MissReason::Invalid,
        format!(
            "{} lists no usable latest version of “{package}”.",
            label(registry)
        ),
    )
}

/// The answer when there's no HTTP client to ask with.
pub fn unavailable(registry: Registry) -> Lookup {
    offline(registry, "no HTTP client")
}

fn offline(registry: Registry, detail: &str) -> Lookup {
    tracing::debug!(%registry, detail, "registry lookup failed");
    missing(
        MissReason::Offline,
        format!("Can't check {} right now (offline?).", label(registry)),
    )
}

fn not_found(registry: Registry, package: &str) -> Lookup {
    missing(
        MissReason::NotFound,
        format!("No {} package called “{package}”.", label(registry)),
    )
}

fn no_version(registry: Registry, package: &str, version: &str) -> Lookup {
    missing(
        MissReason::NoVersion,
        format!(
            "{} has no version {version} of “{package}”.",
            label(registry)
        ),
    )
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn npm(client: &reqwest::Client, base: &str, package: &str, version: Option<&str>) -> Lookup {
    let base = base.trim_end_matches('/');
    let encoded = package.replace('/', "%2F");
    // The abbreviated document: versions with their `bin`, much smaller
    // than the full one for big packages.
    let doc = match get_json(
        client,
        &format!("{base}/{encoded}"),
        "application/vnd.npm.install-v1+json; q=1.0, application/json; q=0.8",
    )
    .await
    {
        Fetch::Json(v) => v,
        Fetch::NotFound => return not_found(Registry::Npm, package),
        Fetch::Offline(d) => return offline(Registry::Npm, &d),
    };
    let Some(latest) = text(&doc["dist-tags"]["latest"]) else {
        return not_found(Registry::Npm, package);
    };
    // It reaches the installer's argv and the install dir's key.
    if !exact_version(Registry::Npm, &latest) {
        return bad_latest(Registry::Npm, package);
    }
    let versions = doc["versions"].as_object().cloned().unwrap_or_default();
    let chosen = match version {
        Some(v) if versions.contains_key(v) => v.to_owned(),
        Some(v) => return no_version(Registry::Npm, package, v),
        None => latest.clone(),
    };
    let bins = |m: &Value| -> Vec<String> {
        super::npm_bins(package, m)
            .into_iter()
            .map(|b| b.name)
            .collect()
    };
    let listed = recent(
        versions
            .iter()
            .filter(|(_, m)| m.get("deprecated").is_none())
            .map(|(v, _)| v.clone()),
    );
    let mut found = Found {
        found: true,
        registry: Registry::Npm,
        // npm names are exact: the checked input is the registry's spelling.
        package: package.to_owned(),
        bins: versions.get(&chosen).map(bins),
        version: chosen.clone(),
        latest,
        versions: listed,
        description: None,
        homepage: None,
    };
    // The description lives in the full manifest of that version.
    if let Fetch::Json(m) = get_json(
        client,
        &format!("{base}/{encoded}/{chosen}"),
        "application/json",
    )
    .await
    {
        found.description = text(&m["description"]);
        found.homepage = text(&m["homepage"]);
        if found.bins.is_none() {
            found.bins = Some(bins(&m));
        }
    }
    Lookup::Found(found)
}

/// Suggestions shown under the Package field, at most.
pub const SUGGESTIONS: usize = 8;
/// Asked of npm's search, so MCP packages further down still make the list.
const SEARCH_SIZE: usize = 25;
/// Search answers are small; this is plenty.
const MAX_SEARCH_BODY: usize = 2 * 1024 * 1024;

/// One package for the autocomplete list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Suggestion {
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// What npm's search finds for `text`, for the form's autocomplete: at
/// most [`SUGGESTIONS`], ones whose name or keywords mention MCP first.
/// PyPI has no public search API: always empty. Every failure (offline, a
/// bad answer) is an empty list too. `client` is the caller's, shared
/// across keystrokes (`ProcessManager::suggest`).
pub async fn suggest_with(
    client: &reqwest::Client,
    registries: &Registries,
    registry: Registry,
    text: &str,
) -> Vec<Suggestion> {
    let text = text.trim();
    if registry != Registry::Npm || text.chars().count() < 2 || text.len() > 214 {
        return Vec::new();
    }
    let Ok(mut url) = url::Url::parse(&format!(
        "{}/-/v1/search",
        registries.npm.trim_end_matches('/')
    )) else {
        return Vec::new();
    };
    url.query_pairs_mut()
        .append_pair("text", text)
        .append_pair("size", &SEARCH_SIZE.to_string());
    match fetch_json(client, url.as_str(), "application/json", MAX_SEARCH_BODY).await {
        Fetch::Json(v) => rank(&v),
        Fetch::NotFound => Vec::new(),
        Fetch::Offline(d) => {
            tracing::debug!(detail = d, "npm search failed");
            Vec::new()
        }
    }
}

/// npm's search answer (`objects[].package.{name, version, description,
/// keywords}`) as suggestions: names and versions checked like typed ones,
/// MCP packages first, npm's order kept otherwise.
pub fn rank(answer: &Value) -> Vec<Suggestion> {
    let Some(objects) = answer["objects"].as_array() else {
        return Vec::new();
    };
    let mut mcp = Vec::new();
    let mut rest = Vec::new();
    for o in objects {
        let p = &o["package"];
        let (Some(name), Some(version)) = (text(&p["name"]), text(&p["version"])) else {
            continue;
        };
        if !valid_package_name(Registry::Npm, &name) || !exact_version(Registry::Npm, &version) {
            continue;
        }
        let about_mcp = name.to_ascii_lowercase().contains("mcp")
            || p["keywords"].as_array().is_some_and(|k| {
                k.iter()
                    .filter_map(Value::as_str)
                    .any(|k| k.to_ascii_lowercase().contains("mcp"))
            });
        let s = Suggestion {
            name,
            version,
            description: text(&p["description"]).map(|d| d.chars().take(200).collect()),
        };
        if about_mcp { &mut mcp } else { &mut rest }.push(s);
    }
    mcp.into_iter().chain(rest).take(SUGGESTIONS).collect()
}

async fn pypi(
    client: &reqwest::Client,
    base: &str,
    package: &str,
    version: Option<&str>,
) -> Lookup {
    let base = base.trim_end_matches('/');
    let doc = match get_json(
        client,
        &format!("{base}/pypi/{}/json", super::normalize_pypi(package)),
        "application/json",
    )
    .await
    {
        Fetch::Json(v) => v,
        Fetch::NotFound => return not_found(Registry::Pypi, package),
        Fetch::Offline(d) => return offline(Registry::Pypi, &d),
    };
    let info = &doc["info"];
    let Some(latest) = text(&info["version"]) else {
        return not_found(Registry::Pypi, package);
    };
    if !exact_version(Registry::Pypi, &latest) {
        return bad_latest(Registry::Pypi, package);
    }
    // A release counts if it has a file that isn't yanked.
    let releases: Vec<String> = doc["releases"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(_, files)| {
                    files
                        .as_array()
                        .is_some_and(|f| f.iter().any(|x| !x["yanked"].as_bool().unwrap_or(false)))
                })
                .map(|(v, _)| v.clone())
                .collect()
        })
        .unwrap_or_default();
    let chosen = match version {
        Some(v) if v == latest || releases.iter().any(|r| r == v) => v.to_owned(),
        Some(v) => return no_version(Registry::Pypi, package, v),
        None => latest.clone(),
    };
    let homepage = info["project_urls"]
        .as_object()
        .and_then(|u| {
            u.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("homepage"))
                .and_then(|(_, v)| text(v))
        })
        .or_else(|| text(&info["home_page"]));
    Lookup::Found(Found {
        found: true,
        registry: Registry::Pypi,
        // The project's own spelling, if it's a name we'd accept as typed.
        package: text(&info["name"])
            .filter(|n| {
                valid_package_name(Registry::Pypi, n)
                    && super::normalize_pypi(n) == super::normalize_pypi(package)
            })
            .unwrap_or_else(|| package.to_owned()),
        version: chosen,
        latest,
        versions: recent(releases),
        description: text(&info["summary"]),
        homepage,
        bins: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{header_regex, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client() -> reqwest::Client {
        crate::tls::http_client().unwrap()
    }

    fn fake(server: &MockServer) -> Registries {
        Registries {
            npm: server.uri(),
            pypi: server.uri(),
        }
    }

    #[test]
    fn recent_versions_are_stable_and_newest_first() {
        let v = recent(
            [
                "1.0.0",
                "1.10.0",
                "1.9.0",
                "2.0.0-beta.1",
                "0.1.0",
                "1.2.0rc1",
                "1.2",
            ]
            .map(String::from),
        );
        assert_eq!(v, ["1.10.0", "1.9.0", "1.2", "1.0.0", "0.1.0"]);
        let many = recent((0..40).map(|i| format!("1.{i}.0")));
        assert_eq!(many.len(), RECENT);
        assert_eq!(many[0], "1.39.0");
    }

    async fn npm_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/@scope%2Fserver-x"))
            .and(header_regex("accept", "vnd.npm.install-v1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "@scope/server-x",
                "dist-tags": {"latest": "1.2.0", "next": "2.0.0-rc.1"},
                "versions": {
                    "1.0.0": {"bin": {"old": "old.js"}},
                    "1.1.0": {"deprecated": "broken"},
                    "1.2.0": {"bin": {"server-x": "dist/index.js", "server-x-admin": "./admin.js"}},
                    "2.0.0-rc.1": {"bin": "cli.js"}
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/@scope%2Fserver-x/1.2.0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "@scope/server-x", "version": "1.2.0",
                "description": "Tools for X.", "homepage": "https://x.example"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/@scope%2Fserver-x/1.0.0"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn npm_latest_versions_and_bins() {
        let server = npm_server().await;
        let r = lookup_with(
            &client(),
            &fake(&server),
            Registry::Npm,
            "@scope/server-x",
            None,
        )
        .await;
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({"found": true, "registry": "npm", "package": "@scope/server-x",
                   "version": "1.2.0", "latest": "1.2.0", "versions": ["1.2.0", "1.0.0"],
                   "description": "Tools for X.", "homepage": "https://x.example",
                   "bins": ["server-x", "server-x-admin"]})
        );
        // An older version: its own bins; a failing manifest only loses the description.
        let r = lookup_with(
            &client(),
            &fake(&server),
            Registry::Npm,
            "@scope/server-x",
            Some("1.0.0"),
        )
        .await;
        let Lookup::Found(f) = r else { panic!("{r:?}") };
        assert_eq!((f.version.as_str(), f.latest.as_str()), ("1.0.0", "1.2.0"));
        assert_eq!(f.bins, Some(vec!["old".into()]));
        assert_eq!(f.description, None);
        // A string `bin` is one program named like the package.
        let r = lookup_with(
            &client(),
            &fake(&server),
            Registry::Npm,
            "@scope/server-x",
            Some("2.0.0-rc.1"),
        )
        .await;
        let Lookup::Found(f) = r else { panic!("{r:?}") };
        assert_eq!(f.bins, Some(vec!["server-x".into()]));
    }

    #[tokio::test]
    async fn npm_misses_say_why() {
        let server = npm_server().await;
        let reg = fake(&server);
        let miss = |r: Lookup| match r {
            Lookup::Missing(m) => (m.reason, m.detail),
            f => panic!("{f:?}"),
        };
        let (reason, detail) =
            miss(lookup_with(&client(), &reg, Registry::Npm, "nope", None).await);
        assert_eq!(reason, MissReason::NotFound);
        assert_eq!(detail, "No npm package called “nope”.");
        let (reason, _) = miss(
            lookup_with(
                &client(),
                &reg,
                Registry::Npm,
                "@scope/server-x",
                Some("9.9.9"),
            )
            .await,
        );
        assert_eq!(reason, MissReason::NoVersion);
        let (reason, _) = miss(lookup_with(&client(), &reg, Registry::Npm, "bad name", None).await);
        assert_eq!(reason, MissReason::Invalid);
        let (reason, _) =
            miss(lookup_with(&client(), &reg, Registry::Npm, "x", Some("^1.0")).await);
        assert_eq!(reason, MissReason::Invalid);
        // Nothing listening.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let gone = Registries {
            npm: format!("http://{addr}"),
            pypi: format!("http://{addr}"),
        };
        let (reason, detail) = miss(lookup_with(&client(), &gone, Registry::Npm, "x", None).await);
        assert_eq!(reason, MissReason::Offline);
        assert_eq!(detail, "Can't check npm right now (offline?).");
        let (reason, _) = miss(lookup_with(&client(), &gone, Registry::Pypi, "x", None).await);
        assert_eq!(reason, MissReason::Offline);
    }

    #[tokio::test]
    async fn a_latest_that_isnt_an_exact_version_never_gets_through() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/odd"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "odd", "dist-tags": {"latest": "--version 1"},
                "versions": {"--version 1": {}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/pypi/odd/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "info": {"name": "odd", "version": "1.0; rm -rf"}, "releases": {}
            })))
            .mount(&server)
            .await;
        for reg in [Registry::Npm, Registry::Pypi] {
            let r = lookup_with(&client(), &fake(&server), reg, "odd", None).await;
            assert!(
                matches!(&r, Lookup::Missing(m) if m.reason == MissReason::Invalid),
                "{reg}: {r:?}"
            );
        }
    }

    fn hit(name: &str, version: &str, keywords: &[&str]) -> Value {
        json!({"package": {"name": name, "version": version,
                           "description": format!("About {name}."), "keywords": keywords},
               "score": {"final": 1.0}, "searchScore": 1.0})
    }

    #[test]
    fn suggestions_put_mcp_first_and_drop_bad_names() {
        let answer = json!({"objects": [
            hit("github", "1.0.0", &[]),
            hit("@octokit/rest", "21.0.0", &["github", "api"]),
            hit("github-mcp", "0.3.0", &[]),
            hit("gh-tools", "2.0.0", &["Model Context Protocol", "MCP"]),
            hit("bad name", "1.0.0", &["mcp"]),
            hit("-rf", "1.0.0", &[]),
            hit("odd-version", "latest", &["mcp"]),
            {"package": {"name": "no-version"}},
            hit("a1", "1.0.0", &[]), hit("a2", "1.0.0", &[]), hit("a3", "1.0.0", &[]),
            hit("a4", "1.0.0", &[]), hit("a5", "1.0.0", &[]),
        ], "total": 13});
        let names: Vec<String> = rank(&answer).into_iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "github-mcp",
                "gh-tools",
                "github",
                "@octokit/rest",
                "a1",
                "a2",
                "a3",
                "a4"
            ]
        );
        assert_eq!(
            serde_json::to_value(&rank(&answer)[0]).unwrap(),
            json!({"name": "github-mcp", "version": "0.3.0", "description": "About github-mcp."})
        );
        assert!(rank(&json!({"error": "nope"})).is_empty());
    }

    #[tokio::test]
    async fn suggestions_come_from_npm_search_only() {
        use wiremock::matchers::query_param;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/-/v1/search"))
            .and(query_param("text", "@scope/serv er"))
            .and(query_param("size", "25"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"objects": [
                hit("server-plain", "1.0.0", &[]),
                {"package": {"name": "@scope/server-x", "version": "1.2.0", "keywords": ["mcp"]}},
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        let reg = fake(&server);
        let s = suggest_with(&client(), &reg, Registry::Npm, " @scope/serv er ").await;
        assert_eq!(
            s,
            [
                Suggestion {
                    name: "@scope/server-x".into(),
                    version: "1.2.0".into(),
                    description: None
                },
                Suggestion {
                    name: "server-plain".into(),
                    version: "1.0.0".into(),
                    description: Some("About server-plain.".into())
                },
            ]
        );
        // PyPI has no search; one letter is too little to ask about. No request.
        assert!(
            suggest_with(&client(), &reg, Registry::Pypi, "mcp-server")
                .await
                .is_empty()
        );
        assert!(
            suggest_with(&client(), &reg, Registry::Npm, "s")
                .await
                .is_empty()
        );
        // An error or an oversized answer is no suggestions, not a failure.
        let broken = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&broken)
            .await;
        assert!(
            suggest_with(&client(), &fake(&broken), Registry::Npm, "mcp")
                .await
                .is_empty()
        );
        let huge = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(vec![b' '; MAX_SEARCH_BODY + 1], "application/json"),
            )
            .mount(&huge)
            .await;
        assert!(
            suggest_with(&client(), &fake(&huge), Registry::Npm, "mcp")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn pypi_latest_versions_and_description() {
        let server = MockServer::start().await;
        let file = |yanked: bool| json!([{"filename": "x.whl", "yanked": yanked}]);
        Mock::given(method("GET"))
            .and(path("/pypi/mcp-server-fetch/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "info": {"name": "mcp-server-fetch", "version": "2025.4.7",
                         "summary": "A Model Context Protocol server providing tools to fetch web content",
                         "home_page": "", "project_urls": {"Homepage": "https://github.com/modelcontextprotocol/servers"}},
                "releases": {"0.1.0": file(false), "0.6.2": file(false), "0.6.3": file(true),
                             "2025.4.7": file(false), "0.0.1": [], "2025.5.0rc1": file(false)}
            })))
            .mount(&server)
            .await;
        let reg = fake(&server);
        let r = lookup_with(&client(), &reg, Registry::Pypi, "mcp-server-fetch", None).await;
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            json!({"found": true, "registry": "pypi", "package": "mcp-server-fetch",
                   "version": "2025.4.7", "latest": "2025.4.7",
                   "versions": ["2025.4.7", "0.6.2", "0.1.0"],
                   "description": "A Model Context Protocol server providing tools to fetch web content",
                   "homepage": "https://github.com/modelcontextprotocol/servers", "bins": null})
        );
        let r = lookup_with(
            &client(),
            &reg,
            Registry::Pypi,
            "mcp-server-fetch",
            Some("0.6.3"),
        )
        .await;
        assert!(
            matches!(
                r,
                Lookup::Missing(Missing {
                    reason: MissReason::NoVersion,
                    ..
                })
            ),
            "yanked: {r:?}"
        );
        let r = lookup_with(
            &client(),
            &reg,
            Registry::Pypi,
            "mcp-server-fetch",
            Some("0.6.2"),
        )
        .await;
        assert!(
            matches!(&r, Lookup::Found(f) if f.version == "0.6.2"),
            "{r:?}"
        );
        // Any spelling finds the project (PEP 503); its own spelling comes back.
        let r = lookup_with(&client(), &reg, Registry::Pypi, "MCP_Server.Fetch", None).await;
        assert!(
            matches!(&r, Lookup::Found(f) if f.package == "mcp-server-fetch"),
            "{r:?}"
        );
        let r = lookup_with(&client(), &reg, Registry::Pypi, "other", None).await;
        assert!(
            matches!(
                r,
                Lookup::Missing(Missing {
                    reason: MissReason::NotFound,
                    ..
                })
            ),
            "{r:?}"
        );
    }
}
