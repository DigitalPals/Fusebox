//! End-to-end checks for routing priority, model groups, the background model, stream
//! failover, client limits, the browser guards, readiness, metrics, embeddings,
//! webhooks and the playground, over real HTTP against a local mock provider.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::config::{CompatEntry, Config, KeyEntry, ModelGroup, NamedClient};
use crate::state::App;

/// What the mock provider does for one account key and model.
#[derive(Clone, Copy, PartialEq)]
enum Act {
    Answer,
    /// 200 and an event stream that never sends anything.
    Stall,
    /// 200, then an overload error before any content.
    Overload,
    /// 404: the model doesn't exist.
    Missing,
    /// An upstream gateway may still be running the generation.
    GatewayTimeout,
    /// 200, then a provider error event with status 504 before any content.
    GatewayEvent,
    /// 200, a first event larger than the bootstrap buffer that never completes.
    HugeStall,
    /// A normal answer whose single text delta is 4 KiB.
    BigDelta,
    /// A Codex image generation stream whose image event is 4 KiB.
    BigImage,
    /// A normal answer whose headers come only after 1.5 s.
    Late,
}

#[derive(Default)]
struct Mock {
    acts: Mutex<HashMap<(String, String), Act>>,
    calls: Mutex<Vec<(String, String)>>,
    response_headers: Mutex<Vec<HeaderMap>>,
    hooks: Mutex<Vec<Value>>,
    embedding_calls: Mutex<Vec<(String, Value)>>,
    embedding_delay: std::sync::atomic::AtomicBool,
    embedding_active: std::sync::atomic::AtomicUsize,
    embedding_peak: std::sync::atomic::AtomicUsize,
    /// The OpenAI-shaped embeddings endpoint answers 503.
    embedding_unavailable: std::sync::atomic::AtomicBool,
}

fn key(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim_start_matches("Bearer ")
        .to_string()
}

async fn responses(State(mock): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    mock.response_headers.lock().push(headers.clone());
    let account = key(&headers);
    let model = body["model"].as_str().unwrap_or_default().to_string();
    mock.calls.lock().push((account.clone(), model.clone()));
    let act = mock.acts.lock().get(&(account.clone(), model.clone())).copied().unwrap_or(Act::Answer);
    if act == Act::Late {
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    let created = json!({"type":"response.created","response":{"id":"resp_1","model":model}});
    let sse = |events: Vec<Value>| {
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        ([("content-type", "text/event-stream")], body).into_response()
    };
    match act {
        Act::GatewayTimeout => {
            (StatusCode::GATEWAY_TIMEOUT, Json(json!({"error":{"message":"generation still running"}}))).into_response()
        }
        Act::Missing => {
            (StatusCode::NOT_FOUND, Json(json!({"error":{"message":"no such model","code":"model_not_found"}})))
                .into_response()
        }
        Act::Overload => sse(vec![
            created,
            json!({"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"busy"}}}),
        ]),
        Act::Stall => {
            let stream = async_stream::stream! {
                tokio::time::sleep(Duration::from_secs(30)).await;
                yield Ok::<_, std::convert::Infallible>(String::new());
            };
            ([("content-type", "text/event-stream")], axum::body::Body::from_stream(stream)).into_response()
        }
        Act::GatewayEvent => {
            sse(vec![created, json!({"type":"error","status":504,"error":{"message":"deadline exceeded"}})])
        }
        Act::HugeStall => {
            let stream = async_stream::stream! {
                yield Ok::<_, std::convert::Infallible>(format!("data: {}", "x".repeat(4096)));
                tokio::time::sleep(Duration::from_secs(30)).await;
            };
            ([("content-type", "text/event-stream")], axum::body::Body::from_stream(stream)).into_response()
        }
        Act::BigImage => sse(vec![
            created,
            json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":"x".repeat(4096),"output_format":"png"}}),
            json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","tool_usage":{"image_gen":{"images":1}}}}),
        ]),
        Act::Answer | Act::BigDelta | Act::Late => {
            let text = if act == Act::BigDelta { "x".repeat(4096) } else { format!("{account}:{model}") };
            let done = json!({"type":"response.completed","response":{"id":"resp_1","object":"response","status":"completed","model":model,
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],
                "usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":0},"output_tokens":2}}});
            if body["stream"] == true {
                sse(vec![
                    created,
                    json!({"type":"response.output_text.delta","delta":text,"output_index":0,"content_index":0}),
                    done,
                ])
            } else {
                Json(done["response"].clone()).into_response()
            }
        }
    }
}

async fn embeddings(State(mock): State<Arc<Mock>>, Json(body): Json<Value>) -> Response {
    mock.calls.lock().push(("embed".into(), body["model"].as_str().unwrap_or_default().into()));
    if mock.embedding_unavailable.load(std::sync::atomic::Ordering::Relaxed) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"message":"capacity exceeded"}})))
            .into_response();
    }
    Json(json!({"object":"list","model":body["model"],"data":[{"object":"embedding","index":0,"embedding":[0.5,0.25]}],
        "usage":{"prompt_tokens":3,"total_tokens":3}}))
    .into_response()
}

async fn hook(State(mock): State<Arc<Mock>>, Json(body): Json<Value>) -> Response {
    mock.hooks.lock().push(body);
    StatusCode::NO_CONTENT.into_response()
}

async fn google_embeddings(
    State(mock): State<Arc<Mock>>,
    Path(path): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    mock.embedding_calls.lock().push((path.clone(), body.clone()));
    if mock.embedding_delay.load(std::sync::atomic::Ordering::Relaxed) {
        use std::sync::atomic::Ordering::Relaxed;
        let active = mock.embedding_active.fetch_add(1, Relaxed) + 1;
        mock.embedding_peak.fetch_max(active, Relaxed);
        let fail = body["instances"].as_array().is_some_and(|a| a.iter().any(|v| v["content"] == "fail"));
        tokio::time::sleep(Duration::from_millis(if fail { 5 } else { 50 })).await;
        mock.embedding_active.fetch_sub(1, Relaxed);
    }
    if path.ends_with(":batchEmbedContents") {
        let vectors: Vec<Value> = body["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let n: f32 = r["content"]["parts"][0]["text"].as_str().unwrap().parse().unwrap();
                json!({"values":[n, 0.5]})
            })
            .collect();
        Json(json!({"embeddings":vectors})).into_response()
    } else {
        let inputs = body["instances"].as_array().unwrap();
        let limit = if path.contains("gemini-embedding") { 1 } else { 5 };
        if inputs.len() > limit {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"too many inputs"}}))).into_response();
        }
        if inputs.iter().any(|v| v["content"] == "fail") {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"message":"capacity exceeded"}})))
                .into_response();
        }
        // A successful response that is missing its embeddings: the work was done.
        if inputs.iter().any(|v| v["content"] == "short") {
            return Json(json!({"predictions":[]})).into_response();
        }
        let predictions: Vec<Value> = inputs
            .iter()
            .map(|v| {
                let n: f32 = v["content"].as_str().unwrap().parse().unwrap();
                json!({"embeddings":{"values":[n,0.5],"statistics":{"token_count":3,"truncated":false}}})
            })
            .collect();
        Json(json!({"predictions":predictions})).into_response()
    }
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(router: axum::Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap();
    });
    Server { url, task }
}

async fn media(State(mock): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let account = key(&headers);
    let model = body["model"].as_str().unwrap().to_string();
    mock.calls.lock().push((account.clone(), model.clone()));
    if mock.acts.lock().get(&(account, model)) == Some(&Act::GatewayTimeout) {
        return (StatusCode::GATEWAY_TIMEOUT, Json(json!({"error":{"message":"generation still running"}})))
            .into_response();
    }
    Json(json!({"data":[{"b64_json":"synthetic"}],"output":[]})).into_response()
}

struct Setup {
    app: Arc<App>,
    proxy: Server,
    mock: Arc<Mock>,
    _provider: Server,
    dir: std::path::PathBuf,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Two OpenAI keys, `a` and `b`, both answering from the mock; `edit` adjusts the config.
async fn setup(edit: impl FnOnce(&mut Config, &str)) -> Setup {
    let mock = Arc::new(Mock::default());
    let provider = serve(
        axum::Router::new()
            .route("/v1/responses", post(responses))
            .route("/v1/images/generations", post(media))
            .route("/v1/images/edits", post(media))
            .route("/v1/responses/compact", post(media))
            .route("/v1/embeddings", post(embeddings))
            .route("/v1beta/models/{*path}", post(google_embeddings))
            .route("/v1/publishers/google/models/{*path}", post(google_embeddings))
            .route("/hook", post(hook))
            .with_state(mock.clone()),
    )
    .await;
    let dir = std::env::temp_dir().join(format!("fusebox-features-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        api_keys: vec!["client".into()],
        codex_api_key: ["a", "b"]
            .map(|k| KeyEntry {
                api_key: k.into(),
                base_url: Some(format!("{}/v1", provider.url)),
                label: Some(k.into()),
                ..Default::default()
            })
            .to_vec(),
        ..Default::default()
    };
    edit(&mut cfg, &provider.url);
    let app = App::new(cfg, dir.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    Setup { app, proxy, mock, _provider: provider, dir }
}

/// A streamed Responses request; the answer's text, or the error status.
async fn ask(s: &Setup, key: &str, model: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut rb = reqwest::Client::new().post(format!("{}/v1/responses", s.proxy.url)).bearer_auth(key);
    for (k, v) in headers {
        rb = rb.header(*k, *v);
    }
    let body = json!({"model": model, "stream": true, "input": [{"role":"user","content":format!("hello {}", uuid::Uuid::new_v4())}]});
    let resp = rb.json(&body).send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let answer: String = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter(|v| v["type"] == "response.output_text.delta")
        .filter_map(|v| v["delta"].as_str().map(String::from))
        .collect();
    (status, if answer.is_empty() { text } else { answer })
}

#[tokio::test]
async fn higher_priority_accounts_answer_first() {
    let s = setup(|cfg, _| cfg.codex_api_key[1].priority = 5).await;
    for _ in 0..3 {
        assert_eq!(ask(&s, "client", "gpt-up", &[]).await, (200, "b:gpt-up".into()));
    }
    // While it sits out, the lower priority takes over.
    let b = s.app.pool.all().into_iter().find(|a| a.label == "b").unwrap();
    b.cool(None, chrono::Utc::now() + chrono::Duration::minutes(5), "429");
    assert_eq!(ask(&s, "client", "gpt-up", &[]).await, (200, "a:gpt-up".into()));
}

#[tokio::test]
async fn media_gateway_timeouts_do_not_repeat_work_on_another_account() {
    for (path, model) in
        [("images/generations", "gpt-image-2"), ("images/edits", "gpt-image-2"), ("responses/compact", "gpt-up")]
    {
        let s = setup(|cfg, _| cfg.codex_api_key[0].priority = 10).await;
        s.mock.acts.lock().insert(("a".into(), model.into()), Act::GatewayTimeout);
        let response = reqwest::Client::new()
            .post(format!("{}/v1/{path}", s.proxy.url))
            .bearer_auth("client")
            .json(&json!({"model":model,"prompt":"synthetic test","image":"data:image/png;base64,AA"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT, "{path}");
        assert_eq!(response.json::<Value>().await.unwrap()["error"]["message"], "generation still running");
        assert_eq!(*s.mock.calls.lock(), [("a".into(), model.into())], "{path} repeated an ambiguous generation");
        let routes = last_request(&s).routing_attempts;
        assert_eq!(routes.len(), 1, "{path}");
        assert_eq!(
            (routes[0].destination, routes[0].transport, routes[0].status),
            (Some("custom"), Some("http"), Some(504)),
            "{path}"
        );
    }
}

#[tokio::test]
async fn spending_caps_route_around_an_alias_without_blocking_unrelated_feature_limits() {
    let s = setup(|cfg, _| {
        for entry in &mut cfg.codex_api_key {
            entry.models = vec![crate::config::ModelAlias { name: "gpt-up".into(), alias: Some("coding".into()) }];
        }
        cfg.codex_api_key[0].priority = 10;
    })
    .await;
    let a = s.app.pool.all().into_iter().find(|a| a.label == "a").unwrap();
    let b = s.app.pool.all().into_iter().find(|a| a.label == "b").unwrap();
    crate::quota::usage(
        &mut a.state.lock(),
        crate::accounts::Provider::Codex,
        &json!({
            "spend_control":{"individual_limit":{"limit":10,"remaining":0,"unit":"credits"}}
        }),
    );
    crate::quota::usage(
        &mut b.state.lock(),
        crate::accounts::Provider::Codex,
        &json!({
            "code_review_rate_limit":{"allowed":false},"credits":{"balance":0}
        }),
    );
    assert_eq!(ask(&s, "client", "coding", &[]).await, (200, "b:gpt-up".into()));
    assert_eq!(s.mock.calls.lock().as_slice(), &[("b".into(), "gpt-up".into())]);
    assert!(a.state.lock().pauses(chrono::Utc::now()).contains_key("*"), "a cap without a reset is shown as a pause");
    assert_eq!(a.snapshot()["quota_reset_unknown"], true);
    crate::quota::usage(
        &mut a.state.lock(),
        crate::accounts::Provider::Codex,
        &json!({
            "spend_control":{"individual_limit":{"limit":10,"remaining":5,"unit":"credits"}}
        }),
    );
    assert_eq!(ask(&s, "client", "coding", &[]).await, (200, "a:gpt-up".into()));
}

#[tokio::test]
async fn model_capabilities_and_codex_catalogs_follow_aliases_prefixes_and_client_access() {
    use crate::accounts::Provider;
    use crate::model_catalog::Capabilities;
    let s = setup(|cfg, _| {
        cfg.codex_api_key.clear();
        cfg.oauth_model_alias.insert("codex".into(), vec![crate::config::OAuthAlias {
            name: "gpt-native".into(), alias: "coding".into(), fork: false,
        }]);
        cfg.named_clients = vec![NamedClient { id: "limited".into(), label: "Limited".into(), key: "limited-key".into(), models: vec!["team/coding".into()], ..Default::default() }];
        cfg.model_groups.insert("fallback".into(), ModelGroup { models: vec!["team/coding".into(), "budget/coding".into()], balance:false });
        for prefix in ["team", "budget"] {
            std::fs::write(std::path::Path::new(&cfg.auth_dir).join(format!("{prefix}.json")), json!({
                "type":"codex", "prefix":prefix, "access_token":"synthetic-provider-secret", "expired":"2099-01-01T00:00:00Z"
            }).to_string()).unwrap();
        }
    }).await;
    for account in s.app.pool.all() {
        let large = account.prefix.as_deref() == Some("team");
        let context = if large { 500_000 } else { 128_000 };
        let modalities = if large { vec!["text".into(), "image".into()] } else { vec!["text".into()] };
        let listed = crate::discovery::Listed {
            id: "gpt-native".into(),
            capabilities: Capabilities {
                context_window: Some(context),
                max_output_tokens: Some(16000),
                input_modalities: Some(modalities),
                ..Default::default()
            },
            codex: Some(
                json!({"slug":"gpt-native","display_name":"Native","context_window":context,"input_modalities":["text","image"],"minimal_client_version":"0.150.0",
                "supported_reasoning_levels":[{"effort":"high","description":"Thorough"}],"base_instructions":"Provider instructions", "supports_parallel_tool_calls":true,
                "upgrade":{"id":"another-model"}}),
            ),
            ..Default::default()
        };
        s.app.models.record(&account, chrono::Utc::now(), Ok((vec![listed], None))).unwrap();
    }
    s.app.models.apply(&s.app.pool);
    let caps = crate::model_catalog::capabilities(&s.app, "team/coding");
    assert_eq!(caps.context_window, Some(500000));
    assert!(caps.input_modalities.unwrap().contains(&"image".into()));
    let caps = crate::model_catalog::capabilities(&s.app, "coding");
    assert_eq!(caps.context_window, Some(128000));
    assert_eq!(caps.input_modalities, Some(vec!["text".into()]));
    assert_eq!(crate::model_catalog::capabilities(&s.app, "fallback").context_window, Some(128000));
    let http = reqwest::Client::new();
    let get = |path: &str| http.get(format!("{}{path}", s.proxy.url)).bearer_auth("limited-key");
    let list: Value = get("/v1/models").send().await.unwrap().json().await.unwrap();
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert_eq!(list["data"][0]["id"], "team/coding");
    assert_eq!(list["data"][0]["max_input_tokens"], 500000);
    assert_eq!(list["data"][0]["max_output_tokens"], 16000);
    let gemini: Value = get("/v1beta/models").send().await.unwrap().json().await.unwrap();
    assert_eq!(gemini["models"].as_array().unwrap().len(), 1);
    assert_eq!(gemini["models"][0]["inputTokenLimit"], 500000);
    let response = get("/v1/codex/models.json?model=team%2Fcoding&client_version=0.160.0").send().await.unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.len() <= 1_048_576 && !body.contains("synthetic-provider-secret"));
    let catalog: Value = serde_json::from_str(&body).unwrap();
    let model = &catalog["models"][0];
    assert_eq!(model["slug"], "team/coding");
    assert_eq!(model["base_instructions"], "Provider instructions");
    assert_eq!(model["supports_parallel_tool_calls"], true);
    assert!(model["upgrade"].is_null());
    assert_eq!(get("/v1/codex/models.json?model=budget%2Fcoding").send().await.unwrap().status(), 422);
    assert_eq!(
        get("/v1/codex/models.json?model=team%2Fcoding&client_version=0.100.0").send().await.unwrap().status(),
        422
    );
    assert_eq!(http.get(format!("{}/v1/codex/models.json", s.proxy.url)).send().await.unwrap().status(), 401);
    let reloaded = crate::discovery::Store::load(&s.dir);
    let account = s.app.pool.all().into_iter().find(|a| a.prefix.as_deref() == Some("team")).unwrap();
    assert_eq!(reloaded.listed(&account, "gpt-native").unwrap().capabilities.context_window, Some(500000));
    // A different provider serving the same public ID cannot borrow Codex metadata.
    let mut cfg = (*s.app.cfg()).clone();
    cfg.claude_api_key.push(KeyEntry {
        api_key: "custom-key".into(),
        prefix: Some("other".into()),
        models: vec![crate::config::ModelAlias { name: "gpt-native".into(), alias: Some("coding".into()) }],
        ..Default::default()
    });
    s.app.pool.reload(&cfg);
    s.app.models.apply(&s.app.pool);
    assert!(crate::model_catalog::capabilities(&s.app, "coding").is_empty());
    assert!(crate::model_catalog::codex_template(&s.app, "coding").is_none());
    assert!(s.app.pool.all().iter().any(|a| a.provider == Provider::Claude));
}

#[tokio::test]
async fn codex_gateway_models_endpoint_serves_codex_catalog_without_breaking_openai_list() {
    use crate::model_catalog::Capabilities;
    let s = setup(|cfg, _| {
        // Keep one OpenAI API key alongside a ChatGPT OAuth account and a Claude key.
        cfg.claude_api_key.push(KeyEntry {
            api_key: "claude-key".into(),
            models: vec![crate::config::ModelAlias { name: "claude-opus-5-5".into(), alias: None }],
            ..Default::default()
        });
        cfg.named_clients = vec![
            NamedClient { id: "all".into(), label: "All".into(), key: "all-key".into(), ..Default::default() },
            NamedClient {
                id: "astra-only".into(),
                label: "Astra only".into(),
                key: "astra-key".into(),
                models: vec!["gpt-6.3-astra".into()],
                ..Default::default()
            },
        ];
        std::fs::write(
            std::path::Path::new(&cfg.auth_dir).join("codex-pro.json"),
            json!({
                "type": "codex",
                "access_token": "synthetic-provider-secret",
                "expired": "2099-01-01T00:00:00Z"
            })
            .to_string(),
        )
        .unwrap();
    })
    .await;

    let oauth =
        s.app.pool.all().into_iter().find(|a| a.provider == crate::accounts::Provider::Codex && a.is_oauth()).unwrap();
    let astra = crate::discovery::Listed {
        id: "gpt-6.3-astra".into(),
        capabilities: Capabilities {
            context_window: Some(272_000),
            input_modalities: Some(vec!["text".into(), "image".into(), "audio".into()]),
            ..Default::default()
        },
        codex: Some(json!({
            "slug": "gpt-6.3-astra",
            "display_name": "GPT-6.3-Astra",
            "description": "Most capable model",
            "priority": 1,
            "visibility": "list",
            "context_window": 272_000,
            "input_modalities": ["text", "image", "audio"],
            "minimal_client_version": "0.175.0",
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Fast"},
                {"effort": "high", "description": "Deep"}, {"effort":"persistent"}
            ],
            "model_messages": {"instructions_template": "You are Codex."}
        })),
        ..Default::default()
    };
    let sol = crate::discovery::Listed {
        id: "gpt-6.2-sol".into(),
        capabilities: Capabilities {
            context_window: Some(500_000),
            input_modalities: Some(vec!["text".into(), "image".into()]),
            ..Default::default()
        },
        codex: Some(json!({
            "slug": "gpt-6.2-sol",
            "display_name": "GPT-6.2-Sol",
            "description": "Everyday model",
            "priority": 2,
            "visibility": "list",
            "context_window": 500_000,
            "input_modalities": ["text", "image"],
            "minimal_client_version": "0.140.0",
            "supported_reasoning_levels": [{"effort":"medium"}, {"effort":"max"}, {"effort":"ultra"}, {"effort":"persistent"}],
            "default_reasoning_level": "persistent",
            "model_messages": {"instructions_template":"You are Codex.", "persistent_instructions":"Continue",
                "persistent_turn_budget":{"budget_seconds":60}}
        })),
        ..Default::default()
    };
    s.app.models.record(&oauth, chrono::Utc::now(), Ok((vec![sol, astra], Some("W/\"up\"".into())))).unwrap();
    s.app.models.apply(&s.app.pool);

    let http = reqwest::Client::new();
    // 1. OpenAI-style /v1/models without client_version stays {"object":"list","data":[...]}.
    let openai: Value = http
        .get(format!("{}/v1/models", s.proxy.url))
        .bearer_auth("all-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(openai["object"], "list");
    let ids: Vec<&str> = openai["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
    assert!(ids.contains(&"gpt-6.3-astra"));
    assert!(ids.contains(&"claude-opus-5-5"));

    // 2. Codex gateway /v1/models?client_version=0.177.1 returns {"models":[...]} sorted by priority with ETag.
    let resp = http
        .get(format!("{}/v1/models?client_version=0.177.1", s.proxy.url))
        .bearer_auth("all-key")
        .header("originator", "codex_cli_rs")
        .header("user-agent", "T3 Code/0.177.1 (Debian 13.0.0; x86_64) dumb")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.headers().get("etag").and_then(|v| v.to_str().ok()).is_some_and(|e| e.starts_with("W/\"")));
    let catalog: Value = resp.json().await.unwrap();
    assert!(catalog.get("data").is_none());
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["slug"], "gpt-6.3-astra");
    assert_eq!(models[0]["context_window"], 272_000);
    assert_eq!(models[0]["model_messages"]["instructions_template"], "You are Codex.");
    assert_eq!(models[1]["slug"], "gpt-6.2-sol");

    assert_eq!(
        models[0]["supported_reasoning_levels"].as_array().unwrap().len(),
        2,
        "Persistent needs instructions and a turn budget"
    );
    for path in ["/v1/models", "/backend-api/codex/models"] {
        for (version, expected, default) in [
            ("0.143.0", vec!["medium"], "medium"),
            ("0.144.0", vec!["medium", "max", "ultra"], "medium"),
            ("0.176.0", vec!["medium", "max", "ultra"], "medium"),
            ("0.177.0", vec!["medium", "max", "ultra", "persistent"], "persistent"),
        ] {
            let catalog: Value = http
                .get(format!("{}{path}?model=gpt-6.2-sol&client_version={version}", s.proxy.url))
                .bearer_auth("all-key")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let sol = &catalog["models"][0];
            let levels: Vec<_> = sol["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["effort"].as_str().unwrap())
                .collect();
            assert_eq!(levels, expected, "{path} {version}");
            assert_eq!(sol["default_reasoning_level"], default);
        }
    }

    // 3. Older client_version filters out models requiring a newer client.
    let older: Value = http
        .get(format!("{}/v1/models?client_version=0.170.0", s.proxy.url))
        .bearer_auth("all-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let older_slugs: Vec<&str> =
        older["models"].as_array().unwrap().iter().filter_map(|m| m["slug"].as_str()).collect();
    assert_eq!(older_slugs, vec!["gpt-6.2-sol"]);

    // 4. Native Codex path /backend-api/codex/models returns the same catalog and enforces client policies.
    let limited: Value = http
        .get(format!("{}/backend-api/codex/models?client_version=0.177.1", s.proxy.url))
        .bearer_auth("astra-key")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let limited_slugs: Vec<&str> =
        limited["models"].as_array().unwrap().iter().filter_map(|m| m["slug"].as_str()).collect();
    assert_eq!(limited_slugs, vec!["gpt-6.3-astra"]);

    // 5. Auth is enforced on both routes.
    assert_eq!(
        http.get(format!("{}/v1/models?client_version=0.177.1", s.proxy.url)).send().await.unwrap().status(),
        401
    );
    assert_eq!(
        http.get(format!("{}/backend-api/codex/models?client_version=0.177.1", s.proxy.url))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );

    // 6. When oversized (> 1 MiB), gateway /v1/models?client_version=... trims to fit 1 MiB,
    // while /v1/codex/models.json keeps its 422 response.
    let big_instr = "x".repeat(400_000);
    let oversized: Vec<crate::discovery::Listed> = (1..=4)
        .map(|i| crate::discovery::Listed {
            id: format!("gpt-big-{i}"),
            codex: Some(json!({
                "slug": format!("gpt-big-{i}"),
                "display_name": format!("Big {i}"),
                "priority": i,
                "visibility": "list",
                "context_window": 272_000,
                "input_modalities": ["text"],
                "supported_reasoning_levels": [{"effort": "medium", "description": "Balanced"}],
                "base_instructions": big_instr
            })),
            ..Default::default()
        })
        .collect();
    s.app.models.record(&oauth, chrono::Utc::now(), Ok((oversized, None))).unwrap();
    s.app.models.apply(&s.app.pool);

    let gw = http
        .get(format!("{}/v1/models?client_version=0.177.1", s.proxy.url))
        .bearer_auth("all-key")
        .send()
        .await
        .unwrap();
    assert_eq!(gw.status(), 200);
    let gw_bytes = gw.bytes().await.unwrap();
    assert!(gw_bytes.len() <= 1_048_576, "gateway catalog must fit in 1 MiB");
    let gw_json: Value = serde_json::from_slice(&gw_bytes).unwrap();
    let gw_slugs: Vec<&str> = gw_json["models"].as_array().unwrap().iter().filter_map(|m| m["slug"].as_str()).collect();
    assert_eq!(gw_slugs, vec!["gpt-big-1", "gpt-big-2"]);

    let legacy_over = http
        .get(format!("{}/v1/codex/models.json?client_version=0.177.1", s.proxy.url))
        .bearer_auth("all-key")
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_over.status(), 422);
}

#[tokio::test]
async fn model_groups_move_on_and_background_calls_go_elsewhere() {
    let s = setup(|cfg, _| {
        cfg.model_groups = BTreeMap::from([(
            "smart".to_string(),
            ModelGroup { models: vec!["gpt-gone".into(), "gpt-up".into()], balance: false },
        )]);
        cfg.background_model = Some("gpt-cheap".into());
    })
    .await;
    for account in ["a", "b"] {
        s.mock.acts.lock().insert((account.into(), "gpt-gone".into()), Act::Missing);
    }
    let (status, answer) = ask(&s, "client", "smart", &[]).await;
    assert_eq!(status, 200);
    assert!(answer.ends_with(":gpt-up"), "{answer}");
    {
        let recent = s.app.stats.recent.lock();
        let routes = &recent.back().unwrap().routing_attempts;
        assert_eq!(routes.first().unwrap().model.as_deref(), Some("gpt-gone"));
        assert_eq!(routes.last().unwrap().model.as_deref(), Some("gpt-up"));
        assert_eq!(routes.first().unwrap().status, Some(404));
        assert_eq!(routes.last().unwrap().status, Some(200));
        assert_eq!(routes.last().unwrap().transport, Some("sse"));
    }
    let acct = s.app.pool.all().remove(0);
    for sensitive in ["projects/tenant/models/custom", "https://private.example/path", "other?key=secret"] {
        assert!(crate::state::RoutingAttempt::new(&acct, sensitive).model.is_none());
    }
    // The group is listed for clients.
    let models: Value = reqwest::Client::new()
        .get(format!("{}/v1/models", s.proxy.url))
        .bearer_auth("client")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(models["data"].as_array().unwrap().iter().any(|m| m["id"] == "smart" && m["owned_by"] == "fusebox"));
    // Claude Code's Haiku calls go to the background model; other clients' don't.
    let cli = [("user-agent", "claude-cli/2.1.296 (external, cli)")];
    let (_, answer) = ask(&s, "client", "claude-haiku-4-5", &cli).await;
    assert!(answer.ends_with(":gpt-cheap"), "{answer}");
    let (status, _) = ask(&s, "client", "claude-haiku-4-5", &[]).await;
    assert_eq!(status, 404, "no account serves Haiku itself");
}

#[test]
fn balanced_groups_keep_a_session_on_one_model() {
    let group = ModelGroup { models: vec!["x".into(), "y".into(), "z".into()], balance: true };
    let first = crate::proxy::group_order_for_tests(&group, Some("session-1"));
    assert_eq!(first.len(), 3);
    for _ in 0..5 {
        assert_eq!(crate::proxy::group_order_for_tests(&group, Some("session-1")), first);
    }
    let starts: std::collections::HashSet<String> =
        (0..30).map(|i| crate::proxy::group_order_for_tests(&group, Some(&format!("s{i}")))[0].clone()).collect();
    assert!(starts.len() > 1, "sessions spread across the models");
    let ordered = ModelGroup { balance: false, ..group };
    assert_eq!(crate::proxy::group_order_for_tests(&ordered, Some("session-1")), ["x", "y", "z"]);
}

#[tokio::test]
async fn streams_that_fail_or_stall_before_content_move_to_the_next_account() {
    let s = setup(|cfg, _| {
        cfg.codex_api_key[0].priority = 10;
        cfg.first_token_timeout_seconds = 1;
    })
    .await;
    s.mock.acts.lock().insert(("a".into(), "gpt-busy".into()), Act::Overload);
    assert_eq!(ask(&s, "client", "gpt-busy", &[]).await, (200, "b:gpt-busy".into()));

    s.mock.acts.lock().insert(("a".into(), "gpt-slow".into()), Act::Stall);
    let started = Instant::now();
    assert_eq!(ask(&s, "client", "gpt-slow", &[]).await, (200, "b:gpt-slow".into()));
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    // The stalled account sits out that model for a while.
    let a = s.app.pool.all().into_iter().find(|x| x.label == "a").unwrap();
    assert!(a.cooling_until("gpt-slow").is_some());
    assert!(a.cooling_until("gpt-up").is_none());
}

#[tokio::test]
async fn the_last_account_left_is_not_benched_for_a_stall() {
    let s = setup(|cfg, _| {
        cfg.codex_api_key[0].priority = 10;
        cfg.first_token_timeout_seconds = 1;
    })
    .await;
    for account in ["a", "b"] {
        s.mock.acts.lock().insert((account.into(), "gpt-slow".into()), Act::Stall);
    }
    let (status, _) = ask(&s, "client", "gpt-slow", &[]).await;
    assert_eq!(status, 504);
    let account = |label: &str| s.app.pool.all().into_iter().find(|x| x.label == label).unwrap();
    let (a, b) = (account("a"), account("b"));
    // `a` stalled while `b` was free, so it sits out; `b` was the last one left, so it
    // stays in and only shows the stall.
    assert!(a.cooling_until("gpt-slow").is_some());
    assert!(a.paused_by_stall("gpt-slow"));
    assert!(b.cooling_until("gpt-slow").is_none());
    assert!(b.snapshot()["last_error"].as_str().unwrap().contains("sent nothing"), "{}", b.snapshot());
    // The client's retry reaches `b` again instead of a made-up rate limit.
    s.mock.acts.lock().remove(&("b".to_string(), "gpt-slow".to_string()));
    assert_eq!(ask(&s, "client", "gpt-slow", &[]).await, (200, "b:gpt-slow".into()));

    // With `b` out for a sign-in, `a`'s stall is what keeps the model away: a 503 that
    // says so, with the wait, rather than "rate limited".
    b.cool(None, chrono::Utc::now() + chrono::Duration::minutes(5), "401: unauthorized");
    let calls = s.mock.calls.lock().len();
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/responses", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":"gpt-slow","stream":true,"input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
    let wait: u64 = resp.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    let body: Value = resp.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("gpt-slow stalled") && !message.contains("rate limited"), "{body}");
    assert_eq!(s.mock.calls.lock().len(), calls, "no upstream call");
}

#[tokio::test]
async fn the_last_account_left_gets_longer_to_send_its_first_token() {
    let s = setup(|cfg, _| {
        cfg.codex_api_key[0].priority = 10;
        cfg.first_token_timeout_seconds = 1;
    })
    .await;
    s.mock.acts.lock().insert(("a".into(), "gpt-late".into()), Act::Late);
    let account = |label: &str| s.app.pool.all().into_iter().find(|x| x.label == label).unwrap();
    // While `b` could take it, `a` keeps to the deadline and the request moves on.
    assert_eq!(ask(&s, "client", "gpt-late", &[]).await, (200, "b:gpt-late".into()));
    account("a").state.lock().cooldowns.clear();
    account("a").state.lock().stall_pauses.clear();
    // With `b` out, `a` is all there is: its 1.5 s headers are waited for.
    account("b").cool(None, chrono::Utc::now() + chrono::Duration::minutes(5), "401: unauthorized");
    let calls = s.mock.calls.lock().len();
    assert_eq!(ask(&s, "client", "gpt-late", &[]).await, (200, "a:gpt-late".into()));
    assert_eq!(s.mock.calls.lock().len(), calls + 1, "one upstream call");
    assert!(account("a").cooling_until("gpt-late").is_none());
}

#[tokio::test]
async fn named_client_limits_are_enforced() {
    let s = setup(|cfg, _| {
        cfg.api_keys.clear();
        let client =
            |id: &str| NamedClient { id: id.into(), label: id.into(), key: format!("fbx_{id}"), ..Default::default() };
        cfg.named_clients = vec![
            NamedClient { requests_per_minute: Some(1), ..client("rate") },
            NamedClient { models: vec!["gpt-up".into()], ..client("models") },
            NamedClient { expires: chrono::Local::now().date_naive().pred_opt(), ..client("old") },
            NamedClient { user_agents: vec!["codex*".into()], ..client("codex") },
        ];
    })
    .await;
    assert_eq!(ask(&s, "fbx_rate", "gpt-up", &[]).await.0, 200);
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/responses", s.proxy.url))
        .bearer_auth("fbx_rate")
        .json(&json!({"model":"gpt-up","input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 429);
    assert!(resp.headers().contains_key("retry-after"));

    assert_eq!(ask(&s, "fbx_models", "gpt-up", &[]).await.0, 200);
    let (status, body) = ask(&s, "fbx_models", "gpt-other", &[]).await;
    assert_eq!(status, 403);
    assert!(body.contains("can't use gpt-other"), "{body}");

    assert_eq!(ask(&s, "fbx_old", "gpt-up", &[]).await.0, 401);
    assert_eq!(ask(&s, "fbx_codex", "gpt-up", &[("user-agent", "curl/8")]).await.0, 403);
    assert_eq!(ask(&s, "fbx_codex", "gpt-up", &[("user-agent", "codex_cli_rs/0.162.1")]).await.0, 200);
    // Their usage today is on the management API.
    let usage: Value = reqwest::get(format!("{}/api/clients/usage", s.proxy.url)).await.unwrap().json().await.unwrap();
    assert!(usage["clients"]["rate"]["tokens_today"].as_u64().unwrap() >= 12);
}

#[tokio::test]
async fn client_keys_report_when_they_were_last_used() {
    let s = setup(|cfg, _| {
        cfg.api_keys = vec!["fbx_shared_one".into(), "fbx_shared_two".into()];
        let client =
            |id: &str| NamedClient { id: id.into(), label: id.into(), key: format!("fbx_{id}"), ..Default::default() };
        cfg.named_clients = vec![client("laptop"), client("idle")];
    })
    .await;
    let usage = || async {
        reqwest::get(format!("{}/api/clients/usage", s.proxy.url)).await.unwrap().json::<Value>().await.unwrap()
    };
    let before = usage().await;
    assert_eq!(before["last_used"], json!({}));
    assert_eq!(before["shared_last_used"], json!([null, null]));

    assert_eq!(ask(&s, "fbx_laptop", "gpt-up", &[]).await.0, 200);
    assert_eq!(ask(&s, "fbx_shared_two", "gpt-up", &[]).await.0, 200);
    assert_eq!(ask(&s, "fbx_wrong", "gpt-up", &[]).await.0, 401);
    let after = usage().await;
    assert!(after["last_used"]["laptop"].is_string(), "{after}");
    assert!(after["last_used"].get("idle").is_none(), "{after}");
    assert!(after["shared_last_used"][0].is_null(), "{after}");
    assert!(after["shared_last_used"][1].is_string(), "{after}");

    // Named from the shared key, the client was last used when the key was.
    let mut cfg = (*s.app.cfg()).clone();
    let key = cfg.api_keys.pop().unwrap();
    cfg.named_clients.push(NamedClient { id: "macbook".into(), label: "MacBook".into(), key, ..Default::default() });
    s.app.set_config(cfg);
    let named = usage().await;
    assert_eq!(named["last_used"]["macbook"], after["shared_last_used"][1], "{named}");
    assert_eq!(named["shared_last_used"], json!([null]));
}

#[tokio::test]
async fn upgrade_headers_cannot_bypass_http_rate_limits() {
    let s = setup(|cfg, _| {
        cfg.api_keys.clear();
        cfg.named_clients = vec![NamedClient {
            id: "rate".into(),
            label: "rate".into(),
            key: "fbx_rate".into(),
            requests_per_minute: Some(1),
            ..Default::default()
        }];
    })
    .await;
    let headers = [
        ("upgrade", "websocket"),
        ("connection", "upgrade"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ];
    assert_eq!(ask(&s, "fbx_rate", "gpt-up", &headers).await.0, 200);
    assert_eq!(ask(&s, "fbx_rate", "gpt-up", &headers).await.0, 429);
    assert_eq!(s.mock.calls.lock().len(), 1);
}

#[tokio::test]
async fn websocket_handshakes_are_free_and_turns_are_counted() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let s = setup(|cfg, _| {
        cfg.api_keys.clear();
        cfg.named_clients = vec![NamedClient {
            id: "socket".into(),
            label: "socket".into(),
            key: "fbx_socket".into(),
            requests_per_minute: Some(1),
            ..Default::default()
        }];
    })
    .await;
    for path in ["/v1/responses", "/backend-api/codex/responses"] {
        let mut request = format!("{}{path}", s.proxy.url.replace("http://", "ws://")).into_client_request().unwrap();
        request.headers_mut().insert("authorization", "Bearer fbx_socket".parse().unwrap());
        let (mut socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
        assert_eq!(response.status(), 101);
        socket
            .send(Message::Text(json!({"type":"response.create","model":"gpt-up","input":"hi"}).to_string().into()))
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event: Value =
                    serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
                if event["type"] == "response.completed" || event["type"] == "error" {
                    break event;
                }
            }
        })
        .await
        .unwrap();
        if path == "/v1/responses" {
            assert_eq!(event["type"], "response.completed");
        } else {
            assert_eq!(event["type"], "error");
            assert_eq!(event["status"], 429);
        }
        socket.close(None).await.unwrap();
    }
    assert_eq!(s.mock.calls.lock().len(), 1);
}

type TestSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn websocket_turn(socket: &mut TestSocket) -> Value {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    socket
        .send(Message::Text(json!({"type":"response.create","model":"gpt-up","input":"hi"}).to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = socket.next().await.unwrap().unwrap();
            if let Message::Text(text) = message {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["type"] == "response.completed" || event["type"] == "error" {
                    break event;
                }
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn websocket_turns_revalidate_named_keys_after_rotation_or_removal() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    for (path, query) in [("/v1/responses", false), ("/backend-api/codex/responses", true)] {
        for remove in [false, true] {
            let s = setup(|cfg, _| {
                cfg.codex_websockets = false;
                cfg.named_clients = vec![NamedClient {
                    id: "laptop".into(),
                    label: "Laptop".into(),
                    key: "fbx_old".into(),
                    ..Default::default()
                }];
            })
            .await;
            let url =
                format!("{}{path}{}", s.proxy.url.replace("http://", "ws://"), if query { "?key=fbx_old" } else { "" });
            let mut request = url.into_client_request().unwrap();
            if !query {
                request.headers_mut().insert("authorization", "Bearer fbx_old".parse().unwrap());
            }
            let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            assert_eq!(websocket_turn(&mut socket).await["type"], "response.completed");
            // A rename keeps the same identity and credential and must not revoke access.
            let mut cfg = (*s.app.cfg()).clone();
            cfg.named_clients[0].label = "Renamed laptop".into();
            s.app.set_config(cfg);
            assert_eq!(websocket_turn(&mut socket).await["type"], "response.completed");
            let mut cfg = (*s.app.cfg()).clone();
            if remove {
                cfg.named_clients.clear();
            } else {
                cfg.named_clients[0].key = "fbx_replacement".into();
            }
            s.app.set_config(cfg);
            assert_eq!(ask(&s, "fbx_old", "gpt-up", &[]).await.0, 401);
            let event = websocket_turn(&mut socket).await;
            assert_eq!(event["type"], "error", "{event}");
            assert_eq!(event["status"], 401, "{event}");
            assert_eq!(s.mock.calls.lock().len(), 2, "revoked turns must not reach a provider");
            if !remove {
                let mut request =
                    format!("{}{path}", s.proxy.url.replace("http://", "ws://")).into_client_request().unwrap();
                request.headers_mut().insert("x-api-key", "fbx_replacement".parse().unwrap());
                let (mut replacement, _) = tokio_tungstenite::connect_async(request).await.unwrap();
                assert_eq!(websocket_turn(&mut replacement).await["type"], "response.completed");
            }
        }
    }
}

#[tokio::test]
async fn shared_and_anonymous_websockets_revalidate_their_access() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    for anonymous in [false, true] {
        let s = setup(|cfg, _| {
            cfg.codex_websockets = false;
            if anonymous {
                cfg.api_keys.clear();
            }
        })
        .await;
        let mut request =
            format!("{}/v1/responses", s.proxy.url.replace("http://", "ws://")).into_client_request().unwrap();
        if !anonymous {
            request.headers_mut().insert("x-api-key", "client".parse().unwrap());
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        assert_eq!(websocket_turn(&mut socket).await["type"], "response.completed");
        let mut cfg = (*s.app.cfg()).clone();
        cfg.api_keys = vec!["replacement".into()];
        s.app.set_config(cfg);
        let event = websocket_turn(&mut socket).await;
        assert_eq!(event["type"], "error", "{event}");
        assert_eq!(event["status"], 401, "{event}");
        assert_eq!(s.mock.calls.lock().len(), 1);
    }
}

#[tokio::test]
async fn unavailable_accounting_blocks_budget_keys() {
    for enabled in [false, true] {
        let s = setup(|cfg, _| {
            cfg.usage.enabled = enabled;
            std::fs::write(format!("{}/not-a-directory", cfg.auth_dir), "test").unwrap();
            cfg.usage.database = Some(format!("{}/not-a-directory/usage.sqlite3", cfg.auth_dir));
            cfg.named_clients = vec![NamedClient {
                id: "budget".into(),
                label: "budget".into(),
                key: "fbx_budget".into(),
                usd_per_month: Some(1.0),
                ..Default::default()
            }];
        })
        .await;
        crate::policy::refresh(&s.app).await;
        assert_eq!(ask(&s, "fbx_budget", "gpt-6-astra", &[]).await.0, 503);
        assert!(s.mock.calls.lock().is_empty());
        assert_eq!(ask(&s, "client", "gpt-6-astra", &[]).await.0, 200);
    }
}

#[tokio::test]
async fn completed_spend_is_enforced_before_refresh_and_survives_reconciliation() {
    let s = setup(|cfg, _| {
        cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
        cfg.named_clients = vec![NamedClient {
            id: "budget".into(),
            label: "budget".into(),
            key: "fbx_budget".into(),
            usd_per_month: Some(0.000001),
            ..Default::default()
        }];
    })
    .await;
    assert_eq!(ask(&s, "fbx_budget", "gpt-6-astra", &[]).await.0, 503); // Startup cannot assume zero.
    crate::policy::refresh(&s.app).await;
    assert_eq!(ask(&s, "fbx_budget", "gpt-6-astra", &[]).await.0, 200);
    let spend = s.app.clients.spend("budget");
    assert_eq!(spend.tokens_today, 12);
    assert!(spend.usd_month > 0.000001);
    assert_eq!(ask(&s, "fbx_budget", "gpt-6-astra", &[]).await.0, 429);
    let store = s.app.usage.as_ref().unwrap();
    store.flush().await.unwrap();
    for _ in 0..3 {
        crate::policy::refresh(&s.app).await;
        assert_eq!(s.app.clients.spend("budget"), spend);
    }
    let nanos: i64 = store
        .call(|conn| {
            Ok(conn.query_row("SELECT SUM(cost_nanos) FROM usage_observations WHERE client_id='budget'", [], |r| {
                r.get(0)
            })?)
        })
        .await
        .unwrap();
    assert_eq!(spend.usd_month, nanos as f64 / 1e9);
    store.shutdown().await.unwrap();
    assert_eq!(ask(&s, "fbx_budget", "gpt-6-astra", &[]).await.0, 503);
}

#[tokio::test]
async fn failed_refresh_and_unpriced_usage_do_not_reset_a_budget_to_zero() {
    let s = setup(|cfg, _| {
        cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
        cfg.named_clients = vec![NamedClient {
            id: "budget".into(),
            label: "budget".into(),
            key: "fbx_budget".into(),
            usd_per_month: Some(1.0),
            ..Default::default()
        }];
    })
    .await;
    crate::policy::refresh(&s.app).await;
    assert_eq!(ask(&s, "fbx_budget", "gpt-unknown-rate", &[]).await.0, 200);
    assert_eq!(ask(&s, "fbx_budget", "gpt-unknown-rate", &[]).await.0, 503);
    crate::policy::refresh(&s.app).await;
    assert_eq!(ask(&s, "fbx_budget", "gpt-unknown-rate", &[]).await.0, 503);
    let store = s.app.usage.as_ref().unwrap();
    store
        .call(|conn| {
            conn.execute_batch("ALTER TABLE usage_observations RENAME TO missing_observations")?;
            Ok(())
        })
        .await
        .unwrap();
    crate::policy::refresh(&s.app).await;
    assert_eq!(ask(&s, "fbx_budget", "gpt-6-astra", &[]).await.0, 503);
    store
        .call(|conn| {
            conn.execute_batch("ALTER TABLE missing_observations RENAME TO usage_observations")?;
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_groups_preserve_gateway_timeouts_and_share_attempts() {
    let s = setup(|cfg, _| {
        cfg.request_retry = 2;
        cfg.model_groups = BTreeMap::from([(
            "group".into(),
            ModelGroup { models: vec!["gpt-one".into(), "gpt-two".into(), "gpt-three".into()], balance: false },
        )]);
    })
    .await;
    for account in ["a", "b"] {
        s.mock.acts.lock().insert((account.into(), "gpt-one".into()), Act::GatewayTimeout);
    }
    assert_eq!(ask(&s, "client", "group", &[]).await.0, 504);
    assert_eq!(s.mock.calls.lock().len(), 1);
    s.mock.calls.lock().clear();
    for account in ["a", "b"] {
        for model in ["gpt-one", "gpt-two", "gpt-three"] {
            s.mock.acts.lock().insert((account.into(), model.into()), Act::Missing);
        }
    }
    assert_eq!(ask(&s, "client", "group", &[]).await.0, 404);
    let calls = s.mock.calls.lock();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|(_, model)| model != "gpt-three"));
}

#[tokio::test]
async fn google_embedding_contracts_preserve_encoding_batch_limits_and_order() {
    use base64::Engine;
    for (vertex, model, count, chunks) in [
        (false, "gemini-embedding-001", 3, vec![3]),
        (true, "gemini-embedding-001", 3, vec![1, 1, 1]),
        (true, "text-embedding-005", 7, vec![5, 2]),
    ] {
        let s = setup(|cfg, url| {
            cfg.codex_api_key.clear();
            cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
            let entry = KeyEntry { api_key: "google".into(), base_url: Some(url.into()), ..Default::default() };
            if vertex {
                cfg.vertex_api_key = vec![entry];
            } else {
                cfg.gemini_api_key = vec![entry];
            }
        })
        .await;
        let inputs: Vec<String> = (0..count).map(|n| n.to_string()).collect();
        let resp = reqwest::Client::new()
            .post(format!("{}/v1/embeddings", s.proxy.url))
            .bearer_auth("client")
            .json(&json!({"model":model,"input":inputs,"encoding_format":"base64","dimensions":2}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["data"].as_array().unwrap().len(), count);
        for i in 0..count {
            assert_eq!(body["data"][i]["index"], i);
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(body["data"][i]["embedding"].as_str().unwrap())
                .unwrap();
            assert_eq!(bytes, [i as f32, 0.5].into_iter().flat_map(f32::to_le_bytes).collect::<Vec<_>>());
        }
        {
            let calls = s.mock.embedding_calls.lock();
            let sizes: Vec<usize> = calls
                .iter()
                .map(|(_, v)| v[if vertex { "instances" } else { "requests" }].as_array().unwrap().len())
                .collect();
            assert_eq!(sizes, chunks);
            if vertex {
                assert_eq!(body["usage"]["total_tokens"], count * 3);
                assert!(
                    calls.iter().all(|(_, v)| v["parameters"]["autoTruncate"] == false
                        && v["parameters"]["outputDimensionality"] == 2)
                );
            } else {
                assert!(calls[0].1["requests"].as_array().unwrap().iter().all(|v| v["outputDimensionality"] == 2));
            }
        }
        let store = s.app.usage.as_ref().unwrap();
        store.flush().await.unwrap();
        assert_eq!(store.health()["state"], "healthy");
        let (rows, input, models, estimates): (i64, i64, i64, i64) = store.call(move |conn| {
            Ok(conn.query_row("SELECT COUNT(*),SUM(input),SUM(model=?1),SUM(json_extract(payload,'$.numeric_metadata.estimated_input_tokens') IS NOT NULL) FROM usage_observations", [model], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?)
        }).await.unwrap();
        assert_eq!(rows as usize, chunks.len());
        assert_eq!(models, rows);
        assert_eq!(input as usize, count * if vertex { 3 } else { 1 });
        assert_eq!(estimates, if vertex { 0 } else { rows });
        store.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn failed_vertex_chunks_preserve_completed_usage_without_replay() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.clear();
        cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
        cfg.vertex_api_key = ["a", "b"]
            .map(|k| KeyEntry { api_key: k.into(), base_url: Some(url.into()), ..Default::default() })
            .to_vec();
    })
    .await;
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/embeddings", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":"gemini-embedding-001","input":["1","fail"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
    assert_eq!(s.mock.embedding_calls.lock().len(), 2);
    let store = s.app.usage.as_ref().unwrap();
    store.flush().await.unwrap();
    let (rows, tokens, models): (i64, i64, i64) = store
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*),SUM(input),SUM(model='gemini-embedding-001') FROM usage_observations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!((rows, tokens, models), (2, 3, 2));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn web_pages_cannot_use_what_trusts_this_machine() {
    let s = setup(|cfg, _| cfg.api_keys.clear()).await;
    let client = reqwest::Client::new();
    let post = |origin: Option<&str>, host: Option<&str>| {
        let mut rb = client.post(format!("{}/v1/responses", s.proxy.url)).json(&json!({"model":"gpt-up","input":"hi"}));
        if let Some(o) = origin {
            rb = rb.header("origin", o);
        }
        if let Some(h) = host {
            rb = rb.header("host", h);
        }
        rb.send()
    };
    assert_eq!(post(Some("https://evil.example"), None).await.unwrap().status(), 403);
    assert_eq!(post(None, Some("evil.example:8317")).await.unwrap().status(), 403);
    assert_eq!(post(Some("http://localhost:3000"), None).await.unwrap().status(), 200);
    assert_eq!(post(None, None).await.unwrap().status(), 200);
    // The dashboard API without a key is guarded the same way.
    let get = |origin: Option<&str>, host: Option<&str>| {
        let mut rb = client.get(format!("{}/api/overview", s.proxy.url));
        if let Some(o) = origin {
            rb = rb.header("origin", o);
        }
        if let Some(h) = host {
            rb = rb.header("host", h);
        }
        rb.send()
    };
    assert_eq!(get(Some("https://evil.example"), None).await.unwrap().status(), 403);
    assert_eq!(get(None, Some("rebound.example")).await.unwrap().status(), 403);
    assert_eq!(get(None, None).await.unwrap().status(), 200);
}

#[tokio::test]
async fn wrong_management_keys_lock_the_address_out() {
    let s = setup(|cfg, _| cfg.management_key = "right-key".into()).await;
    let client = reqwest::Client::new();
    let with = |k: &str| client.get(format!("{}/api/overview", s.proxy.url)).bearer_auth(k).send();
    assert_eq!(with("right-key").await.unwrap().status(), 200);
    for _ in 0..5 {
        assert_eq!(with("wrong").await.unwrap().status(), 401);
    }
    let locked = with("right-key").await.unwrap();
    assert_eq!(locked.status(), 429);
    assert!(locked.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn readiness_metrics_embeddings_webhooks_and_the_playground() {
    let s = setup(|cfg, url| {
        cfg.openai_compatibility =
            vec![CompatEntry { name: "local".into(), base_url: format!("{url}/v1"), ..Default::default() }];
    })
    .await;
    let client = reqwest::Client::new();
    let ready = client.get(format!("{}/readyz", s.proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 200);
    assert_eq!(ready.json::<Value>().await.unwrap()["accounts"]["total"], 3);

    let metrics = client.get(format!("{}/metrics", s.proxy.url)).send().await.unwrap();
    assert_eq!(metrics.status(), 200);
    let text = metrics.text().await.unwrap();
    assert!(text.contains("fusebox_account_ready{account="), "{text}");
    assert!(text.contains("fusebox_build_info{version="));

    let emb: Value = client
        .post(format!("{}/v1/embeddings", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":"nomic-embed","input":"hello"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(emb["data"][0]["embedding"], json!([0.5, 0.25]));
    assert_eq!(emb["model"], "nomic-embed");

    let hook_url = format!("{}/hook", s._provider.url);
    let tested = client
        .post(format!("{}/api/push/webhooks/test", s.proxy.url))
        .json(&json!({"url": hook_url}))
        .send()
        .await
        .unwrap();
    assert_eq!(tested.status(), 200);
    let hooks = s.mock.hooks.lock().clone();
    assert_eq!(hooks.len(), 1);
    assert!(hooks[0]["text"].as_str().unwrap().contains("notifications are on"));

    let played = client
        .post(format!("{}/api/playground", s.proxy.url))
        .json(&json!({"model":"gpt-up","prompt":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(played.status(), 200);
    assert!(played.headers().contains_key("x-fusebox-account"));
    assert!(played.text().await.unwrap().contains(":gpt-up"));
}

#[tokio::test]
async fn readiness_needs_an_account() {
    let s = setup(|cfg, _| cfg.codex_api_key.clear()).await;
    let ready = reqwest::get(format!("{}/readyz", s.proxy.url)).await.unwrap();
    assert_eq!(ready.status(), 503);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["status"], "unavailable");
    assert_eq!(body["reason"], "no accounts configured");
}

#[test]
fn the_config_refuses_settings_that_would_misbehave() {
    let bad = |text: &str, problem: &str| {
        let e = format!("{:#}", Config::parse(text).unwrap_err());
        assert!(e.contains(problem), "{text}: {e}");
    };
    // A proxy that can't be used must never become a direct connection.
    bad("proxy-url: 127.0.0.1:1080\n", "not a URL");
    bad("proxy-url: localhost:1080\n", "socks5");
    bad("proxy-url: ftp://proxy:21\n", "socks5");
    bad("claude-api-key:\n  - api-key: k\n    proxy-url: \"socks5//x\"\n", "proxy-url");
    for good in ["", "direct", "none", "socks5://127.0.0.1:1080", "socks5h://proxy:1080", "http://u:p@proxy:3128"] {
        Config::parse(&format!("proxy-url: \"{good}\"\n")).unwrap();
    }
    bad("notifications:\n  webhooks: [\"discord.com/api/webhooks/1/x\"]\n", "not a URL");
    bad("model-groups:\n  smart: []\n", "lists no models");
    bad("model-groups:\n  smart: [\"\"]\n", "empty model");
    bad("named-clients:\n  - id: t\n    label: T\n    key: k\n    requests-per-minute: 0\n", "limit of 0");
    bad("named-clients:\n  - id: t\n    label: T\n    key: k\n    usd-per-month: -1\n", "more than 0");
    bad("named-clients:\n  - id: t\n    label: T\n    key: k\n    expires: someday\n", "invalid");

    let cfg = Config::parse(
        "model-groups:\n  smart: [claude-opus-5-5, gpt-6-astra]\n  fast: { models: [a, b], balance: true }\n  \
         claude-opus-5-5: [claude-opus-5-5, gpt-6-astra]\nbackground-model: gemini-3.8-flash\n\
         first-token-timeout-seconds: 30\nlog-format: json\n\
         named-clients:\n  - id: t\n    label: T\n    key: k\n    models: [claude-*]\n    tokens-per-day: 5000\n    expires: 2030-01-31\n",
    )
    .unwrap();
    assert_eq!(
        cfg.model_groups["smart"],
        ModelGroup { models: vec!["claude-opus-5-5".into(), "gpt-6-astra".into()], balance: false }
    );
    assert!(cfg.model_groups["fast"].balance);
    assert_eq!(cfg.background_model.as_deref(), Some("gemini-3.8-flash"));
    assert_eq!(cfg.first_token_timeout_seconds, 30);
    assert_eq!(cfg.log_format, crate::config::LogFormat::Json);
    assert_eq!(cfg.named_clients[0].tokens_per_day, Some(5000));
    // Groups serialize back to the short form unless they balance.
    let yaml = crate::yaml::to_string(&cfg.model_groups).unwrap();
    assert!(yaml.contains("smart:\n- claude-opus-5-5"), "{yaml}");
    assert!(yaml.contains("balance: true"), "{yaml}");
    assert_eq!(Config::default().first_token_timeout_seconds, 120);
}

#[test]
fn cooldowns_survive_a_restart() {
    let dir = std::env::temp_dir().join(format!("fusebox-cooldowns-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        claude_api_key: vec![KeyEntry { api_key: "one".into(), ..Default::default() }],
        ..Default::default()
    };
    let pool = crate::accounts::Pool::default();
    pool.reload(&cfg);
    let acct = pool.all().pop().unwrap();
    let until = chrono::Utc::now() + chrono::Duration::minutes(30);
    acct.cool(Some("claude-sonnet-5-5"), until, "429");
    acct.cool(Some("expired"), chrono::Utc::now() - chrono::Duration::minutes(1), "old");
    let path = dir.join(crate::accounts::COOLDOWNS_FILE);
    pool.cooldowns().save(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let restarted = crate::accounts::Pool::default();
    restarted.reload(&cfg);
    restarted.restore_cooldowns(&crate::accounts::Cooldowns::load(&path));
    let acct = restarted.all().pop().unwrap();
    assert_eq!(acct.cooling_until("claude-sonnet-5-5").map(|t| t.timestamp()), Some(until.timestamp()));
    assert!(acct.cooling_until("expired").is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pause_kinds_survive_a_restart_and_a_cleared_error() {
    let dir = std::env::temp_dir().join(format!("fusebox-pause-kinds-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        claude_api_key: vec![
            KeyEntry { api_key: "limited".into(), ..Default::default() },
            KeyEntry { api_key: "broke".into(), ..Default::default() },
        ],
        ..Default::default()
    };
    let model = "claude-sonnet-5-5";
    let message = "Your credit balance is too low to access the Anthropic API.";
    let pool = crate::accounts::Pool::default();
    pool.reload(&cfg);
    let (limited, broke) = (pool.all().remove(0), pool.all().remove(1));
    limited.rate_limit(model, chrono::Utc::now() + chrono::Duration::seconds(40), "429: slow down");
    broke.refuse(chrono::Utc::now() + chrono::Duration::minutes(30), "API credit balance too low", 400, message);
    // The kinds are not read from the shown error: clearing or replacing it changes no answer.
    limited.state.lock().clear_error();
    broke.state.lock().set_error("some later problem");
    assert!(limited.paused_by_limit(model));
    assert_eq!(broke.refusal(), Some((400, message.to_string())));
    // Faults, the dashboard and the app name it for what it is.
    assert_eq!(broke.state.lock().pauses(chrono::Utc::now())["*"].1, "credit");
    assert_eq!(limited.state.lock().pauses(chrono::Utc::now())[model].1, "rate_limit");
    let path = dir.join(crate::accounts::COOLDOWNS_FILE);
    pool.cooldowns().save(&path).unwrap();
    let restarted = crate::accounts::Pool::default();
    restarted.reload(&cfg);
    restarted.restore_cooldowns(&crate::accounts::Cooldowns::load(&path));
    let (limited, broke) = (restarted.all().remove(0), restarted.all().remove(1));
    assert!(limited.paused_by_limit(model), "a rate limit stays a wait to advertise");
    assert_eq!(broke.refusal(), Some((400, message.to_string())), "the refusal is given again");
    assert!(!broke.paused_by_limit(model));
    assert_eq!(broke.state.lock().last_error(chrono::Utc::now()), Some("API credit balance too low"));
    // A later pause of another kind on the same key takes over.
    limited.cool(Some(model), chrono::Utc::now() + chrono::Duration::minutes(2), "upstream sent nothing");
    assert!(!limited.paused_by_limit(model));
    // An older release reads the file and ignores the new fields.
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"limits\"") && text.contains("\"refusal\""), "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// An account held out until a sign-in can't answer, so monitoring doesn't count it
/// ready: with no other account, `/readyz` says so.
#[tokio::test]
async fn an_account_held_out_until_a_sign_in_is_not_ready() {
    let dir = std::env::temp_dir().join(format!("fusebox-held-ready-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let expired = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    std::fs::write(
        dir.join("codex-held.json"),
        json!({"type":"codex","access_token":"FAKE_ACCESS","refresh_token":"FAKE_REFRESH","expired":expired,
            "account_id":"held"})
        .to_string(),
    )
    .unwrap();
    let app =
        App::new(Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() }, dir.join("config.yaml"));
    let held = app.pool.get("file:codex-held.json").unwrap();
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    assert_eq!(client.get(format!("{}/readyz", proxy.url)).send().await.unwrap().status(), 200);
    held.state.lock().refresh_hold = Some(crate::accounts::RefreshHold::new("FAKE_REFRESH", "invalid_grant".into()));
    assert!(held.held_out());
    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    let body = ready.json::<Value>().await.unwrap();
    assert_eq!(body["accounts"]["ready"], 0);
    assert_eq!(body["not_ready"]["sign_in"], 1);
    let metrics = client.get(format!("{}/metrics", proxy.url)).send().await.unwrap().text().await.unwrap();
    let line = metrics.lines().find(|l| l.starts_with("fusebox_account_ready{")).unwrap();
    assert!(line.ends_with(" 0"), "{line}");
    let overview: Value = client.get(format!("{}/api/overview", proxy.url)).send().await.unwrap().json().await.unwrap();
    assert_eq!(overview["accounts"]["signin"], 1, "{overview}");
    assert_eq!(overview["accounts"]["active"], 0, "{overview}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A refresh token refused for good stays refused after a restart: the account stays
/// out and says to sign in again, instead of asking the token endpoint once more. A
/// sign-in meanwhile (another refresh token in the file) lifts it.
#[test]
fn a_refused_refresh_token_stays_refused_after_a_restart() {
    let dir = std::env::temp_dir().join(format!("fusebox-held-restart-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let expired = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let write = |refresh: &str| {
        std::fs::write(
            dir.join("codex-held.json"),
            json!({"type":"codex","access_token":"FAKE_ACCESS","refresh_token":refresh,"expired":expired,
                "account_id":"held"})
            .to_string(),
        )
        .unwrap()
    };
    write("FAKE_REFUSED");
    let cfg = Config { auth_dir: dir.to_string_lossy().into(), ..Default::default() };
    let pool = crate::accounts::Pool::default();
    pool.reload(&cfg);
    let held = pool.get("file:codex-held.json").unwrap();
    held.state.lock().refresh_hold = Some(crate::accounts::RefreshHold::new(
        "FAKE_REFUSED",
        "OAuth endpoint returned HTTP 400 (invalid_grant)".into(),
    ));
    assert!(held.held_out());
    let path = dir.join(crate::accounts::COOLDOWNS_FILE);
    pool.cooldowns().save(&path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"hold\"") && !text.contains("FAKE_REFUSED"), "digests only: {text}");
    let restart = || {
        let pool = crate::accounts::Pool::default();
        pool.reload(&cfg);
        pool.restore_cooldowns(&crate::accounts::Cooldowns::load(&path));
        pool.get("file:codex-held.json").unwrap()
    };
    let again = restart();
    assert!(again.held_out(), "still out after a restart");
    let error = again.state.lock().last_error(chrono::Utc::now()).map(String::from).unwrap();
    assert!(crate::push::signin_error(&error), "{error}");
    write("FAKE_NEW_SIGN_IN");
    let signed_in = restart();
    assert!(!signed_in.held_out(), "a new refresh token lifts it");
    assert_eq!(signed_in.state.lock().last_error(chrono::Utc::now()), None);
    std::fs::remove_dir_all(dir).unwrap();
}

/// What an older release reads from `.cooldowns.state`: only `rate` and `quota`, with any
/// other field ignored. It must still find every deadline after this release saved it.
#[test]
fn the_cooldowns_file_still_reads_as_the_base_release_reads_it() {
    #[derive(serde::Deserialize)]
    struct BaseAccount {
        #[serde(default)]
        rate: BTreeMap<String, chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        quota: BTreeMap<String, chrono::DateTime<chrono::Utc>>,
    }
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        claude_api_key: vec![KeyEntry { api_key: "broke".into(), ..Default::default() }],
        ..Default::default()
    };
    let pool = crate::accounts::Pool::default();
    pool.reload(&cfg);
    let key = pool.all().remove(0);
    let (soon, later) =
        (chrono::Utc::now() + chrono::Duration::seconds(40), chrono::Utc::now() + chrono::Duration::minutes(30));
    key.rate_limit("claude-sonnet-5-5", soon, "429: slow down");
    key.refuse(later, "API credit balance too low", 400, "Your credit balance is too low.");
    let mut text = serde_json::to_string(&pool.cooldowns()).unwrap();
    assert!(text.contains("\"limits\"") && text.contains("\"refusal\""), "{text}");
    // A saved refresh hold rides along too (here added by hand: API keys have none).
    let mut value: Value = serde_json::from_str(&text).unwrap();
    value[&key.id]["hold"] = json!({"refresh": "00", "reason": "invalid_grant"});
    text = value.to_string();
    let base: BTreeMap<String, BaseAccount> = serde_json::from_str(&text).unwrap();
    let account = &base[&key.id];
    assert_eq!(account.rate.get("claude-sonnet-5-5"), Some(&soon));
    assert_eq!(account.rate.get("*"), Some(&later));
    assert!(account.quota.is_empty());
}

#[test]
fn keys_that_are_not_ascii_are_masked_without_panicking() {
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        claude_api_key: vec![
            KeyEntry { api_key: "ключ-доступа-секрет".into(), ..Default::default() },
            KeyEntry { api_key: "kéy".into(), ..Default::default() },
        ],
        ..Default::default()
    };
    let pool = crate::accounts::Pool::default();
    pool.reload(&cfg);
    let labels: Vec<String> = pool.all().iter().map(|a| a.label.clone()).collect();
    assert_eq!(labels, ["ключ-д…крет", "kéy…"]);
}

#[test]
fn fusebox_headers_never_reach_a_provider() {
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        claude_api_key: vec![KeyEntry { api_key: "k".into(), ..Default::default() }],
        ..Default::default()
    };
    let pool = crate::accounts::Pool::default();
    pool.reload(&cfg);
    let acct = pool.all().pop().unwrap();
    let mut headers = HeaderMap::new();
    for (k, v) in [
        ("user-agent", "claude-cli/2.1.296 (external, cli)"),
        ("x-fusebox-client-scope", "digest"),
        ("x-cliproxy-client-scope", "digest"),
        ("x-fusebox-session-id", "task"),
        ("x-cliproxy-session-end", "true"),
        ("x-claude-code-session-id", "kept"),
    ] {
        headers.insert(k, v.parse().unwrap());
    }
    let t = crate::upstream::Target {
        acct: &acct,
        cfg: &cfg,
        client_headers: &headers,
        model: "claude-sonnet-5-5",
        wire: crate::ir::Format::Claude,
        passthrough: true,
        stream: true,
        count_tokens: false,
        cache_key: None,
        provider_session: None,
        cache_defaults: true,
        siwc: None,
    };
    let p = crate::upstream::prepare(&t, json!({"model":"claude-sonnet-5-5","messages":[]}));
    let names: Vec<&str> = p.headers.iter().map(|(k, _)| k.as_str()).collect();
    assert!(names.contains(&"x-claude-code-session-id"), "{names:?}");
    assert!(!names.iter().any(|n| n.starts_with("x-fusebox-") || n.starts_with("x-cliproxy-")), "{names:?}");
}

#[test]
fn private_files_stay_private_even_over_an_old_temporary_file() {
    let dir = std::env::temp_dir().join(format!("fusebox-private-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("claude.json");
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, "left over").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    crate::files::write_private_via(&path, &temp, b"{\"type\":\"claude\"}").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"type\":\"claude\"}");
    assert!(!temp.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_this_machines_names_are_local() {
    for host in ["localhost", "localhost:8317", "app.localhost", "127.0.0.1:8317", "127.1.2.3", "[::1]:8317", "[::1]"] {
        assert!(crate::mgmt::loopback_host(host), "{host}");
    }
    for host in ["evil.example", "evil.example:8317", "10.0.0.2:8317", "localhost.evil.example", "[2001:db8::1]:80"] {
        assert!(!crate::mgmt::loopback_host(host), "{host}");
    }
}

#[tokio::test]
async fn the_usage_database_can_be_backed_up_while_open() {
    let dir = std::env::temp_dir().join(format!("fusebox-backup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("usage.sqlite3");
    let store = crate::usage::store::Store::open(&db, 64, 90, None).unwrap();
    store.flush().await.unwrap();
    let copy = dir.join("copy.sqlite3");
    let (from, to) = (db.clone(), copy.clone());
    tokio::task::spawn_blocking(move || crate::usage::store::backup(&from, &to)).await.unwrap().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let conn = rusqlite::Connection::open(&copy).unwrap();
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM usage_observations", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
    // Windows can't delete a file that is still open.
    drop(conn);
    // An existing file is never overwritten.
    let (from, to) = (db.clone(), copy.clone());
    assert!(tokio::task::spawn_blocking(move || crate::usage::store::backup(&from, &to)).await.unwrap().is_err());
    store.shutdown().await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_settings_editor_keeps_direct_proxies() {
    // CLIProxyAPI writes `proxy-url: direct` for "no proxy at all"; editing the entry
    // (here, its priority) must not trip over it.
    let text = "codex-api-key:\n  - api-key: \"k\"\n    proxy-url: direct\n";
    let values = crate::config_editor::values(text).unwrap();
    let mut list = values["codex-api-key"].as_array().unwrap().clone();
    list[0]["priority"] = json!(5);
    let changes = serde_json::Map::from_iter([("codex-api-key".to_string(), Value::Array(list))]);
    let (out, cfg, _) = crate::config_editor::apply(text, &changes).unwrap();
    assert!(out.contains("proxy-url: direct"), "{out}");
    assert_eq!(cfg.codex_api_key[0].priority, 5);
    // Back to normal: the field leaves the file instead of staying as `priority: 0`.
    let values = crate::config_editor::values(&out).unwrap();
    let mut list = values["codex-api-key"].as_array().unwrap().clone();
    list[0].as_object_mut().unwrap().remove("priority");
    let changes = serde_json::Map::from_iter([("codex-api-key".to_string(), Value::Array(list))]);
    let (out, cfg, _) = crate::config_editor::apply(&out, &changes).unwrap();
    assert!(!out.contains("priority"), "{out}");
    assert!(out.contains("proxy-url: direct"), "{out}");
    assert_eq!(cfg.codex_api_key[0].priority, 0);
    let bad = serde_json::Map::from_iter([("proxy-url".to_string(), json!("localhost:1080"))]);
    assert!(crate::config_editor::apply("", &bad).is_err());
}

#[test]
fn readings_past_the_limit_count_as_a_full_window() {
    let cfg = Config {
        auth_dir: "/nonexistent".into(),
        codex_api_key: vec![KeyEntry { api_key: "x".into(), ..Default::default() }],
        ..Default::default()
    };
    let pool = crate::accounts::Pool::default();
    pool.reload(&cfg);
    let acct = pool.all().pop().unwrap();
    let event = json!({"type":"codex.rate_limits","rate_limits":{"primary":{"used_percent":104.0,"window_minutes":300,"resets_in_seconds":600}}});
    crate::quota::observe_codex_event(&acct, &event, acct.quota_epoch());
    let windows = acct.state.lock().quota.windows.clone();
    assert_eq!(windows.len(), 1, "{windows:?}");
    assert_eq!(windows[0].used, 100.0);
    assert!(windows[0].resets_at.is_some(), "resets_in_seconds should populate resets_at");
}

#[tokio::test]
async fn an_open_proxy_behind_a_reverse_proxy_still_serves_its_own_name() {
    let s = setup(|cfg, _| cfg.api_keys.clear()).await;
    let post = |headers: &[(&str, &str)]| {
        let mut rb = reqwest::Client::new()
            .post(format!("{}/v1/responses", s.proxy.url))
            .json(&json!({"model":"gpt-up","input":"hi"}));
        for (k, v) in headers {
            rb = rb.header(*k, *v);
        }
        rb.send()
    };
    // tailscale serve: the tailnet name, forwarded. A tool there is served...
    let tailnet = [("host", "box.tail1234.ts.net"), ("x-forwarded-for", "100.64.0.7")];
    assert_eq!(post(&tailnet).await.unwrap().status(), 200);
    // ...but a page on another site, even through it, is not.
    let page = [("host", "box.tail1234.ts.net"), ("x-forwarded-for", "100.64.0.7"), ("origin", "https://evil.example")];
    assert_eq!(post(&page).await.unwrap().status(), 403);
}

// ------------------------------------------------------------ source addresses

/// `proxy-protocol-port` for a test app, as `serve` starts it.
async fn forwarded_port(app: &Arc<App>) -> (std::net::SocketAddr, Server) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let service = crate::server::router(app.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
    let task = tokio::spawn({
        let app = app.clone();
        async move {
            crate::serve_forwarded(app, listener, None, service).await.unwrap();
        }
    });
    (addr, Server { url: format!("http://{addr}"), task })
}

/// One HTTP/1.1 request on a fresh connection that starts with `preamble` (a PROXY
/// header, or nothing); the status (0 when the connection was closed) and the response.
async fn raw(
    addr: std::net::SocketAddr,
    preamble: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = body.map(Value::to_string).unwrap_or_default();
    let mut req = format!(
        "{preamble}{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !body.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(&body);
    let _ = stream.write_all(req.as_bytes()).await;
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
    let text = String::from_utf8_lossy(&out).to_string();
    (text.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0), text)
}

fn proxy_v1(client: &str) -> String {
    format!("PROXY TCP4 {client} 10.10.0.235 50000 8317\r\n")
}

fn last_request(s: &Setup) -> crate::state::RequestLog {
    s.app.stats.recent.lock().iter().last().cloned().unwrap()
}

async fn hook_containing(s: &Setup, text: &str) -> Option<Value> {
    for _ in 0..50 {
        if let Some(h) = s.mock.hooks.lock().iter().find(|h| h["text"].as_str().is_some_and(|t| t.contains(text))) {
            return Some(h.clone());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    None
}

#[tokio::test]
async fn forwarded_connections_carry_the_client_address() {
    let s = setup(|cfg, url| {
        cfg.api_keys.clear();
        let client =
            |id: &str| NamedClient { id: id.into(), label: id.into(), key: format!("fbx_{id}"), ..Default::default() };
        cfg.named_clients =
            vec![client("beast"), NamedClient { addresses: vec!["10.10.0.0/24".into()], ..client("locked") }];
        cfg.notifications.webhooks = vec![format!("{url}/hook")];
    })
    .await;
    let (gate, _gate) = forwarded_port(&s.app).await;
    let body = json!({"model": "gpt-up", "stream": true, "input": [{"role":"user","content":"hi"}]});
    let beast = [("authorization", "Bearer fbx_beast")];
    let source = |log: &crate::state::RequestLog| log.source.clone().map(|x| (x.ip.to_string(), x.via, x.login));
    use crate::source::Via;

    // A LAN client through the gate is seen as itself, with its key.
    let (status, text) = raw(gate, &proxy_v1("10.10.0.7"), "POST", "/v1/responses", &beast, Some(&body)).await;
    assert_eq!(status, 200, "{text}");
    let log = last_request(&s);
    assert_eq!(source(&log), Some(("10.10.0.7".into(), Via::ProxyProtocol, None)));
    assert_eq!((log.key.as_deref(), log.key_label.as_deref()), (Some("beast"), Some("beast")));
    // Its own forwarding header is not believed.
    let spoof = [("authorization", "Bearer fbx_beast"), ("x-forwarded-for", "127.0.0.1")];
    raw(gate, &proxy_v1("10.10.0.7"), "POST", "/v1/responses", &spoof, Some(&body)).await;
    assert_eq!(source(&last_request(&s)).unwrap().0, "10.10.0.7");
    // tailscale serve through the gate: the PROXY header says loopback, tailscale says who.
    let tailnet = [
        ("authorization", "Bearer fbx_beast"),
        ("x-forwarded-for", "100.101.7.12"),
        ("tailscale-user-login", "someone@github"),
    ];
    let (status, _) = raw(gate, &proxy_v1("127.0.0.1"), "POST", "/v1/responses", &tailnet, Some(&body)).await;
    assert_eq!(status, 200);
    assert_eq!(source(&last_request(&s)), Some(("100.101.7.12".into(), Via::Forwarded, Some("someone@github".into()))));
    // The first address was quiet; the next one is news.
    let alert = hook_containing(&s, "beast used from a new address").await.expect("a new-address notification");
    assert!(alert["text"].as_str().unwrap().contains("100.101.7.12 (Tailscale user someone@github)"), "{alert}");
    assert_eq!(alert["event"], "client_new_address");
    assert!(hook_containing(&s, "10.10.0.7 for the first time").await.is_none());
    // A direct connection is itself too.
    let (status, _) = ask(&s, "fbx_beast", "gpt-up", &[]).await;
    assert_eq!(status, 200);
    assert_eq!(source(&last_request(&s)), Some(("127.0.0.1".into(), Via::Direct, None)));

    // A key with an address list only works from there, on every path.
    let locked = [("authorization", "Bearer fbx_locked")];
    let (status, _) = raw(gate, &proxy_v1("10.10.0.9"), "POST", "/v1/responses", &locked, Some(&body)).await;
    assert_eq!(status, 200);
    let (status, text) = raw(gate, &proxy_v1("192.168.1.9"), "POST", "/v1/responses", &locked, Some(&body)).await;
    assert_eq!(status, 403);
    assert!(text.contains("this key doesn't work from 192.168.1.9"), "{text}");
    assert!(hook_containing(&s, "locked's key refused").await.is_some());
    assert_eq!(ask(&s, "fbx_locked", "gpt-up", &[]).await.0, 403, "loopback isn't on its list");
    let forged = [("authorization", "Bearer fbx_locked"), ("x-forwarded-for", "10.10.0.9")];
    let (status, _) = raw(gate, &proxy_v1("192.168.1.9"), "POST", "/v1/responses", &forged, Some(&body)).await;
    assert_eq!(status, 403, "a LAN client can't claim a listed address");

    // Without a management key the dashboard is this machine's alone: a LAN client
    // through the gate no longer counts as this machine.
    assert_eq!(raw(gate, &proxy_v1("10.10.0.7"), "GET", "/api/overview", &[], None).await.0, 403);
    assert_eq!(raw(gate, &proxy_v1("127.0.0.1"), "GET", "/api/overview", &[], None).await.0, 200);

    // The Clients page: each named key's addresses, and what is connected now.
    let usage: Value = reqwest::get(format!("{}/api/clients/usage", s.proxy.url)).await.unwrap().json().await.unwrap();
    let ips: Vec<&str> =
        usage["addresses"]["beast"].as_array().unwrap().iter().map(|a| a["ip"].as_str().unwrap()).collect();
    assert_eq!(ips.len(), 3, "{usage}");
    assert!(ips.contains(&"10.10.0.7") && ips.contains(&"100.101.7.12") && ips.contains(&"127.0.0.1"));
    let lan = usage["addresses"]["beast"].as_array().unwrap().iter().find(|a| a["ip"] == "10.10.0.7").unwrap();
    assert_eq!((lan["requests"].as_u64(), lan["via"].as_str()), (Some(2), Some("proxy_protocol")));
    assert_eq!(usage["addresses"]["locked"].as_array().unwrap().len(), 1, "refused requests aren't addresses it uses");
    let connected = usage["connected"].as_array().unwrap();
    assert!(
        connected.iter().any(|c| c["label"] == "beast" && c["ip"] == "10.10.0.7" && c["in_flight"] == 0),
        "{usage}"
    );

    // Pinned sessions say where they come from.
    let account = s.app.pool.all().into_iter().next().unwrap();
    let activity: Value = reqwest::get(format!("{}/api/accounts/{}/activity", s.proxy.url, account.id))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        activity["sessions"].as_array().unwrap().iter().all(|x| x["source"]["ip"].is_string() || x["requests"] == 0),
        "{activity}"
    );
}

#[tokio::test]
async fn with_a_forwarder_port_only_that_port_believes_forwarding_headers() {
    // A forwarder that falls back to the ordinary port connects from this machine; its
    // clients' own X-Forwarded-For must not pass for a trusted proxy's there.
    let s = setup(|cfg, _| {
        cfg.proxy_protocol_port = 1;
        cfg.api_keys.clear();
        cfg.named_clients = vec![NamedClient {
            id: "locked".into(),
            label: "locked".into(),
            key: "fbx_locked".into(),
            addresses: vec!["10.10.0.0/24".into()],
            ..Default::default()
        }];
    })
    .await;
    let (gate, _gate) = forwarded_port(&s.app).await;
    let forged = [("x-forwarded-for", "10.10.0.9")];
    assert_eq!(ask(&s, "fbx_locked", "gpt-up", &forged).await.0, 403, "seen as this machine, not 10.10.0.9");
    assert!(s.app.addresses.history("locked").is_empty());
    // Through the forwarder's port, tailscale serve's header still counts.
    let body = json!({"model": "gpt-up", "stream": true, "input": [{"role":"user","content":"hi"}]});
    let tailnet = [("authorization", "Bearer fbx_locked"), ("x-forwarded-for", "10.10.0.9")];
    let (status, _) = raw(gate, &proxy_v1("127.0.0.1"), "POST", "/v1/responses", &tailnet, Some(&body)).await;
    assert_eq!(status, 200);
    assert_eq!(last_request(&s).source.unwrap().ip.to_string(), "10.10.0.9");
}

#[tokio::test]
async fn websocket_turns_keep_a_keys_addresses_and_its_address_list() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let s = setup(|cfg, url| {
        cfg.codex_websockets = false;
        cfg.api_keys.clear();
        // Ids may be any text; the per-turn checks must still find the client.
        cfg.named_clients = vec![NamedClient {
            id: "café".into(),
            label: "Café".into(),
            key: "fbx_cafe".into(),
            addresses: vec!["127.0.0.1".into()],
            ..Default::default()
        }];
        cfg.notifications.webhooks = vec![format!("{url}/hook")];
    })
    .await;
    let mut request =
        format!("{}/v1/responses", s.proxy.url.replace("http://", "ws://")).into_client_request().unwrap();
    request.headers_mut().insert("authorization", "Bearer fbx_cafe".parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert!(s.app.addresses.history("café").is_empty(), "a handshake isn't a request");
    for _ in 0..3 {
        assert_eq!(websocket_turn(&mut socket).await["type"], "response.completed");
    }
    let history = s.app.addresses.history("café");
    assert_eq!((history.len(), history[0].1.requests), (1, 3), "each turn counts");
    let connected = s.app.addresses.connected();
    assert!(connected.iter().any(|c| c.key == "café" && c.sockets == 1), "{connected:?}");
    // Tightening the list refuses the next turn and says so.
    let mut cfg = (*s.app.cfg()).clone();
    cfg.named_clients[0].addresses = vec!["10.10.0.0/24".into()];
    s.app.set_config(cfg);
    let event = websocket_turn(&mut socket).await;
    assert_eq!((event["type"].as_str(), event["status"].as_u64()), (Some("error"), Some(403)), "{event}");
    assert!(hook_containing(&s, "Café's key refused").await.is_some());
    drop(socket);
}

#[tokio::test]
async fn untracked_requests_and_the_playground_still_say_who_was_there() {
    let s = setup(|_, _| {}).await;
    let (gate, _gate) = forwarded_port(&s.app).await;
    let key = [("authorization", "Bearer client")];
    assert_eq!(raw(gate, &proxy_v1("10.10.0.7"), "GET", "/v1/models", &key, None).await.0, 200);
    let connected = s.app.addresses.connected();
    assert!(connected.iter().any(|c| c.ip.to_string() == "10.10.0.7" && c.in_flight == 0), "{connected:?}");
    // The dashboard's playground keeps the dashboard user's address.
    let body = json!({"model": "gpt-up", "prompt": "hi"});
    let (status, _) = raw(gate, &proxy_v1("127.0.0.1"), "POST", "/api/playground", &[], Some(&body)).await;
    assert_eq!(status, 200);
    let log = last_request(&s);
    assert_eq!(log.key_label.as_deref(), Some("Dashboard playground"));
    assert_eq!(
        log.source.map(|x| (x.ip.to_string(), x.via)),
        Some(("127.0.0.1".into(), crate::source::Via::ProxyProtocol))
    );
}

#[tokio::test]
async fn an_unreadable_forwarding_header_is_not_the_proxy_itself() {
    let s = setup(|cfg, _| {
        cfg.api_keys.clear();
        cfg.named_clients = vec![NamedClient {
            id: "local".into(),
            label: "local".into(),
            key: "fbx_local".into(),
            addresses: vec!["127.0.0.1".into()],
            ..Default::default()
        }];
    })
    .await;
    assert_eq!(ask(&s, "fbx_local", "gpt-up", &[]).await.0, 200, "a tool on this machine");
    let (status, text) = ask(&s, "fbx_local", "gpt-up", &[("x-forwarded-for", "unknown")]).await;
    assert_eq!(status, 403, "a client behind the proxy, spoiling its header: {text}");
    assert!(text.contains("an address the proxy in front didn't give"), "{text}");
    for (name, value) in [
        ("x-forwarded-for", "10.0.0.1,"),
        ("x-forwarded-for", "unknown, 127.0.0.1"),
        ("forwarded", "for=unknown, for=127.0.0.1"),
    ] {
        assert_eq!(ask(&s, "fbx_local", "gpt-up", &[(name, value)]).await.0, 403, "{name}: {value}");
    }
    // A fully readable local client and a direct local tool still work.
    assert_eq!(ask(&s, "fbx_local", "gpt-up", &[("x-forwarded-for", "127.0.0.1")]).await.0, 200);
    assert_eq!(ask(&s, "fbx_local", "gpt-up", &[]).await.0, 200);
}

#[tokio::test]
async fn beast_cli_requests_keep_their_address_on_the_forwarder_port() {
    let s = setup(|cfg, _| {
        cfg.proxy_protocol_port = 1;
        cfg.api_keys.clear();
        cfg.named_clients = vec![NamedClient {
            id: "the-beast".into(),
            label: "The Beast".into(),
            key: "fbx_beast".into(),
            addresses: vec!["10.10.0.7".into()],
            ..Default::default()
        }];
    })
    .await;
    let (gate, _gate) = forwarded_port(&s.app).await;
    let codex = json!({"model":"gpt-up","stream":true,"input":[{"role":"user","content":"hi"}]});
    let claude = json!({"model":"gpt-up","stream":true,"max_tokens":16,
        "messages":[{"role":"user","content":"hi"}]});
    for (path, body, agent, completed) in [
        ("/v1/responses", &codex, "codex_cli_rs/0.163.0", "response.completed"),
        ("/v1/messages", &claude, "claude-cli/2.1.304 (external, cli)", "message_stop"),
    ] {
        let headers = [
            ("authorization", "Bearer fbx_beast"),
            ("user-agent", agent),
            // A LAN client's own forwarding headers never override its PROXY address.
            ("x-forwarded-for", "unknown, 127.0.0.1"),
        ];
        let (status, text) = raw(gate, &proxy_v1("10.10.0.7"), "POST", path, &headers, Some(body)).await;
        assert_eq!(status, 200, "{path}: {text}");
        assert!(text.contains(completed), "{path}: {text}");
        let source = last_request(&s).source.unwrap();
        assert_eq!((source.ip.to_string(), source.via), ("10.10.0.7".into(), crate::source::Via::ProxyProtocol));
    }
}

#[tokio::test]
async fn proxy_protocol_port_takes_only_trusted_forwarders_with_a_header() {
    let s = setup(|_, _| {}).await;
    let (gate, _gate) = forwarded_port(&s.app).await;
    let key = [("authorization", "Bearer client")];
    assert_eq!(raw(gate, &proxy_v1("10.10.0.7"), "GET", "/v1/models", &key, None).await.0, 200);
    assert_eq!(raw(gate, "", "GET", "/v1/models", &key, None).await.0, 0, "no header, no connection");
    assert_eq!(raw(gate, "PROXY TCP4 nonsense\r\n", "GET", "/v1/models", &key, None).await.0, 0);
    // LOCAL (a health check) is the forwarder's own connection.
    assert_eq!(raw(gate, "PROXY UNKNOWN\r\n", "GET", "/v1/models", &key, None).await.0, 200);
    // Only trusted proxies may connect at all.
    let mut cfg = (*s.app.cfg()).clone();
    cfg.trusted_proxies = Some(vec!["10.99.0.1".into()]);
    s.app.set_config(cfg);
    assert_eq!(raw(gate, &proxy_v1("10.10.0.7"), "GET", "/v1/models", &key, None).await.0, 0);
}

#[tokio::test]
async fn wrong_management_keys_lock_out_only_their_own_address() {
    let s = setup(|cfg, _| cfg.management_key = "right-key".into()).await;
    let (gate, _gate) = forwarded_port(&s.app).await;
    let get = |client: &'static str, key: &'static str| {
        let bearer = format!("Bearer {key}");
        async move { raw(gate, &proxy_v1(client), "GET", "/api/overview", &[("authorization", &bearer)], None).await.0 }
    };
    for _ in 0..5 {
        assert_eq!(get("10.10.0.50", "wrong").await, 401);
    }
    assert_eq!(get("10.10.0.50", "right-key").await, 429);
    assert_eq!(get("10.10.0.51", "right-key").await, 200, "another machine through the same gate");
    let local = reqwest::Client::new().get(format!("{}/api/overview", s.proxy.url)).bearer_auth("right-key");
    assert_eq!(local.send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn embedding_concurrency_keeps_output_order_and_records_each_chunk_once() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.clear();
        cfg.embeddings.concurrency = 3;
        cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
        cfg.vertex_api_key =
            vec![KeyEntry { api_key: "google".into(), base_url: Some(url.into()), ..Default::default() }];
    })
    .await;
    s.mock.embedding_delay.store(true, std::sync::atomic::Ordering::Relaxed);
    let response = reqwest::Client::new()
        .post(format!("{}/v1/embeddings", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":"gemini-embedding-001","input":["0","1","2","3","4","5"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    for i in 0..6 {
        assert_eq!(body["data"][i]["embedding"][0].as_f64(), Some(i as f64));
    }
    assert_eq!(s.mock.embedding_peak.load(std::sync::atomic::Ordering::Relaxed), 3);
    let store = s.app.usage.as_ref().unwrap();
    store.flush().await.unwrap();
    let counts: (u64, u64, u64) = store
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*),SUM(input),SUM(json_extract(payload,'$.logical_success')=1) FROM usage_observations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(counts, (6, 18, 1));
    let log = s.app.stats.recent.lock().back().unwrap().clone();
    assert_eq!(log.attempts, 1);
    assert_eq!(log.chunks, 6);
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_embedding_failure_drains_paid_chunks_without_replay_or_new_work() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.clear();
        cfg.embeddings.concurrency = 3;
        cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
        cfg.vertex_api_key = ["a", "b"]
            .map(|k| KeyEntry { api_key: k.into(), base_url: Some(url.into()), ..Default::default() })
            .to_vec();
    })
    .await;
    s.mock.embedding_delay.store(true, std::sync::atomic::Ordering::Relaxed);
    let response = reqwest::Client::new()
        .post(format!("{}/v1/embeddings", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":"gemini-embedding-001","input":["0","fail","2","3","4"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(s.mock.embedding_calls.lock().len(), 3);
    let store = s.app.usage.as_ref().unwrap();
    store.flush().await.unwrap();
    let counts: (u64, u64, u64) = store
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*),SUM(input),SUM(json_extract(payload,'$.logical_success')=0) FROM usage_observations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(counts, (3, 6, 1));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_embedding_vectors_record_usage_and_logical_failure_without_replay() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.clear();
        cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
        cfg.vertex_api_key = ["a", "b"]
            .map(|key| KeyEntry { api_key: key.into(), base_url: Some(url.into()), ..Default::default() })
            .to_vec();
    })
    .await;
    // The mock's float parser emits a null vector component for NaN.
    let response = reqwest::Client::new()
        .post(format!("{}/v1/embeddings", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":"gemini-embedding-001","input":["NaN"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(s.mock.embedding_calls.lock().len(), 1);
    let store = s.app.usage.as_ref().unwrap();
    store.flush().await.unwrap();
    let counts: (u64, u64, u64) = store
        .call(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*),SUM(input),SUM(json_extract(payload,'$.logical_success')=0) FROM usage_observations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(counts, (1, 3, 1));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn embedding_result_cache_is_opt_in_scoped_and_has_zero_provider_usage_on_hit() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.clear();
        cfg.api_keys.push("second-client".into());
        cfg.embeddings.cache_seconds = 60;
        cfg.vertex_api_key =
            vec![KeyEntry { api_key: "google".into(), base_url: Some(url.into()), ..Default::default() }];
    })
    .await;
    let body = json!({"model":"gemini-embedding-001","input":["1"],"dimensions":2});
    for (i, (key, dimensions)) in
        [("client", 2), ("client", 2), ("second-client", 2), ("client", 3)].into_iter().enumerate()
    {
        let mut request = body.clone();
        request["dimensions"] = dimensions.into();
        let response = reqwest::Client::new()
            .post(format!("{}/v1/embeddings", s.proxy.url))
            .bearer_auth(key)
            .json(&request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let value: Value = response.json().await.unwrap();
        if i == 1 {
            assert_eq!(value["fusebox_cache_hit"], true);
            assert_eq!(value["usage"]["total_tokens"], 0);
        } else {
            assert!(value["fusebox_cache_hit"].is_null());
        }
    }
    assert_eq!(s.mock.embedding_calls.lock().len(), 3);
    let mut cfg = (*s.app.cfg()).clone();
    cfg.embeddings.cache_seconds = 0;
    s.app.set_config(cfg.clone());
    cfg.embeddings.cache_seconds = 60;
    s.app.set_config(cfg);
    let value: Value = reqwest::Client::new()
        .post(format!("{}/v1/embeddings", s.proxy.url))
        .bearer_auth("client")
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(value["fusebox_cache_hit"].is_null(), "disabled cache retained an old result");
    assert_eq!(s.mock.embedding_calls.lock().len(), 4);
}

#[tokio::test]
async fn token_and_latency_metrics_share_the_actual_provider_model_cohort() {
    let s = setup(|cfg, _| {
        for entry in &mut cfg.codex_api_key {
            entry.models = vec![crate::config::ModelAlias { name: "gpt-up".into(), alias: Some("friendly".into()) }];
        }
    })
    .await;
    assert_eq!(ask(&s, "client", "friendly", &[]).await.0, 200);
    let metrics =
        reqwest::Client::new().get(format!("{}/metrics", s.proxy.url)).send().await.unwrap().text().await.unwrap();
    let cohort = "provider=\"openai\",model=\"gpt-up\",transport=\"http\"";
    assert!(metrics.contains(&format!("fusebox_usage_tokens_total{{{cohort},kind=\"input\"}} 10")), "{metrics}");
    assert!(metrics.contains(&format!("fusebox_total_seconds_count{{{cohort}}} 1")), "{metrics}");
    assert!(!metrics.contains("provider=\"codex\",model=\"friendly\""));
}

#[tokio::test]
async fn absolute_pre_output_timeout_is_terminal_and_does_not_duplicate_inference() {
    let s = setup(|cfg, _| {
        cfg.stream_limits.pre_output_timeout_seconds = 1;
        cfg.first_token_timeout_seconds = 5;
    })
    .await;
    s.mock.acts.lock().insert(("a".into(), "gpt-up".into()), Act::Stall);
    let start = Instant::now();
    let response = ask(&s, "client", "gpt-up", &[]).await;
    assert_eq!(response.0, 504);
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(s.mock.calls.lock().len(), 1);
}

#[tokio::test]
async fn gateway_timeout_events_inside_a_stream_are_answered_not_repeated() {
    let s = setup(|cfg, _| cfg.codex_api_key[0].priority = 10).await;
    s.mock.acts.lock().insert(("a".into(), "gpt-gw".into()), Act::GatewayEvent);
    // The provider may still be generating, as with an HTTP 504.
    assert_eq!(ask(&s, "client", "gpt-gw", &[]).await.0, 504);
    assert_eq!(s.mock.calls.lock().len(), 1);
}

#[tokio::test]
async fn an_oversized_unfinished_first_event_still_meets_the_first_event_deadline() {
    let s = setup(|cfg, _| {
        cfg.codex_api_key[0].priority = 10;
        cfg.first_token_timeout_seconds = 1;
        cfg.stream_limits.bootstrap_bytes = 1024;
    })
    .await;
    s.mock.acts.lock().insert(("a".into(), "gpt-huge".into()), Act::HugeStall);
    let started = Instant::now();
    assert_eq!(ask(&s, "client", "gpt-huge", &[]).await, (200, "b:gpt-huge".into()));
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn passthrough_event_limits_follow_the_upstream_model_behind_an_alias() {
    let s = setup(|cfg, _| {
        cfg.codex_api_key.truncate(1);
        cfg.codex_api_key[0].models =
            vec![crate::config::ModelAlias { name: "gpt-image-x".into(), alias: Some("artist".into()) }];
        cfg.stream_limits.event_bytes = 2048;
        cfg.stream_limits.media_event_bytes = 1 << 20;
    })
    .await;
    s.mock.acts.lock().insert(("a".into(), "gpt-image-x".into()), Act::BigDelta);
    assert_eq!(ask(&s, "client", "artist", &[]).await, (200, "x".repeat(4096)));
}

#[tokio::test]
async fn codex_image_streams_use_the_media_limit_and_report_exceeding_it() {
    let s = setup(|cfg, _| {
        cfg.codex_api_key.truncate(1);
        cfg.stream_limits.event_bytes = 1024;
        cfg.stream_limits.media_event_bytes = 1024;
    })
    .await;
    *s.app.pool.all()[0].cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
        access_token: "a".into(),
        refresh_token: String::new(),
        expires_at: Some(chrono::Utc::now() + chrono::Duration::days(1)),
        email: None,
        account_id: Some("account".into()),
        base_url: Some(format!("{}/v1", s._provider.url)),
        project_id: None,
        raw: Default::default(),
    });
    let account = &s.app.pool.all()[0];
    account.state.lock().credential_identity = account.cred.read().identity(account.provider);
    s.mock.acts.lock().insert(("a".into(), "gpt-5.4-mini".into()), Act::BigImage);
    let response = reqwest::Client::new()
        .post(format!("{}/v1/images/generations", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":"gpt-image-2","prompt":"a lighthouse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    let text = response.text().await.unwrap();
    assert!(text.contains(crate::sse::LIMIT_ERROR), "{text}");
}

#[tokio::test]
async fn codex_images_apply_conversation_identity_extensions_custom_headers_and_residency() {
    let s = setup(|cfg, _| {
        cfg.codex_api_key.truncate(1);
        cfg.codex_api_key[0].headers.insert("x-provider-feature".into(), "operator-feature".into());
        cfg.upstream_header_allowlist.insert("codex".into(), vec!["x-provider-extra".into()]);
    })
    .await;
    let account = &s.app.pool.all()[0];
    *account.cred.write() = crate::accounts::Credential::OAuth(crate::accounts::OAuth {
        access_token: "a".into(),
        account_id: Some("selected-account".into()),
        base_url: Some(format!("{}/v1", s._provider.url)),
        ..Default::default()
    });
    account.state.lock().credential_identity = account.cred.read().identity(account.provider);
    s.mock.acts.lock().insert(("a".into(), "gpt-5.4-mini".into()), Act::BigImage);
    for caller_session in ["caller-A", "caller-B"] {
        let response = reqwest::Client::new()
            .post(format!("{}/v1/images/generations", s.proxy.url))
            .bearer_auth("client")
            .header("thread-id", "image-chat")
            .header("session_id", caller_session)
            .header("x-provider-extra", "explicit-extra")
            .header("x-openai-internal-codex-residency", "us")
            .header("x-gateway-secret", "FAKE_PRIVATE_SECRET")
            .json(&json!({"model":"gpt-image-2","prompt":"a lighthouse"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    }
    {
        let captures = s.mock.response_headers.lock();
        assert_eq!(captures.len(), 2);
        assert_eq!(captures[0]["session-id"], captures[1]["session-id"]);
        assert!(uuid::Uuid::parse_str(captures[0]["session-id"].to_str().unwrap()).is_ok());
        for headers in captures.iter() {
            assert!(!headers.contains_key("session_id"));
            assert!(!headers.contains_key("x-gateway-secret"));
            assert_eq!(headers["chatgpt-account-id"], "selected-account");
            assert_eq!(headers["x-provider-feature"], "operator-feature");
            assert_eq!(headers["x-provider-extra"], "explicit-extra");
            assert_eq!(headers["x-openai-internal-codex-residency"], "us");
        }
    }
    let rejected = reqwest::Client::new()
        .post(format!("{}/v1/images/generations", s.proxy.url))
        .bearer_auth("client")
        .header("x-openai-internal-codex-residency", "us,eu")
        .json(&json!({"model":"gpt-image-2","prompt":"a lighthouse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    assert_eq!(s.mock.response_headers.lock().len(), 2);
}

async fn embed(s: &Setup, model: &str, input: Value) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/v1/embeddings", s.proxy.url))
        .bearer_auth("client")
        .json(&json!({"model":model,"input":input}))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn embedding_failover_to_google_records_each_attempt_once() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.truncate(1);
        cfg.codex_api_key[0].priority = 10;
        cfg.usage.database = Some(format!("{}/usage.sqlite3", cfg.auth_dir));
        cfg.vertex_api_key =
            vec![KeyEntry { api_key: "google".into(), base_url: Some(url.into()), ..Default::default() }];
    })
    .await;
    s.mock.embedding_unavailable.store(true, std::sync::atomic::Ordering::Relaxed);
    let (status, _) = embed(&s, "text-embedding-005", json!(["1", "2"])).await;
    assert_eq!(status, 200);
    let log = last_request(&s);
    assert_eq!((log.attempts, log.chunks, log.input_tokens), (2, 1, 6));
    let routes = &log.routing_attempts;
    assert_eq!(routes.iter().map(|a| a.status).collect::<Vec<_>>(), [Some(503), Some(200)]);
    assert!(routes.iter().all(|a| a.destination == Some("custom")
        && a.transport == Some("http")
        && a.model.as_deref() == Some("text-embedding-005")));
    let store = s.app.usage.as_ref().unwrap();
    store.flush().await.unwrap();
    // The failed OpenAI-shaped attempt keeps no usage; Vertex's chunk records its own.
    let (rows, tokens): (i64, i64) = store
        .call(|conn| {
            Ok(conn.query_row("SELECT COUNT(*),COALESCE(SUM(input),0) FROM usage_observations", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?)
        })
        .await
        .unwrap();
    assert_eq!((rows, tokens), (2, 6));
    store.shutdown().await.unwrap();
}

#[tokio::test]
async fn embedding_failover_from_google_reports_the_answering_attempt() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.truncate(1);
        cfg.vertex_api_key =
            vec![KeyEntry { api_key: "google".into(), base_url: Some(url.into()), priority: 10, ..Default::default() }];
    })
    .await;
    let (status, _) = embed(&s, "text-embedding-005", json!(["fail"])).await;
    assert_eq!(status, 200);
    let log = last_request(&s);
    assert_eq!((log.provider.as_str(), log.chunks, log.input_tokens), ("codex", 0, 3));
}

#[tokio::test]
async fn an_executed_embedding_chunk_with_missing_vectors_is_not_replayed() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.clear();
        cfg.vertex_api_key = ["a", "b"]
            .map(|k| KeyEntry { api_key: k.into(), base_url: Some(url.into()), ..Default::default() })
            .to_vec();
    })
    .await;
    let (status, _) = embed(&s, "gemini-embedding-001", json!(["short"])).await;
    assert_eq!(status, 502);
    assert_eq!(s.mock.embedding_calls.lock().len(), 1);
}

#[tokio::test]
async fn embedding_cache_hits_name_their_account_without_counting_an_attempt() {
    let s = setup(|cfg, url| {
        cfg.codex_api_key.clear();
        cfg.embeddings.cache_seconds = 60;
        cfg.vertex_api_key =
            vec![KeyEntry { api_key: "google".into(), base_url: Some(url.into()), ..Default::default() }];
    })
    .await;
    assert_eq!(embed(&s, "gemini-embedding-001", json!(["1"])).await.0, 200);
    let first = last_request(&s);
    let (status, body) = embed(&s, "gemini-embedding-001", json!(["1"])).await;
    assert_eq!((status, body["fusebox_cache_hit"].as_bool()), (200, Some(true)));
    let hit = last_request(&s);
    assert_eq!(s.mock.embedding_calls.lock().len(), 1);
    assert!(!hit.account_id.is_empty());
    assert_eq!((hit.provider, hit.account_id, hit.attempts), (first.provider, first.account_id, 0));
}

/// Google's Cloud Code for two Antigravity accounts: `ag-a`'s token gets `refusal`,
/// `ag-b`'s a normal answer.
struct Google {
    refusal: (StatusCode, Value),
    calls: Mutex<Vec<String>>,
    /// `fetchAvailableModels` requests: the token and the body.
    model_lists: Mutex<Vec<(String, Value)>>,
}

async fn google(State(g): State<Arc<Google>>, uri: axum::http::Uri, headers: HeaderMap, body: String) -> Response {
    let token = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let token = token.trim_start_matches("Bearer ").to_string();
    if uri.path().ends_with(":fetchAvailableModels") {
        g.model_lists.lock().push((token, serde_json::from_str(&body).unwrap_or_default()));
        return Json(json!({"models": {"gemini-3-flash": {"displayName": "Gemini 3 Flash"},
            "gemini-4-neon-high": {"displayName": "Gemini 4 Neon (High)"}, "tab_flash_lite_preview": {}}}))
        .into_response();
    }
    g.calls.lock().push(token.clone());
    if token == "ag-a" {
        return (g.refusal.0, Json(g.refusal.1.clone())).into_response();
    }
    let chunk = json!({"response": {"candidates": [{"content": {"role": "model", "parts": [{"text": "from b"}]},
        "finishReason": "STOP"}], "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}}});
    ([("content-type", "text/event-stream")], format!("data: {chunk}\n\n")).into_response()
}

struct GoogleSetup {
    app: Arc<App>,
    proxy: Server,
    google: Arc<Google>,
    _upstream: Server,
    dir: std::path::PathBuf,
}

impl Drop for GoogleSetup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Two Antigravity sign-ins against the mock; `a` goes first.
async fn antigravity_pair(refusal: (StatusCode, Value)) -> GoogleSetup {
    let google = Arc::new(Google { refusal, calls: Mutex::default(), model_lists: Mutex::default() });
    let upstream = serve(axum::Router::new().fallback(post(self::google)).with_state(google.clone())).await;
    let dir = std::env::temp_dir().join(format!("fusebox-antigravity-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, priority) in [("a", 10), ("b", 0)] {
        let file = json!({"type": "antigravity", "access_token": format!("ag-{name}"), "refresh_token": "r",
            "expired": "2099-01-01T00:00:00Z", "email": format!("{name}@example.invalid"), "project_id": "p",
            "base_url": upstream.url, "priority": priority});
        std::fs::write(dir.join(format!("antigravity-{name}.json")), file.to_string()).unwrap();
    }
    let cfg = Config { auth_dir: dir.to_string_lossy().into(), api_keys: vec!["client".into()], ..Default::default() };
    let app = App::new(cfg, dir.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    GoogleSetup { app, proxy, google, _upstream: upstream, dir }
}

impl GoogleSetup {
    async fn chat(&self, model: &str) -> (u16, String) {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hello"}]});
        let resp = reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", self.proxy.url))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    }

    fn account(&self, name: &str) -> Arc<crate::accounts::Account> {
        self.app.pool.all().into_iter().find(|a| a.label.starts_with(name)).unwrap()
    }

    fn calls(&self) -> Vec<String> {
        self.google.calls.lock().clone()
    }
}

#[tokio::test]
async fn a_model_google_does_not_offer_an_antigravity_account_goes_to_another() {
    let not_found =
        json!({"error": {"code": 404, "message": "Requested entity was not found.", "status": "NOT_FOUND"}});
    let s = antigravity_pair((StatusCode::NOT_FOUND, not_found)).await;
    // Named with its provider or not, the request goes on to an account that has it.
    let (status, body) = s.chat("antigravity/gemini-4-neon-high").await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("from b"), "{body}");
    assert_eq!(s.calls(), ["ag-a", "ag-b"]);
    // Until its list is read again, `a` is not asked for it, even by a client that names
    // Antigravity; its other models still go to it, and nothing is paused or rate limited.
    let a = s.account("a");
    assert!(a.resolve("gemini-4-neon-high").is_none());
    assert!(a.resolve_with("gemini-4-neon-high", true).is_none());
    assert!(a.cooling_until("gemini-4-neon-high").is_none());
    assert!(a.state.lock().pauses(chrono::Utc::now()).is_empty());
    assert!(a.state.lock().last_error(chrono::Utc::now()).is_some_and(|e| e.contains("does not offer")));
    assert_eq!(s.chat("gemini-4-neon-high").await.0, 200);
    assert_eq!(s.calls(), ["ag-a", "ag-b", "ag-b"]);
    assert!(a.resolve("gemini-3-flash").is_some());
    // A fresh model list answers it.
    a.offers_again();
    assert!(a.resolve("gemini-4-neon-high").is_some());

    // With a list of its own, the model leaves the list instead.
    *a.discovered.write() = vec!["gemini-3-flash".into(), "gemini-4-carbon-high".into()];
    // (Only `a` lists it, so the request goes there whatever account the session had.)
    *s.account("b").discovered.write() = vec!["gemini-3-flash".into()];
    assert_eq!(s.chat("gemini-4-carbon-high").await.0, 404);
    assert_eq!(s.calls().last().map(String::as_str), Some("ag-a"));
    assert_eq!(*a.discovered.read(), ["gemini-3-flash"]);
    assert!(a.resolve("gemini-4-carbon-high").is_none());
    assert!(a.cooling_until("gemini-4-carbon-high").is_none(), "no pause needed: it no longer routes here");
}

#[tokio::test]
async fn an_antigravity_account_google_suspends_sits_out_until_its_owner_clears_it() {
    let tos = crate::antigravity::tests::tos_violation();
    let s = antigravity_pair((StatusCode::FORBIDDEN, tos)).await;
    let (status, body) = s.chat("gemini-4-neon-high").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(s.calls(), ["ag-a", "ag-b"]);
    let a = s.account("a");
    let hold = a.google_hold().expect("held");
    assert_eq!(hold.kind, crate::antigravity::HoldKind::Suspended);
    assert!(a.held_out());
    let shown = a.snapshot();
    assert_eq!(shown["google_hold"]["link"], "https://support.google.com/accounts/contact/appeal?case=1");
    assert!(shown["last_error"].as_str().unwrap().starts_with("Google suspended this account"));
    let order = s.app.pool.route_order("gemini-4-neon-high", &s.app.cfg(), None, &HashMap::new());
    let step = order.iter().find(|step| step.account == a.id).unwrap();
    assert_eq!(step.state, "held");
    // Nothing more goes to it, whatever the model.
    assert_eq!(s.chat("gemini-3-flash").await.0, 200);
    assert_eq!(s.calls(), ["ag-a", "ag-b", "ag-b"]);
    // A restart keeps it out.
    let saved = crate::quota::Saved::of(&s.app.pool);
    let restarted = crate::accounts::Pool::default();
    restarted.reload(&s.app.cfg());
    saved.restore(&restarted);
    let again = restarted.all().into_iter().find(|x| x.id == a.id).unwrap();
    assert_eq!(again.google_hold().map(|h| h.kind), Some(crate::antigravity::HoldKind::Suspended));
    // Nothing else hides it or ends it: not another error, not clearing cooldowns (or a
    // refresh that worked), not a request that was already running when it came.
    a.state.lock().set_error("refresh failed: 503 Service Unavailable");
    a.state.lock().set_temporary_error("404: gone", chrono::Utc::now() + chrono::Duration::minutes(1));
    assert_eq!(a.state.lock().last_error_id(chrono::Utc::now()), hold.error_id.as_deref());
    a.state.lock().clear_error();
    a.record_ok();
    let shown = a.google_hold().expect("still held");
    assert!(a.held_out());
    let id = a.state.lock().last_error_id(chrono::Utc::now()).map(String::from);
    assert!(id.is_some() && id != hold.error_id, "shown again, with an ID that dismisses it");
    assert_eq!(shown.error_id, id);
    assert!(a.snapshot()["last_error"].as_str().unwrap().starts_with("Google suspended this account"));
    // An older error's ID ends nothing.
    assert!(!a.state.lock().clear_error_if(&hold.error_id.unwrap()));
    // Clearing its error is the owner's word that it may serve again.
    assert!(a.state.lock().clear_error_if(&id.unwrap()));
    assert!(a.google_hold().is_none() && !a.held_out());
    assert!(a.state.lock().last_error(chrono::Utc::now()).is_none());
}

#[tokio::test]
async fn antigravity_accounts_learn_their_own_models_for_their_project() {
    let not_found =
        json!({"error": {"code": 404, "message": "Requested entity was not found.", "status": "NOT_FOUND"}});
    let s = antigravity_pair((StatusCode::NOT_FOUND, not_found)).await;
    let a = s.account("a");
    assert!(a.resolve("gemini-4-carbon-high").is_some(), "the built-in list until it reports");
    assert!(crate::discovery::refresh_due(&s.app).await);
    let mut asked = s.google.model_lists.lock().clone();
    asked.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(asked, [("ag-a".to_string(), json!({"project": "p"})), ("ag-b".to_string(), json!({"project": "p"}))]);
    assert_eq!(*a.discovered.read(), ["gemini-3-flash", "gemini-4-neon-high"]);
    assert!(a.resolve("gemini-4-carbon-high").is_none(), "not offered to it");
    let names: Vec<String> = s.app.pool.models().into_iter().map(|(m, _)| m).collect();
    assert_eq!(names, ["gemini-3-flash", "gemini-4-neon-high"]);
    // Not asked again for six hours.
    assert!(!crate::discovery::refresh_due(&s.app).await);
    assert_eq!(s.google.model_lists.lock().len(), 2);
    // A 404 takes the model off `a`'s list until the next check, here and after a restart.
    assert_eq!(s.chat("gemini-4-neon-high").await.0, 200);
    assert_eq!(*a.discovered.read(), ["gemini-3-flash"]);
    s.app.models.apply(&s.app.pool);
    assert_eq!(*a.discovered.read(), ["gemini-3-flash"]);
    let b = s.account("b");
    assert_eq!(*b.discovered.read(), ["gemini-3-flash", "gemini-4-neon-high"]);
}

#[tokio::test]
async fn antigravity_tos_pause_breaker_halts_sibling_failover_without_affecting_other_providers() {
    let mut tos = crate::antigravity::tests::tos_violation();
    tos["error"]["details"][0]["reason"] = "TOS_VIOLATION_CONTACT_SUPPORT".into();
    let s = antigravity_pair((StatusCode::FORBIDDEN, tos)).await;

    // Add a watch-only Antigravity file and a Gemini API-key provider serving gemini-3.8-flash.
    std::fs::write(
        s.dir.join("antigravity-watch.json"),
        json!({
            "type": "antigravity",
            "email": "watch@example.invalid",
            "watch": {"collector": "mac"}
        })
        .to_string(),
    )
    .unwrap();
    let gemini_calls: Arc<Mutex<usize>> = Arc::default();
    let gemini_calls2 = gemini_calls.clone();
    let gemini_mock = serve(axum::Router::new().fallback(post(move || {
        let calls = gemini_calls2.clone();
        async move {
            *calls.lock() += 1;
            let chunk = json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": "from gemini key"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 2, "totalTokenCount": 4}
            });
            ([("content-type", "text/event-stream")], format!("data: {chunk}\n\n")).into_response()
        }
    })))
    .await;
    let mut cfg = (*s.app.cfg()).clone();
    cfg.antigravity_tos_pause_seconds = 3600;
    cfg.gemini_api_key = vec![crate::config::KeyEntry {
        api_key: "gem-k".into(),
        base_url: Some(gemini_mock.url.clone()),
        ..Default::default()
    }];
    s.app.set_config(cfg);

    // 1. First Antigravity-only request hits `ag-a` -> TOS_VIOLATION_CONTACT_SUPPORT arms the
    // pool-wide breaker, immediately returns 503, and NEVER calls sibling `ag-b`.
    let (status, body) = s.chat("gemini-4-neon-high").await;
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("Antigravity direct-proxy accounts are paused"), "{body}");
    assert_eq!(s.calls(), ["ag-a"], "sibling ag-b must never be retried during TOS pause");
    assert!(s.app.antigravity_tos_paused_until().is_some());

    // 2. Subsequent Antigravity request during the pause window returns 503 with zero upstream calls.
    let (status, body) = s.chat("antigravity/gemini-3-flash").await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(s.calls(), ["ag-a"]);

    // 3. Watch-only account is untouched, and another provider (Gemini API key) still serves cleanly.
    let watch = s.app.pool.get("file:antigravity-watch.json").unwrap();
    assert!(watch.google_hold().is_none());
    let (status, body) = s.chat("gemini-3.8-flash").await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("from gemini key"), "{body}");
    assert_eq!(*gemini_calls.lock(), 1);
}

#[tokio::test]
async fn antigravity_observes_and_scrubs_foreign_thought_signatures_on_cross_account_failover() {
    let seen_bodies: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let seen2 = seen_bodies.clone();
    let upstream = serve(axum::Router::new().fallback(post(move |headers: HeaderMap, body: String| {
        let seen = seen2.clone();
        async move {
            let token = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .trim_start_matches("Bearer ")
                .to_string();
            let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
            seen.lock().push((token.clone(), parsed));
            let chunk = json!({
                "response": {
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [
                                {"thought": true, "text": "chain", "thoughtSignature": format!("sig-of-{token}")},
                                {"text": format!("reply from {token}")}
                            ]
                        },
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 2, "totalTokenCount": 5}
                }
            });
            ([("content-type", "text/event-stream")], format!("data: {chunk}\n\n")).into_response()
        }
    })))
    .await;

    let dir = std::env::temp_dir().join(format!("fusebox-ag-sig-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, priority) in [("a", 10), ("b", 0)] {
        let file = json!({
            "type": "antigravity",
            "access_token": format!("ag-{name}"),
            "refresh_token": "r",
            "expired": "2099-01-01T00:00:00Z",
            "email": format!("{name}@example.invalid"),
            "project_id": "p",
            "base_url": upstream.url,
            "priority": priority
        });
        std::fs::write(dir.join(format!("antigravity-{name}.json")), file.to_string()).unwrap();
    }
    let cfg = Config { auth_dir: dir.to_string_lossy().into(), api_keys: vec!["client".into()], ..Default::default() };
    let app = App::new(cfg, dir.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;

    // 1. First Gemini call lands on `ag-a` and records `sig-of-ag-a` as owned by `file:antigravity-a.json`.
    let resp = reqwest::Client::new()
        .post(format!("{}/v1beta/models/gemini-4-neon-high:generateContent", proxy.url))
        .header("x-goog-api-key", "client")
        .json(&json!({"contents": [{"role": "user", "parts": [{"text": "turn 1"}]}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(app.ag_signatures.lookup("sig-of-ag-a").as_deref(), Some("file:antigravity-a.json"));

    // 2. Disable `ag-a` to force failover to `ag-b`, replaying `sig-of-ag-a` plus an unknown signature.
    app.pool.get("file:antigravity-a.json").unwrap().state.lock().disabled = true;
    let replay = json!({
        "contents": [
            {"role": "user", "parts": [{"text": "turn 1"}]},
            {
                "role": "model",
                "parts": [
                    {"thought": true, "text": "chain", "thoughtSignature": "sig-of-ag-a"},
                    {"functionCall": {"name": "lookup", "args": {}}, "thoughtSignature": "sig-of-ag-a"},
                    {"functionCall": {"name": "other", "args": {}}, "thoughtSignature": "untracked-client-sig"}
                ]
            },
            {"role": "user", "parts": [{"text": "turn 2"}]}
        ]
    });
    let resp = reqwest::Client::new()
        .post(format!("{}/v1beta/models/gemini-4-neon-high:generateContent", proxy.url))
        .header("x-goog-api-key", "client")
        .json(&replay)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let sent = seen_bodies.lock().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].0, "ag-b");
    let parts = sent[1].1["request"]["contents"][1]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "foreign thought dropped, two functionCalls kept: {parts:?}");
    assert_eq!(parts[0]["thoughtSignature"], crate::antigravity::SKIP_THOUGHT_SIGNATURE);
    assert_eq!(parts[1]["thoughtSignature"], "untracked-client-sig");
    // And two accounts sent distinct account-salted sessionIds.
    assert_ne!(sent[0].1["request"]["sessionId"], sent[1].1["request"]["sessionId"]);

    // 3. Claude-on-Antigravity failover scrubs foreign signature WITHOUT injecting Gemini sentinel.
    let resp = reqwest::Client::new()
        .post(format!("{}/v1beta/models/claude-opus-5-5:generateContent", proxy.url))
        .header("x-goog-api-key", "client")
        .json(&replay)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let sent_claude = seen_bodies.lock().last().unwrap().1.clone();
    let cparts = sent_claude["request"]["contents"][1]["parts"].as_array().unwrap();
    assert!(cparts[0].get("thoughtSignature").is_none());
    assert!(!sent_claude.to_string().contains(crate::antigravity::SKIP_THOUGHT_SIGNATURE));
    assert_eq!(cparts[1]["thoughtSignature"], "untracked-client-sig");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn readiness_and_metrics_follow_model_pauses_and_recovery() {
    let dir = std::env::temp_dir().join(format!("fusebox-ready-models-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        openai_compatibility: vec![
            CompatEntry {
                name: "pair".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                models: vec![
                    crate::config::ModelAlias { name: "demo-a".into(), alias: None },
                    crate::config::ModelAlias { name: "demo-b".into(), alias: None },
                ],
                ..Default::default()
            },
            CompatEntry { name: "empty".into(), base_url: "http://127.0.0.1:9/v1".into(), ..Default::default() },
        ],
        ..Default::default()
    };
    let app = App::new(cfg, dir.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    let pair = app.pool.all().into_iter().find(|a| a.group.as_deref() == Some("pair")).unwrap();
    let empty = app.pool.all().into_iter().find(|a| a.group.as_deref() == Some("empty")).unwrap();

    let gauge = |text: &str, id: &str| {
        let needle = format!("fusebox_account_ready{{account=\"{id}\",");
        text.lines().find(|l| l.starts_with(&needle)).unwrap().to_string()
    };

    let status = async || {
        client.get(format!("{}/v1/fusebox/status", proxy.url)).send().await.unwrap().json::<Value>().await.unwrap()
    };
    // Initially: `pair` is ready (serves two models), `empty` is not (serves no models).
    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 200);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["status"], "ready", "{body}");
    assert_eq!(body["accounts"], json!({"ready": 1, "total": 2}), "{body}");
    assert!(body.get("reason").is_none(), "200 readyz omits reason: {body}");
    let metrics = client.get(format!("{}/metrics", proxy.url)).send().await.unwrap().text().await.unwrap();
    assert!(gauge(&metrics, &pair.id).ends_with(" 1"), "{metrics}");
    assert!(gauge(&metrics, &empty.id).ends_with(" 0"), "{metrics}");

    // Pausing one model leaves the other routable: still ready.
    let until = chrono::Utc::now() + chrono::Duration::minutes(10);
    pair.rate_limit("demo-a", until, "429");
    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 200);
    let metrics = client.get(format!("{}/metrics", proxy.url)).send().await.unwrap().text().await.unwrap();
    assert!(gauge(&metrics, &pair.id).ends_with(" 1"), "{metrics}");

    // Pausing every model (without an account-wide "*" pause) flips `/readyz` to 503
    // with a short fixed reason containing no account/model identifiers, sets the
    // Prometheus gauge to 0, and keeps `/healthz` 200.
    pair.rate_limit("demo-b", until, "429");
    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    let text = ready.text().await.unwrap();
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["status"], "unavailable", "{body}");
    assert_eq!(body["accounts"], json!({"ready": 0, "total": 2}), "{body}");
    assert_eq!(body["usage"], "off", "{body}");
    assert_eq!(body["reason"], "no ready accounts", "{body}");
    assert_eq!(body["not_ready"], json!({"paused": 1, "no_models": 1}));
    assert_eq!(status().await["accounts"]["ready"], 0);
    for forbidden in [&pair.id, &pair.label, &empty.id, &empty.label, "demo-a", "demo-b"] {
        assert!(!text.contains(forbidden), "readyz must not leak {forbidden}: {text}");
    }
    let metrics = client.get(format!("{}/metrics", proxy.url)).send().await.unwrap().text().await.unwrap();
    assert!(gauge(&metrics, &pair.id).ends_with(" 0"), "{metrics}");
    assert!(gauge(&metrics, &empty.id).ends_with(" 0"), "{metrics}");
    let live = client.get(format!("{}/healthz", proxy.url)).send().await.unwrap();
    assert_eq!(live.status(), 200);
    assert_eq!(live.text().await.unwrap(), "ok");

    // Unpausing one model restores both `/readyz` and `/metrics`.
    pair.state.lock().cooldowns.remove("demo-a");
    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 200);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["status"], "ready", "{body}");
    assert_eq!(body["accounts"]["ready"], 1, "{body}");
    assert!(body.get("reason").is_none(), "{body}");
    assert_eq!(status().await["accounts"]["ready"], 1);
    let metrics = client.get(format!("{}/metrics", proxy.url)).send().await.unwrap().text().await.unwrap();
    assert!(gauge(&metrics, &pair.id).ends_with(" 1"), "{metrics}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn readiness_and_metrics_track_model_scoped_quota_and_antigravity_global_pause() {
    let dir = std::env::temp_dir().join(format!("fusebox-ready-quota-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let until = chrono::Utc::now() + chrono::Duration::minutes(15);

    // 1. Model-scoped quota window exhausting the only configured Claude model.
    let app = App::new(
        Config {
            auth_dir: dir.to_string_lossy().into(),
            claude_api_key: vec![KeyEntry {
                api_key: "claude-opus-only".into(),
                models: vec![crate::config::ModelAlias { name: "claude-opus-5-5".into(), alias: None }],
                ..Default::default()
            }],
            ..Default::default()
        },
        dir.join("config.yaml"),
    );
    let claude = app.pool.all().pop().unwrap();
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();

    assert_eq!(client.get(format!("{}/readyz", proxy.url)).send().await.unwrap().status(), 200);
    claude.state.lock().set_quota(
        vec![crate::quota::Window {
            name: "week".into(),
            used: 100.0,
            resets_at: Some(until),
            model: Some("opus".into()),
        }],
        None,
    );
    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["accounts"]["ready"], 0, "{body}");
    assert_eq!(body["reason"], "no ready accounts", "{body}");
    let status =
        client.get(format!("{}/v1/fusebox/status", proxy.url)).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(status["accounts"]["ready"], 0);
    assert_eq!(status["accounts"]["cooling"], 1);
    let metrics = client.get(format!("{}/metrics", proxy.url)).send().await.unwrap().text().await.unwrap();
    let line = metrics.lines().find(|l| l.starts_with("fusebox_account_ready{")).unwrap();
    assert!(line.ends_with(" 0"), "{line}");

    claude.state.lock().set_quota(
        vec![crate::quota::Window {
            name: "week".into(),
            used: 40.0,
            resets_at: Some(until),
            model: Some("opus".into()),
        }],
        None,
    );
    assert_eq!(client.get(format!("{}/readyz", proxy.url)).send().await.unwrap().status(), 200);

    // 2. Antigravity scoped Limit buckets and global TOS pause breaker.
    let ag_dir = std::env::temp_dir().join(format!("fusebox-ready-ag-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ag_dir).unwrap();
    std::fs::write(
        ag_dir.join("antigravity-a.json"),
        json!({"type":"antigravity","access_token":"tok","refresh_token":"ref","project_id":"p"}).to_string(),
    )
    .unwrap();
    let ag_app = App::new(
        Config { auth_dir: ag_dir.to_string_lossy().into(), ..Default::default() },
        ag_dir.join("config.yaml"),
    );
    let ag = ag_app.pool.get("file:antigravity-a.json").unwrap();
    *ag.discovered.write() = vec!["gemini-4-neon-high".into(), "claude-opus-5-5-high".into()];
    let ag_proxy = serve(crate::server::router(ag_app.clone())).await;

    let make_limit = |id: &str, prefix: &str| crate::quota::Limit {
        id: id.into(),
        name: format!("{id} · week"),
        scope: crate::quota::Scope::ModelFamilies(vec![prefix.into()]),
        used_percent: Some(100.0),
        used: None,
        limit: None,
        remaining: None,
        unit: None,
        unlimited: None,
        enabled: Some(true),
        resets_at: Some(until),
    };
    ag.state.lock().quota.limits.push(make_limit("antigravity:gemini", "gemini-"));
    assert_eq!(
        client.get(format!("{}/readyz", ag_proxy.url)).send().await.unwrap().status(),
        200,
        "claude-opus-5-5-high is still available"
    );
    ag.state.lock().quota.limits.push(make_limit("antigravity:3p", "claude-"));
    let ready = client.get(format!("{}/readyz", ag_proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    assert_eq!(ready.json::<Value>().await.unwrap()["reason"], "no ready accounts");

    // Clear limits, then arm the global Antigravity TOS pause breaker.
    ag.state.lock().quota.limits.clear();
    assert_eq!(client.get(format!("{}/readyz", ag_proxy.url)).send().await.unwrap().status(), 200);
    ag_app.arm_antigravity_tos_pause(3600);
    let ready = client.get(format!("{}/readyz", ag_proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["accounts"]["ready"], 0, "{body}");
    assert_eq!(body["reason"], "no ready accounts", "{body}");
    let metrics = client.get(format!("{}/metrics", ag_proxy.url)).send().await.unwrap().text().await.unwrap();
    let line = metrics.lines().find(|l| l.starts_with("fusebox_account_ready{")).unwrap();
    assert!(line.ends_with(" 0"), "{line}");
    assert_eq!(client.get(format!("{}/healthz", ag_proxy.url)).send().await.unwrap().status(), 200);

    *ag_app.antigravity_tos_pause_until.lock() = None;
    assert_eq!(client.get(format!("{}/readyz", ag_proxy.url)).send().await.unwrap().status(), 200);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&ag_dir);
}

#[tokio::test]
async fn readiness_reports_usage_database_failure_independently_of_liveness() {
    let dir = std::env::temp_dir().join(format!("fusebox-ready-db-{}", uuid::Uuid::new_v4()));
    let bad_db = dir.join("directory-not-a-db");
    std::fs::create_dir_all(&bad_db).unwrap();

    // 1. Startup usage DB open failure (directory where DB file goes, works as root too).
    let mut cfg = Config {
        auth_dir: dir.to_string_lossy().into(),
        codex_api_key: vec![KeyEntry { api_key: "codex-k".into(), ..Default::default() }],
        ..Default::default()
    };
    cfg.usage.enabled = true;
    cfg.usage.database = Some(bad_db.to_string_lossy().into_owned());
    let app = App::new(cfg, dir.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();

    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["status"], "unavailable", "{body}");
    assert_eq!(body["accounts"], json!({"ready": 1, "total": 1}), "{body}");
    assert_eq!(body["usage"], "error", "{body}");
    assert_eq!(body["reason"], "usage database unavailable", "{body}");
    assert_eq!(client.get(format!("{}/healthz", proxy.url)).send().await.unwrap().status(), 200);

    // When accounts also become unavailable, the reason reflects both conditions.
    let acct = app.pool.all().pop().unwrap();
    acct.state.lock().disabled = true;
    let ready = client.get(format!("{}/readyz", proxy.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["accounts"]["ready"], 0, "{body}");
    assert_eq!(body["usage"], "error", "{body}");
    assert_eq!(body["reason"], "no ready accounts and usage database unavailable", "{body}");
    assert_eq!(client.get(format!("{}/healthz", proxy.url)).send().await.unwrap().status(), 200);

    // 2. Runtime usage DB writer shutdown transitions `/readyz` from 200 to 503 while `/healthz` stays 200.
    let ok_db = dir.join("usage.sqlite3");
    let mut cfg2 = Config {
        auth_dir: dir.to_string_lossy().into(),
        codex_api_key: vec![KeyEntry { api_key: "codex-k".into(), ..Default::default() }],
        ..Default::default()
    };
    cfg2.usage.enabled = true;
    cfg2.usage.database = Some(ok_db.to_string_lossy().into_owned());
    let app2 = App::new(cfg2, dir.join("config.yaml"));
    let proxy2 = serve(crate::server::router(app2.clone())).await;

    let ready = client.get(format!("{}/readyz", proxy2.url)).send().await.unwrap();
    assert_eq!(ready.status(), 200);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["usage"], "healthy", "{body}");
    assert!(body.get("reason").is_none(), "{body}");

    app2.usage.as_ref().unwrap().shutdown().await.unwrap();
    let ready = client.get(format!("{}/readyz", proxy2.url)).send().await.unwrap();
    assert_eq!(ready.status(), 503);
    let body: Value = ready.json().await.unwrap();
    assert_eq!(body["status"], "unavailable", "{body}");
    assert_eq!(body["accounts"]["ready"], 1, "{body}");
    assert_eq!(body["usage"], "error", "{body}");
    assert_eq!(body["reason"], "usage database unavailable", "{body}");
    assert_eq!(client.get(format!("{}/healthz", proxy2.url)).send().await.unwrap().status(), 200);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_keys_auth_agrees_with_client_keys_open_across_modes() {
    let dir = std::env::temp_dir().join(format!("fusebox-client-keys-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let base = Config {
        host: "127.0.0.1".into(),
        auth_dir: dir.to_string_lossy().into(),
        codex_api_key: vec![KeyEntry { api_key: "codex-k".into(), ..Default::default() }],
        ..Default::default()
    };
    let app = App::new(base.clone(), dir.join("config.yaml"));
    let proxy = serve(crate::server::router(app.clone())).await;
    let client = reqwest::Client::new();
    let models = |key: Option<&str>| {
        let mut req = client.get(format!("{}/v1/models", proxy.url));
        if let Some(k) = key {
            req = req.bearer_auth(k);
        }
        req.send()
    };

    // 1. Empty (keyless local): open and valid without a key.
    assert!(crate::client_keys_open(&app.cfg()));
    assert_eq!(models(None).await.unwrap().status(), 200);

    // 2. Named-only: not open; requires the named key.
    let mut cfg = base.clone();
    cfg.named_clients = vec![NamedClient {
        id: "laptop".into(),
        label: "Laptop".into(),
        key: "fbx_laptop".into(),
        ..Default::default()
    }];
    assert!(!crate::client_keys_open(&cfg));
    app.set_config(cfg);
    assert_eq!(models(None).await.unwrap().status(), 401);
    assert_eq!(models(Some("fbx_laptop")).await.unwrap().status(), 200);

    // 3. Shared-only: not open; requires a shared key.
    let mut cfg = base.clone();
    cfg.api_keys = vec!["shared-key".into()];
    assert!(!crate::client_keys_open(&cfg));
    app.set_config(cfg);
    assert_eq!(models(None).await.unwrap().status(), 401);
    assert_eq!(models(Some("fbx_laptop")).await.unwrap().status(), 401);
    assert_eq!(models(Some("shared-key")).await.unwrap().status(), 200);

    // 4. Mixed: not open; accepts both named and shared keys.
    let mut cfg = base;
    cfg.api_keys = vec!["shared-key".into()];
    cfg.named_clients = vec![NamedClient {
        id: "laptop".into(),
        label: "Laptop".into(),
        key: "fbx_laptop".into(),
        ..Default::default()
    }];
    assert!(!crate::client_keys_open(&cfg));
    app.set_config(cfg);
    assert_eq!(models(None).await.unwrap().status(), 401);
    assert_eq!(models(Some("fbx_laptop")).await.unwrap().status(), 200);
    assert_eq!(models(Some("shared-key")).await.unwrap().status(), 200);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ending_a_pause_outlives_pending_http_and_stream_refusals() {
    for stream_error in [false, true] {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (entered, resume) = (started.clone(), release.clone());
        let provider = serve(axum::Router::new().route(
            "/responses",
            post(move || {
                let (entered, resume) = (entered.clone(), resume.clone());
                async move {
                    entered.notify_one();
                    resume.notified().await;
                    let error = json!({"code":"usage_limit_reached","message":"usage limit reached"});
                    if stream_error {
                        let event = json!({"type":"error","status":429,"error":error});
                        ([("content-type", "text/event-stream")], format!("data: {event}\n\n")).into_response()
                    } else {
                        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "300")], Json(json!({"error":error})))
                            .into_response()
                    }
                }
            }),
        ))
        .await;
        let s = setup(|cfg, _| {
            cfg.codex_api_key.truncate(1);
            cfg.codex_api_key[0].base_url = Some(provider.url.clone());
        })
        .await;
        let account = s.app.pool.all()[0].clone();
        let model = "gpt-6.1-sol";
        let reset = async {
            tokio::time::timeout(Duration::from_secs(5), started.notified()).await.unwrap();
            account.exhaust(model, chrono::Utc::now() + chrono::Duration::minutes(5), "spent");
            let url = format!("{}/api/accounts/{}/reset", s.proxy.url, account.id);
            reqwest::Client::new().post(url).send().await.unwrap().error_for_status().unwrap();
            release.notify_one();
        };
        let ((status, text), ()) = tokio::join!(ask(&s, "client", model, &[]), reset);
        assert_eq!(status, 429, "{text}");
        assert!(account.cooling_until(model).is_none());
        assert_eq!(s.app.stats.recent.lock().front().unwrap().status, 429);
        release.notify_one();
        assert_eq!(ask(&s, "client", model, &[]).await.0, 429);
        assert!(account.cooling_until(model).is_some());
    }
}
