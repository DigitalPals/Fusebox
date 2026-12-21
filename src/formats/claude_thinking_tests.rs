//! Keep valid thinking configuration across tool turns and unsupported disable requests,
//! and the translated request shape that Claude accepts.

use super::*;
use crate::config::{Config, KeyEntry};
use crate::state::App;
use axum::Json;
use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use parking_lot::Mutex;
use std::sync::Arc;

fn chat_request(effort: &str, tool_turn: bool) -> Value {
    let mut body = json!({
        "model":"claude-sonnet-5-5", "reasoning_effort":effort, "max_tokens":4096,
        "messages":[{"role":"user","content":"Read example.rs."}],
        "tools":[{"type":"function","function":{"name":"read_file","parameters":{
            "type":"object","properties":{"path":{"type":"string"}}
        }}}]
    });
    if tool_turn {
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","tool_calls":[{"id":"call_1","type":"function",
                "function":{"name":"read_file","arguments":"{\"path\":\"example.rs\"}"}}]}),
            json!({"role":"tool","tool_call_id":"call_1","content":"fn main() {}"}),
        ]);
    }
    body
}

#[test]
fn adaptive_tool_turns_preserve_thinking_effort_and_prefix() {
    for model in [
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-opus-5-5",
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
    ] {
        for effort in ["low", "medium", "high", "xhigh", "max"] {
            let fresh = build_request(&super::super::chat::parse_request(&chat_request(effort, false)).unwrap(), model);
            let replay = build_request(&super::super::chat::parse_request(&chat_request(effort, true)).unwrap(), model);
            assert_eq!(fresh["thinking"]["type"], "adaptive");
            assert_eq!(replay["thinking"], fresh["thinking"], "{model} {effort}");
            assert_eq!(replay["output_config"], fresh["output_config"], "{model} {effort}");
            assert_eq!(replay["messages"][0], fresh["messages"][0]);
            assert_eq!(replay["tools"], fresh["tools"]);
            assert_eq!(replay["messages"][1]["content"][0]["type"], "tool_use");
            assert_eq!(replay["messages"][2]["content"][0]["type"], "tool_result");
        }
    }
}

#[test]
fn explicit_none_uses_valid_thinking_and_preserves_structured_output() {
    for model in [
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-opus-5-5",
        "claude-fable-5-1",
        "claude-fable-5",
        "claude-mythos-5-1",
        "claude-fable-5-2",
        "claude-mythos-5-2",
        "claude-mythos-preview",
    ] {
        let mut body = chat_request("none", true);
        body["response_format"] = json!({"type":"json_schema","json_schema":{
            "name":"answer","schema":{"type":"object","properties":{"ok":{"type":"boolean"}}}
        }});
        let req = super::super::chat::parse_request(&body).unwrap();
        let out = build_request(&req, model);
        if model == "claude-sonnet-5-5" {
            assert_eq!(out["thinking"]["type"], "between_tools");
        } else {
            assert_eq!(out["thinking"]["type"], "adaptive", "{model}");
            assert_eq!(out["output_config"]["effort"], "low", "{model}");
        }
        assert_eq!(out["output_config"]["format"]["type"], "json_schema");
        assert_eq!(out["output_config"]["format"]["schema"], body["response_format"]["json_schema"]["schema"]);
    }
}

#[test]
fn legacy_models_keep_explicit_disabled_thinking() {
    let req = super::super::chat::parse_request(&chat_request("none", true)).unwrap();
    for model in [
        "claude-sonnet-5",
        "claude-opus-5-60",
        "claude-sonnet-5-60",
        "claude-opus-5",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
        "claude-sonnet-4-5",
        "claude-haiku-4-5",
    ] {
        let out = build_request(&req, model);
        assert_eq!(out["thinking"]["type"], "disabled", "{model}");
        assert!(out.get("output_config").is_none());
    }
}

#[test]
fn manual_thinking_still_requires_signed_tool_turns() {
    for model in ["claude-sonnet-4-5", "claude-haiku-4-5", "claude-opus-4-1"] {
        let mut req = super::super::chat::parse_request(&chat_request("high", true)).unwrap();
        assert_eq!(build_request(&req, model)["thinking"]["type"], "disabled");
        req.messages[1].parts.insert(
            0,
            Part::Reasoning { text: "Checking the file.".into(), sig: Some(Sig::Claude("signed-thinking".into())) },
        );
        let signed = build_request(&req, model);
        assert_eq!(signed["thinking"]["type"], "enabled");
        assert_eq!(signed["messages"][1]["content"][0]["signature"], "signed-thinking");
        req.messages[1].parts[0] = Part::RedactedReasoning("redacted-thinking".into());
        let redacted = build_request(&req, model);
        assert_eq!(redacted["thinking"]["type"], "enabled");
        assert_eq!(redacted["messages"][1]["content"][0]["data"], "redacted-thinking");
    }
}

#[test]
fn responses_replay_preserves_adaptive_thinking_and_signatures() {
    let body = json!({"reasoning":{"effort":"high"},"input":[
        {"role":"user","content":"Read example.rs."},
        {"type":"reasoning","summary":[{"type":"summary_text","text":"Checking the file."}],"encrypted_content":"cpx-claude:signed-thinking"},
        {"type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"example.rs\"}"},
        {"type":"function_call_output","call_id":"call_1","output":"fn main() {}"}
    ]});
    let req = super::super::responses::parse_request(&body).unwrap();
    let out = build_request(&req, "claude-opus-5-5");
    assert_eq!(out["thinking"]["type"], "adaptive");
    assert_eq!(out["output_config"]["effort"], "high");
    assert_eq!(out["messages"][1]["content"][0]["signature"], "signed-thinking");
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

struct Fixture {
    proxy: Server,
    _provider: Server,
    calls: Arc<Mutex<Vec<Value>>>,
    directory: std::path::PathBuf,
    app: Arc<App>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Fixture {
    async fn new() -> Self {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let captured = calls.clone();
        let provider = serve(axum::Router::new().route("/v1/messages", post(move |Json(body): Json<Value>| {
            let calls = captured.clone();
            async move {
                calls.lock().push(body.clone());
                let mode = body["thinking"]["type"].as_str();
                let sonnet = body["model"].as_str().unwrap().starts_with("claude-sonnet-5-5");
                if mode == Some("disabled") || mode == Some("enabled")
                    || mode == Some("between_tools") && (!sonnet || matches!(body["output_config"]["effort"].as_str(), Some("xhigh" | "max"))) {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"unsupported thinking configuration"}}))).into_response();
                }
                let message = json!({"id":"msg_mock","type":"message","role":"assistant","model":body["model"],
                    "content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":1}});
                if body["stream"] != true { return Json(message).into_response(); }
                let events = [
                    json!({"type":"message_start","message":{"id":"msg_mock","model":body["model"],"usage":{"input_tokens":3}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"OK"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
                    json!({"type":"message_stop"}),
                ];
                let data: String = events.iter().map(|v| format!("data: {v}\n\n")).collect();
                Response::builder().header(header::CONTENT_TYPE, "text/event-stream").body(Body::from(data)).unwrap()
            }
        }))).await;
        let directory = std::env::temp_dir().join(format!("fusebox-claude-thinking-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let cfg = Config {
            auth_dir: directory.to_string_lossy().into(),
            claude_api_key: vec![KeyEntry {
                api_key: "mock-only".into(),
                base_url: Some(provider.url.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let app = App::new(cfg, directory.join("config.yaml"));
        let proxy = serve(crate::server::router(app.clone())).await;
        Self { proxy, _provider: provider, calls, directory, app }
    }

    async fn request(&self, path: &str, body: Value) -> Value {
        let response = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap()
            .post(format!("{}{path}", self.proxy.url))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let reply: Value = response.json().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{reply}");
        self.calls.lock().last().unwrap().clone()
    }
}

#[tokio::test]
async fn claude_5_6_reaches_claude_by_name_and_keeps_the_requested_tool() {
    let fixture = Fixture::new().await;
    for family in ["opus", "sonnet"] {
        let mut body = chat_request("high", false);
        body.as_object_mut().unwrap().remove("reasoning_effort");
        body["model"] = format!("anthropic/claude-{family}-5.6").into();
        body["temperature"] = 0.2.into();
        body["tool_choice"] = json!({"type":"function","function":{"name":"read_file"}});
        body["tools"].as_array_mut().unwrap().push(json!({"type":"function","function":{"name":"write_file"}}));
        let out = fixture.request("/v1/chat/completions", body).await;
        assert_eq!(out["model"], format!("claude-{family}-5-6"));
        assert!(out.get("temperature").is_none());
        assert_eq!(out["tool_choice"]["type"], "auto");
        assert_eq!(out["tools"].as_array().unwrap().len(), 1);
        assert_eq!(out["tools"][0]["name"], "read_file");
    }
}

#[tokio::test]
async fn sonnet_5_6_replaces_between_tools_without_losing_output_settings() {
    let fixture = Fixture::new().await;
    for (model, mode, effort) in
        [("claude-sonnet-5-5", "between_tools", "high"), ("claude-sonnet-5-6", "adaptive", "low")]
    {
        let body = json!({"model":model, "max_tokens":4096,
            "thinking":{"type":"between_tools", "display":"summarized"},
            "output_config":{"effort":"high","format":{"type":"json_schema","schema":{"type":"object"}}},
            "messages":[{"role":"user","content":"Reply OK."}]});
        let out = fixture.request("/v1/messages", body.clone()).await;
        assert_eq!(out["thinking"], json!({"type":mode,"display":"summarized"}));
        assert_eq!(out["output_config"]["effort"], effort);
        assert_eq!(out["output_config"]["format"], body["output_config"]["format"]);
    }
}

#[tokio::test]
async fn http_tool_replays_keep_adaptive_thinking_and_effort() {
    let fixture = Fixture::new().await;
    for model in [
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-opus-5-6",
        "claude-opus-5-5",
        "claude-fable-5-1",
        "claude-fable-5-2",
    ] {
        for effort in ["high", "xhigh", "max"] {
            let mut body = chat_request(effort, true);
            body["model"] = model.into();
            let out = fixture.request("/v1/chat/completions", body).await;
            assert_eq!(out["thinking"]["type"], "adaptive");
            assert_eq!(out["output_config"]["effort"], effort);
            let body = json!({"model":model,"reasoning":{"effort":effort},"input":[
                {"role":"user","content":"Read example.rs."},
                {"type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"example.rs\"}"},
                {"type":"function_call_output","call_id":"call_1","output":"fn main() {}"}
            ]});
            let out = fixture.request("/v1/responses", body).await;
            assert_eq!(out["thinking"]["type"], "adaptive");
            assert_eq!(out["output_config"]["effort"], effort);
        }
    }
}

#[tokio::test]
async fn http_explicit_disable_and_native_suffix_use_supported_modes() {
    let fixture = Fixture::new().await;
    for model in [
        "claude-sonnet-5-6",
        "claude-sonnet-5-5",
        "claude-opus-5-6",
        "claude-opus-5-5",
        "claude-fable-5-1",
        "claude-fable-5-2",
    ] {
        for native in [false, true] {
            let mut body = if native {
                json!({"model":model,"max_tokens":64,"thinking":{"type":"disabled"},
                "output_config":{"effort":"max","format":{"type":"json_schema","schema":{"type":"object"}}},
                "messages":[{"role":"user","content":"Reply OK."}]})
            } else {
                chat_request("none", true)
            };
            body["model"] = model.into();
            let out = fixture.request(if native { "/v1/messages" } else { "/v1/chat/completions" }, body).await;
            if model == "claude-sonnet-5-5" {
                assert_eq!(out["thinking"]["type"], "between_tools");
                if native {
                    assert_eq!(out["output_config"]["effort"], "high");
                }
            } else {
                assert_eq!(out["thinking"]["type"], "adaptive");
                assert_eq!(out["output_config"]["effort"], "low");
            }
            if native {
                assert_eq!(out["output_config"]["format"]["schema"], json!({"type":"object"}));
            }
        }
        let out = fixture
            .request(
                "/v1/messages",
                json!({"model":format!("{model}(none)"),"max_tokens":64,
            "messages":[{"role":"user","content":"Reply OK."}]}),
            )
            .await;
        assert_ne!(out["thinking"]["type"], "disabled");
    }
}

#[tokio::test]
async fn http_prefill_is_dropped_only_from_translated_requests_that_reject_it() {
    let fixture = Fixture::new().await;
    let user = json!({"role":"user","content":[{"type":"text","text":"Name a colour."}]});
    let messages = json!([user, {"role":"assistant","content":[{"type":"text","text":"The colour is"}]}]);
    let native =
        fixture.request("/v1/messages", json!({"model":"claude-opus-5-5","max_tokens":64,"messages":messages})).await;
    assert_eq!(native["messages"], messages, "native requests keep the caller's messages");
    let chat = |model: &str| {
        json!({"model":model,"messages":[
            {"role":"user","content":"Name a colour."},{"role":"assistant","content":"The colour is"}]})
    };
    let translated = fixture.request("/v1/chat/completions", chat("claude-opus-5-5")).await;
    assert_eq!(translated["messages"], json!([user]));
    let haiku = fixture.request("/v1/chat/completions", chat("claude-haiku-4-5")).await;
    assert_eq!(haiku["messages"].as_array().unwrap().len(), 2, "Haiku 4.5 still accepts prefill");
    let logs = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let mut logs: Vec<_> = fixture.app.stats.recent.lock().iter().cloned().collect();
            if logs.len() >= 3 {
                logs.sort_by_key(|log| log.id);
                return logs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("request diagnostics were not recorded");
    let downgrades: Vec<_> = logs.iter().map(|log| log.control_downgrades.clone()).collect();
    assert_eq!(downgrades, [vec![], vec!["prefill_unsupported"], vec![]]);
}

#[tokio::test]
async fn http_long_mid_conversation_tool_names_are_shortened_and_restored() {
    let long = format!("mcp__{}__deliver_final_subagent_handback_report", "very_long_server_name".repeat(3));
    assert!(long.len() > 64);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let captured = calls.clone();
    let provider = serve(axum::Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let calls = captured.clone();
            async move {
                calls.lock().push(body.clone());
                let name = body["tools"].as_array().and_then(|t| t.last()).map(|t| t["name"].clone());
                let call = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":name,"arguments":"{}"});
                let events = [
                    json!({"type":"response.created","response":{"id":"resp_1","model":body["model"]}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":call}),
                    json!({"type":"response.output_item.done","output_index":0,"item":call}),
                    json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[call],
                        "usage":{"input_tokens":3,"output_tokens":1}}}),
                ];
                let data: String = events.iter().map(|v| format!("data: {v}\n\n")).collect();
                Response::builder().header(header::CONTENT_TYPE, "text/event-stream").body(Body::from(data)).unwrap()
            }
        }),
    ))
    .await;
    let directory = std::env::temp_dir().join(format!("fusebox-claude-tool-addition-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let cfg = Config {
        auth_dir: directory.to_string_lossy().into(),
        codex_api_key: vec![KeyEntry {
            api_key: "mock-only".into(),
            base_url: Some(format!("{}/v1", provider.url)),
            ..Default::default()
        }],
        ..Default::default()
    };
    let app = App::new(cfg, directory.join("config.yaml"));
    let proxy = serve(crate::server::router(app)).await;
    let body = json!({"model":"gpt-6.1-sol","max_tokens":64,
    "tools":[{"name":"Read","description":"Read a file","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}],
    "messages":[
        {"role":"user","content":"Hand back when done."},
        {"role":"system","content":[{"type":"tool_addition","tool":{"type":"tool_definition","definition":{
            "name":long,"description":"Long MCP handback tool","input_schema":{"type":"object","properties":{}}}}}]},
        {"role":"user","content":"Done."}
    ]});
    let response = reqwest::Client::new().post(format!("{}/v1/messages", proxy.url)).json(&body).send().await.unwrap();
    let status = response.status();
    let reply: Value = response.json().await.unwrap();
    let _ = std::fs::remove_dir_all(&directory);
    assert_eq!(status, StatusCode::OK, "{reply}");
    let sent = calls.lock().last().unwrap().clone();
    let names: Vec<_> = sent["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 2, "{sent}");
    assert_eq!(names[0], "Read");
    assert!(names[1].len() <= 64 && names[1] != long, "{}", names[1]);
    let tool_use = reply["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_use").unwrap();
    assert_eq!(tool_use["name"], long.as_str());
}
