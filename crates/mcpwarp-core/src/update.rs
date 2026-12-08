//! "Is there a newer mcpwarp?": the latest published GitHub release,
//! compared with the running version. Nothing is downloaded or installed,
//! and the request carries no token. Failures are only logged, at debug.

use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};

/// Drafts and pre-releases are never "latest" here.
pub const RELEASES_URL: &str =
    "https://api.github.com/repos/mcpwarp/mcpwarp-desktop/releases/latest";
const RELEASE_PAGE: &str = "https://github.com/mcpwarp/mcpwarp-desktop/releases/tag";
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// A release answer is a few KB: mostly its notes and asset list.
const MAX_BODY: usize = 1024 * 1024;

/// A release newer than the running app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Update {
    pub version: String,
    /// Its release page, built from `version`, never taken from the answer.
    pub url: String,
}

/// What a check found out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Checked {
    Newer(Update),
    /// GitHub answered: no newer stable `v<semver>` release, or no
    /// published release at all (404, which is also what a private repo
    /// answers). Asking again soon wouldn't change that.
    NotNewer,
    /// Couldn't find out: offline, timed out, another error status (a
    /// rate limit) or an unreadable answer.
    Failed,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

/// [`RELEASES_URL`], or `MCPWARP_RELEASES_URL` from `lookup` (env-style
/// keys), to try the notice against another repo's releases. Empty values
/// are ignored.
pub fn releases_url(lookup: impl Fn(&str) -> Option<String>) -> String {
    lookup("MCPWARP_RELEASES_URL")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| RELEASES_URL.to_owned())
}

/// `tag` (`v<semver>`) as an [`Update`] if it is a stable version above
/// `current`. A tag without the `v` is not one of ours.
pub fn newer(current: &str, tag: &str) -> Option<Update> {
    let latest = Version::parse(tag.strip_prefix('v')?).ok()?;
    let current = Version::parse(current).ok()?;
    (latest.pre.is_empty() && latest.cmp_precedence(&current).is_gt()).then(|| Update {
        url: format!("{RELEASE_PAGE}/v{latest}"),
        version: latest.to_string(),
    })
}

/// Asks `url` for the latest release and compares it with `current`.
pub async fn check(url: &str, current: &str) -> Checked {
    match crate::tls::http_client() {
        Ok(client) => check_with(&client, url, current, CHECK_TIMEOUT).await,
        Err(e) => {
            tracing::debug!(error = %e, "update check: no HTTP client");
            Checked::Failed
        }
    }
}

async fn check_with(
    client: &reqwest::Client,
    url: &str,
    current: &str,
    timeout: Duration,
) -> Checked {
    match latest_tag(client, url, timeout).await {
        Ok(Some(tag)) => match newer(current, &tag) {
            Some(update) => Checked::Newer(update),
            None => {
                tracing::debug!(tag, current, "update check: nothing newer");
                Checked::NotNewer
            }
        },
        Ok(None) => {
            tracing::debug!("update check: no published release");
            Checked::NotNewer
        }
        Err(detail) => {
            tracing::debug!(detail, "update check failed");
            Checked::Failed
        }
    }
}

/// The latest release's tag; `None` for a 404.
async fn latest_tag(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let resp = client
        .get(url)
        .timeout(timeout)
        .header("accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let body = crate::probe::read_capped(resp, MAX_BODY)
        .await
        .ok_or_else(|| format!("answer larger than {MAX_BODY} bytes"))?;
    serde_json::from_slice::<Release>(&body)
        .map(|r| Some(r.tag_name))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Instant;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client() -> reqwest::Client {
        crate::tls::http_client().unwrap()
    }

    async fn answering(response: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/releases/latest"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    fn url(server: &MockServer) -> String {
        format!("{}/releases/latest", server.uri())
    }

    #[test]
    fn only_a_newer_stable_v_tag_is_an_update() {
        assert_eq!(
            newer("0.1.0", "v0.2.0"),
            Some(Update {
                version: "0.2.0".into(),
                url: "https://github.com/mcpwarp/mcpwarp-desktop/releases/tag/v0.2.0".into(),
            })
        );
        assert_eq!(newer("0.1.9", "v0.1.10").unwrap().version, "0.1.10");
        assert!(
            newer("0.2.0-beta.1", "v0.2.0").is_some(),
            "a beta sees the release"
        );
        // Same, older, pre-release, build-only difference.
        for tag in ["v0.1.0", "v0.0.9", "v0.2.0-rc.1", "v0.1.0+build.7"] {
            assert_eq!(newer("0.1.0", tag), None, "{tag}");
        }
        // Not `v<semver>`.
        for tag in [
            "0.2.0",
            "V0.2.0",
            "v0.2",
            "v 0.2.0",
            "v01.2.3",
            "release-1",
            "",
            "v",
        ] {
            assert_eq!(newer("0.1.0", tag), None, "{tag}");
        }
        assert_eq!(newer("garbage", "v9.0.0"), None);
    }

    #[test]
    fn the_endpoint_can_be_overridden() {
        assert_eq!(releases_url(|_| None), RELEASES_URL);
        let env: HashMap<&str, &str> =
            [("MCPWARP_RELEASES_URL", "http://127.0.0.1:9/latest")].into();
        assert_eq!(
            releases_url(|k| env.get(k).map(|v| v.to_string())),
            "http://127.0.0.1:9/latest"
        );
        assert_eq!(releases_url(|_| Some(" ".into())), RELEASES_URL);
    }

    #[tokio::test]
    async fn a_newer_release_is_found_without_a_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/releases/latest"))
            .and(header("accept", "application/vnd.github+json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tag_name": "v0.2.0",
                "html_url": "https://evil.example/download",
                "name": "mcpwarp 0.2.0",
                "draft": false,
                "prerelease": false,
                "assets": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        let checked = check_with(&client(), &url(&server), "0.1.0", CHECK_TIMEOUT).await;
        assert_eq!(
            checked,
            Checked::Newer(Update {
                version: "0.2.0".into(),
                url: "https://github.com/mcpwarp/mcpwarp-desktop/releases/tag/v0.2.0".into(),
            })
        );
        let req = &server.received_requests().await.unwrap()[0];
        assert!(req.headers.get("authorization").is_none());
        assert!(
            req.headers["user-agent"]
                .to_str()
                .unwrap()
                .starts_with("mcpwarp-desktop/")
        );
    }

    #[tokio::test]
    async fn an_answer_with_nothing_newer_is_not_newer() {
        let answers = [
            ResponseTemplate::new(200).set_body_json(json!({"tag_name": "v0.1.0"})),
            ResponseTemplate::new(200).set_body_json(json!({"tag_name": "v0.0.1"})),
            ResponseTemplate::new(200).set_body_json(json!({"tag_name": "nightly"})),
            // No published release; also what the private repo answers today.
            ResponseTemplate::new(404),
        ];
        for (i, response) in answers.into_iter().enumerate() {
            let server = answering(response).await;
            assert_eq!(
                check_with(&client(), &url(&server), "0.1.0", CHECK_TIMEOUT).await,
                Checked::NotNewer,
                "answer {i}"
            );
        }
    }

    #[tokio::test]
    async fn errors_and_bad_answers_fail() {
        let cases = [
            // Rate limited.
            (ResponseTemplate::new(403), "HTTP 403"),
            (ResponseTemplate::new(429), "HTTP 429"),
            (
                ResponseTemplate::new(200).set_body_raw("{\"tag_name\": ", "application/json"),
                "EOF",
            ),
            (
                ResponseTemplate::new(200).set_body_json(json!({"name": "no tag"})),
                "tag_name",
            ),
            (
                ResponseTemplate::new(200)
                    .set_body_raw(vec![b' '; MAX_BODY + 1], "application/json"),
                "larger than",
            ),
            (ResponseTemplate::new(500), "HTTP 500"),
        ];
        for (response, why) in cases {
            let server = answering(response).await;
            let err = latest_tag(&client(), &url(&server), CHECK_TIMEOUT)
                .await
                .unwrap_err();
            assert!(err.contains(why), "{why}: {err}");
            assert_eq!(
                check_with(&client(), &url(&server), "0.1.0", CHECK_TIMEOUT).await,
                Checked::Failed,
                "{why}"
            );
        }
        // Nothing listening.
        let port = crate::processes::web::free_port().unwrap();
        assert_eq!(
            check_with(
                &client(),
                &format!("http://127.0.0.1:{port}/latest"),
                "0.1.0",
                CHECK_TIMEOUT
            )
            .await,
            Checked::Failed
        );
    }

    #[tokio::test]
    async fn a_slow_answer_times_out() {
        let server = answering(
            ResponseTemplate::new(200)
                .set_body_json(json!({"tag_name": "v9.0.0"}))
                .set_delay(Duration::from_secs(10)),
        )
        .await;
        let started = Instant::now();
        let checked = check_with(
            &client(),
            &url(&server),
            "0.1.0",
            Duration::from_millis(200),
        )
        .await;
        assert_eq!(checked, Checked::Failed);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
