//! Vertex AI with a Google Cloud service account: signs an RS256 JWT and
//! trades it for an access token (the `jwt-bearer` grant).

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};

use crate::accounts::{OAuth, Provider, write_oauth_file};
use crate::state::App;

const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

pub fn base_url(location: &str) -> String {
    match location.trim() {
        "" => "https://us-central1-aiplatform.googleapis.com".into(),
        loc if loc.eq_ignore_ascii_case("global") => "https://aiplatform.googleapis.com".into(),
        // The `us` and `eu` multi-regions are served from regional endpoints (REP).
        loc if loc.eq_ignore_ascii_case("us") || loc.eq_ignore_ascii_case("eu") => {
            format!("https://aiplatform.{}.rep.googleapis.com", loc.to_ascii_lowercase())
        }
        loc => format!("https://{loc}-aiplatform.googleapis.com"),
    }
}

/// Models served only on Vertex AI's `global` endpoint (`locations/global`);
/// regional endpoints return 404.
pub fn requires_global_location(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.strip_prefix("models/").unwrap_or(&lower) == "gemini-nano-banana-3"
}

fn is_google_vertex_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "aiplatform.googleapis.com"
        || (h.ends_with("-aiplatform.googleapis.com") && h.len() > "-aiplatform.googleapis.com".len())
        || (h.starts_with("aiplatform.")
            && h.ends_with(".rep.googleapis.com")
            && h.len() > "aiplatform..rep.googleapis.com".len())
}

/// Trailing Vertex resource prefix recognized at the end of a configured base URL path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrailingVertexResource {
    /// Ends in `.../projects/<p>/locations/<loc>/publishers/<pub>/models` (with `loc` index)
    /// or `.../publishers/<pub>/models` (`loc_idx = None`).
    Models { loc_idx: Option<usize> },
    /// Ends in `.../projects/<p>/locations/<loc>/publishers/<pub>` (with `loc` index)
    /// or `.../publishers/<pub>` (`loc_idx = None`).
    Publisher { loc_idx: Option<usize> },
    /// Ends in `.../projects/<p>/locations/<loc>` (with `loc` index).
    Location { loc_idx: usize },
}

fn trailing_vertex_resource(segs: &[String]) -> Option<TrailingVertexResource> {
    let mut n = segs.len();
    while n > 0 && segs[n - 1].is_empty() {
        n -= 1;
    }
    if n >= 7
        && segs[n - 7] == "projects"
        && !segs[n - 6].is_empty()
        && segs[n - 5] == "locations"
        && !segs[n - 4].is_empty()
        && segs[n - 3] == "publishers"
        && !segs[n - 2].is_empty()
        && segs[n - 1] == "models"
    {
        return Some(TrailingVertexResource::Models { loc_idx: Some(n - 4) });
    }
    if n >= 6
        && segs[n - 6] == "projects"
        && !segs[n - 5].is_empty()
        && segs[n - 4] == "locations"
        && !segs[n - 3].is_empty()
        && segs[n - 2] == "publishers"
        && !segs[n - 1].is_empty()
    {
        return Some(TrailingVertexResource::Publisher { loc_idx: Some(n - 3) });
    }
    if n >= 4
        && segs[n - 4] == "projects"
        && !segs[n - 3].is_empty()
        && segs[n - 2] == "locations"
        && !segs[n - 1].is_empty()
    {
        return Some(TrailingVertexResource::Location { loc_idx: n - 1 });
    }
    if n >= 3 && segs[n - 3] == "publishers" && !segs[n - 2].is_empty() && segs[n - 1] == "models" {
        return Some(TrailingVertexResource::Models { loc_idx: None });
    }
    if n >= 2 && segs[n - 2] == "publishers" && !segs[n - 1].is_empty() {
        return Some(TrailingVertexResource::Publisher { loc_idx: None });
    }
    None
}

fn rewrite_url_for_location(url: &mut url::Url, location: &str) {
    let loc = location.trim();
    if loc.is_empty() {
        return;
    }
    let mut segs: Vec<String> = url.path().split('/').map(str::to_string).collect();
    let loc_idx = match trailing_vertex_resource(&segs) {
        Some(TrailingVertexResource::Models { loc_idx }) | Some(TrailingVertexResource::Publisher { loc_idx }) => {
            loc_idx
        }
        Some(TrailingVertexResource::Location { loc_idx }) => Some(loc_idx),
        None => None,
    };
    if let Some(idx) = loc_idx
        && segs[idx] != loc
    {
        segs[idx] = loc.to_string();
        url.set_path(&segs.join("/"));
    }
    if url.scheme() == "https"
        && matches!(url.port(), None | Some(443))
        && url.host_str().is_some_and(is_google_vertex_host)
        && let Ok(target) = url::Url::parse(&base_url(loc))
        && let Some(host) = target.host_str()
    {
        let _ = url.set_host(Some(host));
    }
}

#[cfg(test)]
fn rewrite_location_url(base: &str, location: &str) -> String {
    let Ok(mut url) = url::Url::parse(base.trim()) else {
        return base.to_string();
    };
    rewrite_url_for_location(&mut url, location);
    if url.query().is_none() && url.fragment().is_none() {
        url.as_str().trim_end_matches('/').to_string()
    } else {
        url.to_string()
    }
}

/// Builds a Vertex AI model endpoint URL using URL components so configured paths
/// (including pre-configured `/projects/.../locations/...` or `/publishers/...` prefixes)
/// and query parameters compose cleanly with actions like `streamGenerateContent?alt=sse`.
pub fn endpoint_url(
    base: Option<&str>,
    oauth: bool,
    project: &str,
    location: &str,
    model: &str,
    action: &str,
) -> String {
    let global_only = requires_global_location(model);
    let effective_location = if global_only {
        if !location.trim().is_empty() && !location.trim().eq_ignore_ascii_case("global") {
            tracing::debug!(
                model,
                configured_location = location,
                "vertex model requires the global endpoint; routing via locations/global"
            );
        }
        "global"
    } else {
        location
    };
    let raw_base = match base {
        Some(b) => b.trim().to_string(),
        None if oauth => base_url(effective_location),
        None => "https://aiplatform.googleapis.com".to_string(),
    };
    let (action_name, action_query) = match action.split_once('?') {
        Some((name, query)) => (name, Some(query)),
        None => (action, None),
    };
    let Ok(mut url) = url::Url::parse(&raw_base) else {
        let trimmed = raw_base.trim_end_matches('/');
        return if oauth {
            format!(
                "{trimmed}/v1/projects/{project}/locations/{effective_location}/publishers/google/models/{model}:{action}"
            )
        } else {
            format!("{trimmed}/v1/publishers/google/models/{model}:{action}")
        };
    };
    if global_only {
        rewrite_url_for_location(&mut url, "global");
    }
    let segs: Vec<String> = url.path().split('/').map(str::to_string).collect();
    let existing = url.path().trim_end_matches('/');
    let full_path = match trailing_vertex_resource(&segs) {
        Some(TrailingVertexResource::Models { .. }) => format!("{existing}/{model}:{action_name}"),
        Some(TrailingVertexResource::Publisher { .. }) => format!("{existing}/models/{model}:{action_name}"),
        Some(TrailingVertexResource::Location { .. }) => {
            format!("{existing}/publishers/google/models/{model}:{action_name}")
        }
        None if oauth => format!(
            "{existing}/v1/projects/{project}/locations/{effective_location}/publishers/google/models/{model}:{action_name}"
        ),
        None => format!("{existing}/v1/publishers/google/models/{model}:{action_name}"),
    };
    url.set_path(&full_path);
    if let Some(query) = action_query {
        let mut pairs = url.query_pairs_mut();
        for pair in query.split('&').filter(|s| !s.is_empty()) {
            match pair.split_once('=') {
                Some((k, v)) => {
                    pairs.append_pair(k, v);
                }
                None => {
                    pairs.append_key_only(pair);
                }
            }
        }
    }
    url.to_string()
}

fn pem_der(pem: &str) -> Result<(Vec<u8>, bool)> {
    let pkcs8 = pem.contains("BEGIN PRIVATE KEY");
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).map(str::trim).collect();
    let der = STANDARD.decode(body).context("private_key is not valid PEM")?;
    Ok((der, pkcs8))
}

fn sign_jwt(sa: &Value, now: DateTime<Utc>) -> Result<String> {
    let key = sa["private_key"].as_str().ok_or_else(|| anyhow!("service account has no private_key"))?;
    let email = sa["client_email"].as_str().ok_or_else(|| anyhow!("service account has no client_email"))?;
    let aud = sa["token_uri"].as_str().unwrap_or(DEFAULT_TOKEN_URI);
    let mut header = json!({ "alg": "RS256", "typ": "JWT" });
    if let Some(kid) = sa["private_key_id"].as_str() {
        header["kid"] = kid.into();
    }
    let claims = json!({
        "iss": email, "scope": SCOPE, "aud": aud,
        "iat": now.timestamp(), "exp": (now + Duration::hours(1)).timestamp(),
    });
    let signing_input =
        format!("{}.{}", URL_SAFE_NO_PAD.encode(header.to_string()), URL_SAFE_NO_PAD.encode(claims.to_string()));
    let (der, pkcs8) = pem_der(key)?;
    let pair =
        if pkcs8 { ring::signature::RsaKeyPair::from_pkcs8(&der) } else { ring::signature::RsaKeyPair::from_der(&der) }
            .map_err(|e| anyhow!("unusable private_key: {e}"))?;
    let mut sig = vec![0u8; pair.public().modulus_len()];
    pair.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), signing_input.as_bytes(), &mut sig)
        .map_err(|_| anyhow!("signing failed"))?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// Exchanges the service account for a one-hour access token.
pub async fn mint(http: &reqwest::Client, sa: &Value) -> Result<(String, DateTime<Utc>)> {
    let jwt = sign_jwt(sa, Utc::now())?;
    let uri = sa["token_uri"].as_str().unwrap_or(DEFAULT_TOKEN_URI);
    let resp = http
        .post(uri)
        .form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", jwt.as_str())])
        .send()
        .await
        .map_err(crate::oauth::transport_error)?;
    let v = crate::oauth::read_json(resp).await?;
    let token = v["access_token"].as_str().ok_or_else(|| anyhow!("missing access_token"))?.to_string();
    let expires = Utc::now() + Duration::seconds(v["expires_in"].as_i64().unwrap_or(3600));
    Ok((token, expires))
}

/// Validates a pasted service-account key and stores it in the auth dir.
pub async fn import(app: &App, text: &str, location: &str) -> Result<String> {
    let mut sa: Value = serde_json::from_str(text.trim()).context("that is not valid JSON")?;
    // Accept a CLIProxyAPI vertex credential file as well as a raw key.
    if sa["type"] == "vertex" && sa["service_account"].is_object() {
        sa = sa["service_account"].clone();
    }
    if sa["type"] != "service_account" {
        bail!("expected a service account key (\"type\": \"service_account\")");
    }
    let project = sa["project_id"].as_str().ok_or_else(|| anyhow!("service account has no project_id"))?.to_string();
    let email = sa["client_email"].as_str().unwrap_or_default().to_string();
    let (token, expires) = mint(&app.http.control(None), &sa).await?;
    let location = if location.trim().is_empty() { "us-central1" } else { location.trim() };
    let mut raw = Map::new();
    raw.insert("service_account".into(), sa);
    raw.insert("location".into(), location.into());
    let o = OAuth {
        access_token: token,
        expires_at: Some(expires),
        email: Some(email.clone()),
        project_id: Some(project.clone()),
        raw,
        ..Default::default()
    };
    let name = format!("vertex-{}.json", crate::oauth::file_safe(&project));
    let path = app.cfg().auth_dir().join(&name);
    let extra = [("service_account", o.raw["service_account"].clone()), ("location", location.into())];
    write_oauth_file(&path, Provider::Vertex, &o, &extra)?;
    app.reload_accounts();
    Ok(if email.is_empty() { project } else { email })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_map_to_regional_hosts() {
        assert_eq!(base_url("global"), "https://aiplatform.googleapis.com");
        assert_eq!(base_url("europe-west4"), "https://europe-west4-aiplatform.googleapis.com");
        assert_eq!(base_url(""), "https://us-central1-aiplatform.googleapis.com");
        assert_eq!(base_url("us"), "https://aiplatform.us.rep.googleapis.com");
        assert_eq!(base_url(" EU "), "https://aiplatform.eu.rep.googleapis.com");
        assert_eq!(base_url("us-east5"), "https://us-east5-aiplatform.googleapis.com");
    }

    #[test]
    fn multi_region_requests_use_rep_hosts_unless_a_base_url_is_configured() {
        let dir = std::env::temp_dir().join(format!("fusebox-vertex-rep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, extra) in [("us", json!({})), ("gateway", json!({ "base_url": "https://gateway.example.invalid" }))]
        {
            let mut cred = json!({ "type": "vertex", "access_token": "t", "email": format!("{name}@example.invalid"),
                "project_id": "p", "location": "us" });
            cred.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            std::fs::write(dir.join(format!("vertex-{name}.json")), cred.to_string()).unwrap();
        }
        let cfg = crate::config::Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let headers = axum::http::HeaderMap::new();
        let mut urls: Vec<_> = pool
            .all()
            .iter()
            .map(|acct| {
                let target = crate::upstream::Target {
                    acct,
                    cfg: &cfg,
                    client_headers: &headers,
                    model: "gemini-3.8-flash",
                    wire: crate::ir::Format::Gemini,
                    passthrough: true,
                    stream: false,
                    count_tokens: false,
                    cache_key: None,
                    provider_session: None,
                    cache_defaults: false,
                    siwc: None,
                };
                crate::upstream::prepare(&target, json!({ "contents": [] })).url
            })
            .collect();
        urls.sort();
        let path = "/v1/projects/p/locations/us/publishers/google/models/gemini-3.8-flash:generateContent";
        assert_eq!(
            urls,
            [
                format!("https://aiplatform.us.rep.googleapis.com{path}"),
                format!("https://gateway.example.invalid{path}")
            ]
        );
    }

    #[test]
    fn rejects_missing_key() {
        assert!(sign_jwt(&json!({ "client_email": "a@b" }), Utc::now()).is_err());
    }

    #[test]
    fn nano_banana_3_routes_to_vertex_global_without_clobbering_custom_relays() {
        assert!(requires_global_location("gemini-nano-banana-3"));
        assert!(requires_global_location("models/GEMINI-NANO-BANANA-3"));
        assert!(!requires_global_location("gemini-nano-banana-2.1"));
        assert!(!requires_global_location("gemini-3.8-flash"));

        assert_eq!(
            rewrite_location_url("https://us-central1-aiplatform.googleapis.com", "global"),
            "https://aiplatform.googleapis.com"
        );
        assert_eq!(
            rewrite_location_url("https://aiplatform.us.rep.googleapis.com", "global"),
            "https://aiplatform.googleapis.com"
        );
        assert_eq!(
            rewrite_location_url(
                "https://europe-west4-aiplatform.googleapis.com/v1/projects/p/locations/europe-west4",
                "global"
            ),
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global"
        );
        assert_eq!(
            rewrite_location_url("https://gateway.example.invalid/proxy/v1/projects/p/locations/us-central1", "global"),
            "https://gateway.example.invalid/proxy/v1/projects/p/locations/global"
        );
        assert_eq!(
            rewrite_location_url("https://gateway.example.invalid", "global"),
            "https://gateway.example.invalid"
        );
        assert_eq!(
            rewrite_location_url("https://us-central1-aiplatform.googleapis.com.attacker.invalid", "global"),
            "https://us-central1-aiplatform.googleapis.com.attacker.invalid"
        );
        assert_eq!(
            rewrite_location_url("http://us-central1-aiplatform.googleapis.com:8080", "global"),
            "http://us-central1-aiplatform.googleapis.com:8080"
        );
        // Composed endpoint URLs avoid duplicating project/location segments and preserve queries.
        assert_eq!(
            endpoint_url(
                Some("https://europe-west4-aiplatform.googleapis.com/v1/projects/p/locations/europe-west4"),
                true,
                "p",
                "europe-west4",
                "gemini-nano-banana-3",
                "generateContent",
            ),
            "https://aiplatform.googleapis.com/v1/projects/p/locations/global/publishers/google/models/gemini-nano-banana-3:generateContent"
        );
        assert_eq!(
            endpoint_url(
                Some("https://relay.example.invalid/vertex?tenant=a"),
                true,
                "p",
                "us-central1",
                "gemini-nano-banana-3",
                "streamGenerateContent?alt=sse",
            ),
            "https://relay.example.invalid/vertex/v1/projects/p/locations/global/publishers/google/models/gemini-nano-banana-3:streamGenerateContent?tenant=a&alt=sse"
        );
        assert_eq!(
            endpoint_url(
                Some(
                    "https://relay.example.invalid/v1/projects/p/locations/us-central1/publishers/google/models?tenant=a"
                ),
                false,
                "",
                "",
                "gemini-nano-banana-3",
                "generateContent",
            ),
            "https://relay.example.invalid/v1/projects/p/locations/global/publishers/google/models/gemini-nano-banana-3:generateContent?tenant=a"
        );
        // Only the trailing Vertex resource path is rewritten; earlier proxy segments stay intact.
        assert_eq!(
            endpoint_url(
                Some(
                    "https://relay.example.invalid/projects/tenant/locations/eu/proxy/v1/projects/p/locations/us-central1"
                ),
                true,
                "p",
                "us-central1",
                "gemini-nano-banana-3",
                "generateContent",
            ),
            "https://relay.example.invalid/projects/tenant/locations/eu/proxy/v1/projects/p/locations/global/publishers/google/models/gemini-nano-banana-3:generateContent"
        );
        assert_eq!(
            endpoint_url(
                Some("https://relay.example.invalid/projects/tenant/locations/eu/proxy"),
                true,
                "p",
                "us-central1",
                "gemini-nano-banana-3",
                "generateContent",
            ),
            "https://relay.example.invalid/projects/tenant/locations/eu/proxy/v1/projects/p/locations/global/publishers/google/models/gemini-nano-banana-3:generateContent"
        );

        let dir = std::env::temp_dir().join(format!("fusebox-vertex-global-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, extra) in [
            ("regional", json!({ "location": "europe-west4" })),
            ("regional-base", json!({ "location": "us", "base_url": "https://aiplatform.us.rep.googleapis.com" })),
            ("relay", json!({ "location": "us-central1", "base_url": "https://relay.example.invalid" })),
        ] {
            let mut cred = json!({
                "type": "vertex",
                "access_token": "t",
                "email": format!("{name}@example.invalid"),
                "project_id": "proj-1",
            });
            cred.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            std::fs::write(dir.join(format!("vertex-{name}.json")), cred.to_string()).unwrap();
        }
        let mut cfg = crate::config::Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
        cfg.vertex_api_key.push(crate::config::KeyEntry {
            api_key: "k-regional".into(),
            base_url: Some("https://us-central1-aiplatform.googleapis.com".into()),
            ..Default::default()
        });
        cfg.vertex_api_key.push(crate::config::KeyEntry {
            api_key: "k-relay".into(),
            base_url: Some("https://relay.example.invalid".into()),
            ..Default::default()
        });
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        let _ = std::fs::remove_dir_all(&dir);
        let headers = axum::http::HeaderMap::new();
        let mut urls: Vec<_> = pool
            .all()
            .iter()
            .map(|acct| {
                let target = crate::upstream::Target {
                    acct,
                    cfg: &cfg,
                    client_headers: &headers,
                    model: "gemini-nano-banana-3",
                    wire: crate::ir::Format::Gemini,
                    passthrough: true,
                    stream: false,
                    count_tokens: false,
                    cache_key: None,
                    provider_session: None,
                    cache_defaults: false,
                    siwc: None,
                };
                crate::upstream::prepare(&target, json!({ "contents": [] })).url
            })
            .collect();
        urls.sort();
        assert_eq!(
            urls,
            [
                "https://aiplatform.googleapis.com/v1/projects/proj-1/locations/global/publishers/google/models/gemini-nano-banana-3:generateContent",
                "https://aiplatform.googleapis.com/v1/projects/proj-1/locations/global/publishers/google/models/gemini-nano-banana-3:generateContent",
                "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-nano-banana-3:generateContent",
                "https://relay.example.invalid/v1/projects/proj-1/locations/global/publishers/google/models/gemini-nano-banana-3:generateContent",
                "https://relay.example.invalid/v1/publishers/google/models/gemini-nano-banana-3:generateContent",
            ]
        );
    }
}
