//! OpenAI-style media endpoints on top of whatever accounts can make images
//! or video: `/v1/images/generations`, `/v1/images/edits`, `/v1/videos/*`,
//! plus `/v1/responses/compact`.
//!
//! Images: ChatGPT (Codex) accounts through the Responses `image_generation`
//! tool, OpenAI / xAI / compatible keys natively, Vertex Imagen via `predict`,
//! and Gemini image models (AI Studio, Vertex, Antigravity) via generateContent.

use std::sync::Arc;

use axum::http::HeaderMap;
use chrono::{Duration, Utc};
use futures::StreamExt;
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::accounts::{Account, Credential, Provider};
use crate::formats;
use crate::ir::{Format, Usage};
use crate::proxy::{Tracker, error_message};
use crate::sse::SseDecoder;
use crate::state::App;
use crate::upstream::{self, Target};

pub(crate) const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2";
pub(crate) const DEFAULT_VIDEO_MODEL: &str = "grok-imagine-video-1.5";
/// Codex runs the image tool from a small chat model.
const CODEX_IMAGE_HOST_MODEL: &str = "gpt-5.4-mini";

pub type Outcome = Result<Value, (u16, Value)>;

/// Internal media error carrying out-of-band request-fault classification so no synthetic
/// marker ever touches client-facing JSON (including shared `/v1/embeddings` callers).
struct MediaError {
    status: u16,
    body: Value,
    failure: MediaFailure,
}

#[derive(PartialEq)]
enum MediaFailure {
    Upstream,
    Request,
    UnreadableSuccess,
}

impl MediaError {
    fn rejected(status: u16, body: Value, request_fault: bool) -> Self {
        Self { status, body, failure: if request_fault { MediaFailure::Request } else { MediaFailure::Upstream } }
    }

    // A generation may have been billed even when we couldn't read or convert it.
    fn unreadable(reason: &str) -> Self {
        let (status, body) = fail(502, format!("{reason} (outcome unknown, request was not retried)"));
        Self { status, body, failure: MediaFailure::UnreadableSuccess }
    }

    fn into_pair(self) -> (u16, Value) {
        (self.status, self.body)
    }
}

impl From<(u16, Value)> for MediaError {
    fn from((status, body): (u16, Value)) -> Self {
        Self { status, body, failure: MediaFailure::Upstream }
    }
}

type MediaOutcome = Result<Value, MediaError>;

pub(crate) fn fail(status: u16, msg: impl Into<String>) -> (u16, Value) {
    (status, formats::error_body(Format::Chat, status, &msg.into()))
}

/// An image to edit, as a data URL or http(s) URL.
fn image_inputs(body: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["images", "image"] {
        match &body[key] {
            Value::String(s) => out.push(s.clone()),
            Value::Array(a) => {
                for it in a {
                    if let Some(s) = it.as_str().or_else(|| it["image_url"].as_str()).or_else(|| it["url"].as_str()) {
                        out.push(s.to_string());
                    }
                }
            }
            Value::Object(_) => {
                if let Some(s) = body[key]["image_url"].as_str().or_else(|| body[key]["url"].as_str()) {
                    out.push(s.to_string());
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_dimensions(size: &str) -> Option<(f64, f64)> {
    let (w, h) = size.trim().split_once(['x', 'X'])?;
    let (w, h): (f64, f64) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some((w, h))
}

fn aspect_ratio(size: &str) -> Option<&'static str> {
    let (w, h) = parse_dimensions(size)?;
    let r = w / h;
    [
        (1.0, "1:1"),
        (1.5, "3:2"),
        (2.0 / 3.0, "2:3"),
        (16.0 / 9.0, "16:9"),
        (9.0 / 16.0, "9:16"),
        (4.0 / 3.0, "4:3"),
        (0.75, "3:4"),
    ]
    .iter()
    .min_by(|a, b| (a.0 - r).abs().total_cmp(&(b.0 - r).abs()))
    .map(|(_, s)| *s)
}

fn is_official_xai_base(base: &str) -> bool {
    let Ok(url) = url::Url::parse(base.trim()) else { return false };
    if url.scheme() != "https" || !matches!(url.port(), None | Some(443)) {
        return false;
    }
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return false;
    };
    host == "api.x.ai"
        || host == "api.grok.com"
        || host == "cli-chat-proxy.grok.com"
        || host
            .strip_suffix(".api.x.ai")
            .is_some_and(|prefix| !prefix.is_empty() && !prefix.starts_with('.') && !prefix.ends_with('.'))
}

fn xai_aspect_ratio(size: &str) -> Option<&'static str> {
    let (w, h) = parse_dimensions(size)?;
    let r = w / h;
    [
        (1.0, "1:1"),
        (16.0 / 9.0, "16:9"),
        (9.0 / 16.0, "9:16"),
        (4.0 / 3.0, "4:3"),
        (3.0 / 4.0, "3:4"),
        (3.0 / 2.0, "3:2"),
        (2.0 / 3.0, "2:3"),
        (2.0, "2:1"),
        (0.5, "1:2"),
        (19.5 / 9.0, "19.5:9"),
        (9.0 / 19.5, "9:19.5"),
        (20.0 / 9.0, "20:9"),
        (9.0 / 20.0, "9:20"),
    ]
    .iter()
    .min_by(|a, b| (a.0 - r).abs().total_cmp(&(b.0 - r).abs()))
    .map(|(_, s)| *s)
}

fn xai_image_size_fields(size: &str) -> (Option<&'static str>, Option<&'static str>) {
    let lower = size.trim().to_ascii_lowercase();
    let ratio = match lower.as_str() {
        "1024x1024" | "2048x2048" | "1:1" | "square" => Some("1:1"),
        "1792x1024" | "1920x1080" | "16:9" | "landscape" => Some("16:9"),
        "1024x1792" | "1080x1920" | "9:16" | "portrait" => Some("9:16"),
        "1536x1024" | "3:2" => Some("3:2"),
        "1024x1536" | "2:3" => Some("2:3"),
        "4:3" => Some("4:3"),
        "3:4" => Some("3:4"),
        "9:20" => Some("9:20"),
        "20:9" => Some("20:9"),
        "2:1" => Some("2:1"),
        "1:2" => Some("1:2"),
        "19.5:9" => Some("19.5:9"),
        "9:19.5" => Some("9:19.5"),
        "auto" => Some("auto"),
        _ => xai_aspect_ratio(&lower),
    };
    let resolution = match lower.as_str() {
        "1k" => Some("1k"),
        "2k" | "1920x1080" | "1080x1920" => Some("2k"),
        _ => parse_dimensions(&lower).and_then(|(w, h)| (w.max(h) >= 1920.0).then_some("2k")),
    };
    (ratio, resolution)
}

fn normalize_xai_image_request(req: &mut Value) {
    let Some(o) = req.as_object_mut() else { return };
    let has_field =
        |key: &str| o.get(key).is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
    let has_aspect = has_field("aspect_ratio");
    let has_res = has_field("resolution");
    match o.get("size") {
        Some(Value::Null) => {
            o.remove("size");
        }
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                o.remove("size");
                return;
            }
            let (ratio, res) = xai_image_size_fields(trimmed);
            if ratio.is_some() || res.is_some() {
                if !has_aspect && let Some(r) = ratio {
                    o.insert("aspect_ratio".into(), r.into());
                }
                if !has_res && let Some(r) = res {
                    o.insert("resolution".into(), r.into());
                }
                o.remove("size");
            }
        }
        _ => {}
    }
}

fn prepare_openai_image_request(provider: Provider, base: &str, model: &str, body: &Value) -> Value {
    let mut req = body.clone();
    req["model"] = model.into();
    if let Some(o) = req.as_object_mut() {
        o.remove("stream");
    }
    if provider == Provider::Xai && is_official_xai_base(base) {
        normalize_xai_image_request(&mut req);
    }
    req
}

fn images_response(results: Vec<(String, String)>, body: &Value, extra: Value) -> Value {
    let as_url = body["response_format"] == "url";
    let data: Vec<Value> =
        results
            .into_iter()
            .map(|(mime, b64)| {
                if as_url { json!({ "url": format!("data:{mime};base64,{b64}") }) } else { json!({ "b64_json": b64 }) }
            })
            .collect();
    let mut out = json!({ "created": Utc::now().timestamp(), "data": data });
    if let (Some(o), Value::Object(e)) = (out.as_object_mut(), extra) {
        o.extend(e);
    }
    out
}

fn creds(acct: &Account) -> (String, bool) {
    match &*acct.cred.read() {
        Credential::OAuth(o) => (o.access_token.clone(), true),
        Credential::ApiKey { key, .. } => (key.clone(), false),
    }
}

/// Base URL + auth headers for an OpenAI-shaped upstream, borrowed from the chat request builder.
pub(crate) fn openai_base(
    app: &App,
    acct: &Account,
    headers: &HeaderMap,
    model: &str,
    body: &Value,
) -> (String, Vec<(String, String)>) {
    let cfg = app.cfg();
    let conversation = crate::affinity::session_identity(headers, body);
    let session = app.sessions.provider_session(
        conversation.as_ref().map(|s| s.key.as_str()),
        acct,
        cfg.provider_session_idle_seconds,
    );
    let t = Target {
        acct,
        cfg: &cfg,
        client_headers: headers,
        model,
        wire: if acct.provider == Provider::Compat { Format::Chat } else { Format::Responses },
        passthrough: true,
        stream: false,
        count_tokens: false,
        cache_key: None,
        provider_session: Some(&session),
        cache_defaults: true,
        siwc: None,
    };
    let mut seed = json!({});
    if let Some(tier) = body["service_tier"].as_str() {
        seed["service_tier"] = tier.into();
    }
    let p = upstream::prepare(&t, seed);
    let base = p.url.trim_end_matches("/chat/completions").trim_end_matches("/responses").to_string();
    let headers = p.headers.into_iter().filter(|(k, _)| k != "accept" && k != "x-grok-conv-id").collect();
    (base, headers)
}

pub(crate) async fn send(
    app: &App,
    acct: &Account,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
) -> Result<reqwest::Response, (u16, Value)> {
    send_checked(app, acct, url, headers, body).await.map_err(MediaError::into_pair)
}

// The media operation chooses its URL inside the provider-specific code.
// Keep the observed target local to that operation, including on failure.
// Embedding callers of send_checked record their own per-account route.
tokio::task_local! {
    static MEDIA_TARGET: std::cell::Cell<Option<(&'static str, &'static str)>>;
}

fn media_target(url: &str, transport: &'static str) {
    let _ =
        MEDIA_TARGET.try_with(|target| target.set(Some((crate::state::RoutingAttempt::destination(url), transport))));
}

async fn send_checked(
    app: &App,
    acct: &Account,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
) -> Result<reqwest::Response, MediaError> {
    media_target(url, "http");
    let mut rb = app.http.for_account(acct).post(url);
    for (k, v) in headers {
        rb = rb.header(k.as_str(), v.as_str());
    }
    let epoch = acct.attempt_epoch();
    let resp = rb
        .json(body)
        .send()
        .await
        .map_err(|e| MediaError::from(fail(502, format!("upstream connection failed: {e}"))))?;
    let stream =
        resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|t| t.contains("event-stream"));
    media_target(resp.url().as_str(), if stream { "sse" } else { "http" });
    crate::quota::observe(acct, resp.headers(), epoch.quota);
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let response_headers = resp.headers().clone();
        let text = crate::proxy::read_bounded_error_body(resp).await.unwrap_or_default();
        if crate::proxy::ambiguous_upstream_status(status) {
            let (_, body) = crate::proxy::ambiguous_upstream_error(Format::Chat, status, &text, true);
            return Err(MediaError { status, body, failure: MediaFailure::Upstream });
        }
        let cf_1010 = crate::proxy::cloudflare_signature_block(status, &text);
        let request_fault = cf_1010 || crate::proxy::request_scoped_status(acct.provider, status);
        if !request_fault
            && crate::proxy::names_a_limit(status)
            && crate::proxy::quota_exhausted(acct, body["model"].as_str().unwrap_or_default(), status, &text)
        {
            crate::proxy::mark_quota_exhausted(
                acct,
                epoch,
                body["model"].as_str().unwrap_or_default(),
                &response_headers,
                &text,
            );
        }
        let mut error = serde_json::from_str::<Value>(&text)
            .ok()
            .filter(|v| v["error"].is_object())
            .unwrap_or_else(|| formats::error_body(Format::Chat, status, &error_message(&text)));
        if cf_1010 && let Some(err) = error.get_mut("error").and_then(Value::as_object_mut) {
            err.insert("code".into(), "unauthorized_client".into());
        }
        return Err(MediaError::rejected(status, error, request_fault));
    }
    Ok(resp)
}

pub(crate) async fn read_json(resp: reqwest::Response) -> Outcome {
    read_json_checked(resp).await.map_err(MediaError::into_pair)
}

async fn read_json_checked(resp: reqwest::Response) -> MediaOutcome {
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        let text = crate::proxy::read_bounded_error_body(resp).await.unwrap_or_default();
        if status < 400 {
            return Err(MediaError::from(fail(502, format!("upstream returned unexpected HTTP {status}"))));
        }
        if crate::proxy::ambiguous_upstream_status(status) {
            let (_, body) = crate::proxy::ambiguous_upstream_error(Format::Chat, status, &text, true);
            return Err(MediaError { status, body, failure: MediaFailure::Upstream });
        }
        let cf_1010 = crate::proxy::cloudflare_signature_block(status, &text);
        let request_fault = cf_1010 || status == 405;
        let mut error = formats::error_body(Format::Chat, status, &error_message(&text));
        if cf_1010 && let Some(err) = error.get_mut("error").and_then(Value::as_object_mut) {
            err.insert("code".into(), "unauthorized_client".into());
        }
        return Err(MediaError::rejected(status, error, request_fault));
    }
    let bytes = resp.bytes().await.map_err(|_| MediaError::unreadable("upstream response read failed"))?;
    serde_json::from_slice(&bytes).map_err(|_| MediaError::unreadable("upstream returned invalid JSON"))
}

// ---------------------------------------------------------------------- images

async fn codex_image(app: &App, acct: &Account, headers: &HeaderMap, body: &Value, edit: bool) -> MediaOutcome {
    let mut tool = json!({
        "type": "image_generation",
        "action": if edit { "edit" } else { "generate" },
        "model": body["model"].as_str().unwrap_or(DEFAULT_IMAGE_MODEL),
    });
    for k in ["size", "quality", "background", "output_format", "moderation", "input_fidelity"] {
        if let Some(v) = body[k].as_str().filter(|v| !v.is_empty()) {
            tool[k] = v.into();
        }
    }
    for k in ["output_compression", "partial_images"] {
        if body[k].is_number() {
            tool[k] = body[k].clone();
        }
    }
    if let Some(mask) = body["mask"]["image_url"].as_str().or(body["mask"].as_str()) {
        tool["input_image_mask"] = json!({ "image_url": mask });
    }
    let mut content = vec![json!({ "type": "input_text", "text": body["prompt"].as_str().unwrap_or_default() })];
    for img in image_inputs(body) {
        content.push(json!({ "type": "input_image", "image_url": img }));
    }
    let req = json!({
        "model": CODEX_IMAGE_HOST_MODEL, "instructions": "", "stream": true, "store": false,
        "reasoning": { "effort": "medium", "summary": "auto" }, "parallel_tool_calls": true,
        "include": ["reasoning.encrypted_content"],
        "tool_choice": { "type": "image_generation" }, "tools": [tool],
        "input": [{ "type": "message", "role": "user", "content": content }],
    });
    let cfg = app.cfg();
    let conversation = crate::affinity::session_identity(headers, body);
    let session = app.sessions.provider_session(
        conversation.as_ref().map(|s| s.key.as_str()),
        acct,
        cfg.provider_session_idle_seconds,
    );
    let target = Target {
        acct,
        cfg: &cfg,
        client_headers: headers,
        model: CODEX_IMAGE_HOST_MODEL,
        wire: Format::Responses,
        passthrough: true,
        stream: true,
        count_tokens: false,
        cache_key: None,
        provider_session: Some(&session),
        cache_defaults: true,
        siwc: None,
    };
    let prepared = upstream::prepare(&target, req);
    let resp = send_checked(app, acct, &prepared.url, &prepared.headers, &prepared.body).await?;
    if !resp.status().is_success() {
        return read_json_checked(resp).await;
    }
    let mut stream = resp.bytes_stream();
    // Generated images arrive base64-encoded inside a single event.
    let mut dec = SseDecoder::with_limit(app.cfg().stream_limits.media_event_bytes);
    let mut images: Vec<(String, String)> = Vec::new();
    let mut meta = json!({});
    let mut usage = Value::Null;
    let mut handle = |event: Option<&str>, data: &str, images: &mut Vec<(String, String)>| -> Option<MediaError> {
        let v: Value = serde_json::from_str(data).ok()?;
        let kind = v["type"].as_str().or(event)?;
        match kind {
            "response.output_item.done" if v["item"]["type"] == "image_generation_call" => {
                let it = &v["item"];
                if let Some(r) = it["result"].as_str().filter(|r| !r.is_empty()) {
                    let fmt = it["output_format"].as_str().unwrap_or("png");
                    images.push((format!("image/{fmt}"), r.to_string()));
                    for k in ["background", "output_format", "quality", "size"] {
                        if it[k].is_string() {
                            meta[k] = it[k].clone();
                        }
                    }
                    if let Some(p) = it["revised_prompt"].as_str() {
                        meta["revised_prompt"] = p.into();
                    }
                }
            }
            "response.completed" => usage = v["response"]["tool_usage"]["image_gen"].clone(),
            "response.failed" | "error" | "response.done"
                if kind != "response.done" || v["response"]["status"].as_str() == Some("failed") =>
            {
                let env = if v["response"].is_object() { &v["response"] } else { &v };
                let (status, msg) = match crate::formats::responses::parse_error_event(env, "image generation failed") {
                    crate::ir::Event::Error { status, message } => (if status == 500 { 502 } else { status }, message),
                    _ => (502, "image generation failed".into()),
                };
                if crate::proxy::ambiguous_upstream_status(status) {
                    let msg = crate::proxy::ambiguous_upstream_message(status, &msg);
                    return Some(MediaError {
                        status,
                        body: formats::error_body(Format::Chat, status, &msg),
                        failure: MediaFailure::Upstream,
                    });
                }
                if !images.is_empty() {
                    return Some(MediaError::unreadable("upstream failed after generating an image"));
                }
                let cf_1010 = crate::proxy::cloudflare_signature_block(status, &msg);
                let mut body = formats::error_body(Format::Chat, status, &msg);
                if cf_1010 && let Some(err) = body.get_mut("error").and_then(Value::as_object_mut) {
                    err.insert("code".into(), "unauthorized_client".into());
                }
                return Some(MediaError::rejected(status, body, status == 400 || cf_1010));
            }
            _ => {}
        }
        None
    };
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| MediaError::unreadable("upstream image stream read failed"))?;
        for ev in dec.push(&chunk) {
            if let Some(err) = handle(ev.event.as_deref(), &ev.data, &mut images) {
                return Err(err);
            }
        }
        if dec.failed() {
            return Err(MediaError::unreadable(crate::sse::LIMIT_ERROR));
        }
    }
    for ev in dec.finish() {
        if let Some(err) = handle(ev.event.as_deref(), &ev.data, &mut images) {
            return Err(err);
        }
    }
    if dec.failed() {
        return Err(MediaError::unreadable(crate::sse::LIMIT_ERROR));
    }
    if images.is_empty() {
        return Err(MediaError::unreadable("the upstream did not return an image"));
    }
    let revised = meta.as_object_mut().and_then(|m| m.remove("revised_prompt"));
    let mut out = images_response(images, body, meta);
    if let Some(p) = revised
        && let Some(d) = out["data"].as_array_mut()
    {
        d.iter_mut().for_each(|x| x["revised_prompt"] = p.clone());
    }
    if usage.is_object() {
        out["usage"] = usage;
    }
    Ok(out)
}

async fn imagen(app: &App, acct: &Account, headers: &HeaderMap, model: &str, body: &Value) -> MediaOutcome {
    let cfg = app.cfg();
    let t = Target {
        acct,
        cfg: &cfg,
        client_headers: headers,
        model,
        wire: Format::Gemini,
        passthrough: true,
        stream: false,
        count_tokens: false,
        cache_key: None,
        provider_session: None,
        cache_defaults: true,
        siwc: None,
    };
    let p = upstream::prepare(&t, json!({}));
    let url = p.url.replace(":generateContent", ":predict");
    let mut params = json!({ "sampleCount": body["n"].as_u64().unwrap_or(1).clamp(1, 4) });
    if let Some(r) = body["size"].as_str().and_then(aspect_ratio) {
        params["aspectRatio"] = r.into();
    }
    if let Some(n) = body["negative_prompt"].as_str() {
        params["negativePrompt"] = n.into();
    }
    let req = json!({ "instances": [{ "prompt": body["prompt"].as_str().unwrap_or_default() }], "parameters": params });
    let v = read_json_checked(send_checked(app, acct, &url, &p.headers, &req).await?).await?;
    let images: Vec<(String, String)> = v["predictions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let data = p["bytesBase64Encoded"].as_str()?;
            Some((p["mimeType"].as_str().unwrap_or("image/png").to_string(), data.to_string()))
        })
        .collect();
    if images.is_empty() {
        return Err(MediaError::unreadable("Imagen returned no images (the prompt may have been filtered)"));
    }
    Ok(images_response(images, body, json!({})))
}

fn build_gemini_image_request(model: &str, body: &Value, reasoning: Option<&crate::ir::Reasoning>) -> Value {
    let mut parts = vec![json!({ "text": body["prompt"].as_str().unwrap_or_default() })];
    for img in image_inputs(body) {
        match crate::ir::Image::from_url(&img) {
            crate::ir::Image::Base64 { mime, data } => {
                parts.push(json!({ "inlineData": { "mimeType": mime, "data": data } }))
            }
            crate::ir::Image::Url(u) => parts.push(json!({ "fileData": { "mimeType": "image/*", "fileUri": u } })),
        }
    }
    let mut gc = json!({ "responseModalities": ["TEXT", "IMAGE"], "candidateCount": 1 });
    if let Some(r) = body["size"].as_str().and_then(aspect_ratio) {
        gc["imageConfig"] = json!({ "aspectRatio": r });
    }
    if let Some(r) = reasoning
        && crate::formats::gemini::is_nano_banana_3(model)
    {
        let mut tc = crate::formats::gemini::thinking_config(Some(r), model);
        if let Some(obj) = tc.as_object_mut() {
            obj.remove("includeThoughts");
        }
        gc["thinkingConfig"] = tc;
    }
    json!({ "contents": [{ "role": "user", "parts": parts }], "generationConfig": gc })
}

fn extract_gemini_images(v: &Value) -> Vec<(String, String)> {
    let mut images = Vec::new();
    for part in v["candidates"][0]["content"]["parts"].as_array().into_iter().flatten() {
        if part["thought"].as_bool() == Some(true) {
            continue;
        }
        let inline = part.get("inlineData").or_else(|| part.get("inline_data"));
        if let Some(d) = inline.and_then(|i| i["data"].as_str()).filter(|d| !d.is_empty()) {
            let mime = inline
                .and_then(|i| i["mimeType"].as_str().or_else(|| i["mime_type"].as_str()))
                .filter(|s| !s.is_empty())
                .unwrap_or("image/png");
            images.push((mime.to_string(), d.to_string()));
        }
    }
    images
}

async fn gemini_image(
    app: &App,
    acct: &Account,
    headers: &HeaderMap,
    model: &str,
    body: &Value,
    reasoning: Option<&crate::ir::Reasoning>,
) -> MediaOutcome {
    let req = build_gemini_image_request(model, body, reasoning);
    let cfg = app.cfg();
    let t = Target {
        acct,
        cfg: &cfg,
        client_headers: headers,
        model,
        wire: Format::Gemini,
        passthrough: true,
        stream: false,
        count_tokens: false,
        cache_key: None,
        provider_session: None,
        cache_defaults: true,
        siwc: None,
    };
    let n = body["n"].as_u64().unwrap_or(1).clamp(1, 4);
    let mut images = Vec::new();
    for _ in 0..n {
        let p = upstream::prepare(&t, req.clone());
        let v = crate::antigravity::unwrap(
            read_json_checked(send_checked(app, acct, &p.url, &p.headers, &p.body).await?).await?,
        );
        images.extend(extract_gemini_images(&v));
    }
    if images.is_empty() {
        return Err(MediaError::unreadable("the model answered without an image"));
    }
    Ok(images_response(images, body, json!({})))
}

async fn image_once(
    app: &App,
    acct: &Account,
    headers: &HeaderMap,
    model: &str,
    body: &Value,
    edit: bool,
    reasoning: Option<&crate::ir::Reasoning>,
) -> MediaOutcome {
    let (_, oauth) = creds(acct);
    match acct.provider {
        Provider::Codex if oauth => codex_image(app, acct, headers, body, edit).await,
        Provider::Codex | Provider::Xai | Provider::Compat => {
            let (base, h) = openai_base(app, acct, headers, model, body);
            let req = prepare_openai_image_request(acct.provider, &base, model, body);
            let path = if edit { "images/edits" } else { "images/generations" };
            read_json_checked(send_checked(app, acct, &format!("{base}/{path}"), &h, &req).await?).await
        }
        Provider::Vertex if model.starts_with("imagen-") => imagen(app, acct, headers, model, body).await,
        Provider::Gemini | Provider::Vertex | Provider::Antigravity => {
            gemini_image(app, acct, headers, model, body, reasoning).await
        }
        p => Err(MediaError::from(fail(400, format!("{} accounts can't generate images", p.as_str())))),
    }
}

/// Shares coding-session assignments with generation and compaction calls.
async fn with_accounts<F, Fut>(
    app: &Arc<App>,
    model: &str,
    kind: &'static str,
    session: Option<crate::affinity::SessionIdentity>,
    client_headers: &HeaderMap,
    mut op: F,
) -> Outcome
where
    F: FnMut(Arc<Account>, String) -> Fut,
    Fut: std::future::Future<Output = MediaOutcome>,
{
    let cfg = app.cfg();
    let residency = upstream::residency_requirement(client_headers).map_err(|message| fail(400, message))?;
    let residency_excluded: Vec<_> = if residency.is_some() {
        app.pool
            .all()
            .into_iter()
            .filter(|a| a.provider != Provider::Codex || !a.is_oauth())
            .map(|a| a.id.clone())
            .collect()
    } else {
        Vec::new()
    };
    let session_key = session.as_ref().map(|s| s.key.as_str());
    let _lease = session_key.map(|s| app.sessions.hold(s, cfg.session_affinity_idle_seconds));
    let (only, model) = app.pool.route(model);
    let model = app.pool.canonical(&model, only.as_ref());
    // Images and compaction have no route on a Sign in with ChatGPT grant, and a caller other
    // than a Codex client never goes on such an account's outer sign-in either: it doesn't
    // get these accounts. A native Codex client keeps the outer sign-in, as for chat.
    let siwc_excluded: Vec<Arc<Account>> = if crate::clients::is_codex(client_headers) {
        Vec::new()
    } else {
        app.pool.all().into_iter().filter(|a| crate::siwc::account_enabled(a)).collect()
    };
    let siwc_served = siwc_excluded.iter().any(|a| app.pool.resolve_account(a, &model, only.as_ref()).is_some());
    let residency_excluded: Vec<String> =
        residency_excluded.into_iter().chain(siwc_excluded.iter().map(|a| a.id.clone())).collect();
    let mut tracker = Tracker::new(app, Format::Chat, false, kind, &model);
    tracker.client_app(client_headers);
    tracker.session(session_key, session.as_ref().map(|s| s.source), &cfg);
    let mut tried: Vec<String> = Vec::new();
    let mut last: Option<(u16, Value)> = None;
    while tried.len() < cfg.request_retry.max(1) as usize {
        let excluded: Vec<_> = tried.iter().chain(&residency_excluded).cloned().collect();
        let selected =
            match app.sessions.pick_with_reason(&app.pool, &cfg, &model, session_key, &excluded, only.as_ref()) {
                Ok(pair) => pair,
                Err((mut status, mut msg)) => {
                    if residency.is_some() && status == 404 {
                        status = 400;
                        msg = "Requested Codex residency requires an available Codex subscription route".into();
                    } else if siwc_served && status == 404 {
                        status = 400;
                        msg = format!(
                            "{kind} has no route on Sign in with ChatGPT, which every account that serves \
                             `{model}` uses for this client; use a Codex client, or an account without it"
                        );
                    }
                    let (s, b) = last.unwrap_or_else(|| fail(status, msg));
                    tracker.finish(s, &Usage::default(), Some(error_message(&b.to_string())));
                    return Err((s, b));
                }
            };
        tracker.selected(&selected);
        app.sessions.persist_selection(&selected).await;
        let (acct, upstream_model) = (selected.account, selected.model);
        tried.push(acct.id.clone());
        if let Err(e) = crate::oauth::ensure_ready(app, &acct).await {
            tracker.attempt_result(401, Some("credential_refresh"));
            last = Some(fail(401, format!("token refresh failed: {e}")));
            continue;
        }
        let token_before = match &*acct.cred.read() {
            Credential::OAuth(o) => Some(o.access_token.clone()),
            _ => None,
        };
        tracker.epoch = acct.attempt_epoch();
        let (result, target) = MEDIA_TARGET
            .scope(std::cell::Cell::new(None), async {
                let result = op(acct.clone(), upstream_model.clone()).await;
                (result, MEDIA_TARGET.with(std::cell::Cell::get))
            })
            .await;
        if let Some((destination, transport)) = target {
            tracker.upstream(destination, transport);
        }
        match result {
            Ok(v) => {
                tracker.observe_wire(&v);
                acct.record_ok_for(tracker.epoch, &model);
                let usage = Usage {
                    input: v["usage"]["input_tokens"].as_u64().unwrap_or(0),
                    output: v["usage"]["output_tokens"].as_u64().unwrap_or(0),
                    ..Default::default()
                };
                tracker.finish(200, &usage, None);
                return Ok(v);
            }
            Err(MediaError { status, body, failure }) => {
                tracker.attempt_result(status, None);
                tracker.observe_wire(&body);
                if let Some(c) = tracker.usage_tap() {
                    c.headers(&HeaderMap::new(), status);
                }
                let msg = error_message(&body.to_string());
                if failure == MediaFailure::UnreadableSuccess || crate::proxy::ambiguous_upstream_status(status) {
                    let failure =
                        crate::diagnostics::Failure::classified(if failure == MediaFailure::UnreadableSuccess {
                            crate::diagnostics::UPSTREAM_RESULT_UNKNOWN
                        } else {
                            crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME
                        });
                    tracker.diagnostic_failure(failure.clone());
                    tracing::warn!(
                        request_id = tracker.request_id(),
                        account = ?crate::diagnostics::fingerprint(Some(&acct.id)),
                        status,
                        failure_kind = failure.kind,
                        kind,
                        "upstream outcome unknown, answering without a retry"
                    );
                    acct.attempt_error(tracker.epoch, format!("{status}: {msg}"), None);
                    tracker.finish(status, &Usage::default(), Some(msg));
                    return Err((status, body));
                }
                if failure == MediaFailure::Request || crate::proxy::request_scoped_status(acct.provider, status) {
                    tracker.not_the_accounts_failure();
                    tracker.finish(status, &Usage::default(), Some(msg));
                    return Err((status, body));
                }
                if crate::proxy::quota_exhausted(&acct, &model, status, &body.to_string()) {
                    if crate::proxy::names_a_limit(status) {
                        crate::proxy::mark_quota_exhausted(
                            &acct,
                            tracker.epoch,
                            &model,
                            &reqwest::header::HeaderMap::new(),
                            &body.to_string(),
                        );
                    }
                    last = Some((status, body));
                    continue;
                }
                let google_hold = (status == 403 && acct.provider == Provider::Antigravity)
                    .then(|| crate::antigravity::hold_of(&body.to_string()))
                    .flatten();
                match status {
                    429 => acct.rate_limit_for(
                        tracker.epoch,
                        &model,
                        Utc::now() + Duration::seconds(60),
                        &format!("429: {msg}"),
                    ),
                    // As for chat: Google holds the account out, or doesn't offer it this model.
                    403 if google_hold.is_some() => {
                        acct.hold_for_google(google_hold.expect("checked"));
                        app.broadcast("accounts", Value::Null);
                    }
                    404 if acct.provider == Provider::Antigravity => {
                        app.models.forget(&acct, &upstream_model);
                        acct.not_offered(
                            tracker.epoch,
                            &upstream_model,
                            Utc::now() + Duration::hours(6),
                            &format!("{status}: {msg} (Google does not offer {upstream_model} to this account)"),
                        );
                        app.broadcast("accounts", Value::Null);
                    }
                    401 | 403 => {
                        acct.handle_auth_failure(
                            status,
                            token_before.as_deref(),
                            Utc::now() + Duration::minutes(10),
                            &format!("{status}: {msg}"),
                            false,
                        );
                    }
                    // Ambiguous upstream timeouts (504/524) were already answered above.
                    400 | 404 | 413 | 422 => {
                        tracker.finish(status, &Usage::default(), Some(msg));
                        return Err((status, body));
                    }
                    _ => acct.attempt_error(tracker.epoch, format!("{status}: {msg}"), None),
                }
                last = Some((status, body));
            }
        }
    }
    let (s, b) = last.unwrap_or_else(|| fail(404, format!("no available account serves model `{model}`")));
    tracker.finish(s, &Usage::default(), Some(error_message(&b.to_string())));
    Err((s, b))
}

pub async fn images(app: Arc<App>, headers: HeaderMap, body: Value, edit: bool) -> Outcome {
    if body["prompt"].as_str().is_none_or(|p| p.trim().is_empty()) {
        return Err(fail(400, "`prompt` is required"));
    }
    if edit && image_inputs(&body).is_empty() {
        return Err(fail(400, "an `image` to edit is required"));
    }
    let raw_model = body["model"].as_str().filter(|m| !m.is_empty()).unwrap_or(DEFAULT_IMAGE_MODEL);
    let (model, reasoning) = crate::ir::split_model_suffix(raw_model);
    let app2 = app.clone();
    let session = crate::affinity::session_identity(&headers, &body);
    let client_headers = headers.clone();
    with_accounts(&app, &model, "images", session, &client_headers, move |acct, upstream_model| {
        let (app, headers, body, reasoning) = (app2.clone(), headers.clone(), body.clone(), reasoning.clone());
        async move { image_once(&app, &acct, &headers, &upstream_model, &body, edit, reasoning.as_ref()).await }
    })
    .await
}

/// Turns a multipart image edit into the JSON shape (`images` as data URLs).
pub async fn multipart_to_json(mut form: axum::extract::Multipart) -> Result<Value, String> {
    use base64::Engine;
    let mut body = json!({});
    let mut images = Vec::new();
    while let Some(field) = form.next_field().await.map_err(|e| e.to_string())? {
        let name = field.name().unwrap_or_default().trim_end_matches("[]").to_string();
        let mime = field.content_type().map(String::from);
        let bytes = field.bytes().await.map_err(|e| e.to_string())?;
        match name.as_str() {
            "image" | "mask" => {
                let mime = mime.filter(|m| m.starts_with("image/")).unwrap_or_else(|| "image/png".into());
                let url = format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes));
                if name == "mask" {
                    body["mask"] = json!({ "image_url": url });
                } else {
                    images.push(json!({ "image_url": url }));
                }
            }
            _ => {
                let text = String::from_utf8_lossy(&bytes).to_string();
                body[name.as_str()] = match text.parse::<i64>() {
                    Ok(n) if name == "n" || name.ends_with("compression") || name == "partial_images" => n.into(),
                    _ => text.into(),
                };
            }
        }
    }
    body["images"] = images.into();
    Ok(body)
}

// ---------------------------------------------------------------------- videos

/// Remembers which account created a video so status polls reach it.
static VIDEOS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

pub async fn video_create(app: Arc<App>, headers: HeaderMap, body: Value, kind: &str) -> Outcome {
    let model = body["model"].as_str().filter(|m| !m.is_empty()).unwrap_or(DEFAULT_VIDEO_MODEL).to_string();
    let app2 = app.clone();
    let kind = kind.to_string();
    let session = crate::affinity::session_identity(&headers, &body);
    let client_headers = headers.clone();
    with_accounts(&app, &model, "video", session, &client_headers, move |acct, upstream_model| {
        let (app, headers, body, kind) = (app2.clone(), headers.clone(), body.clone(), kind.clone());
        async move {
            if acct.provider != Provider::Xai {
                return Err(MediaError::from(fail(400, "video generation needs an xAI account")));
            }
            let (base, mut h) = openai_base(&app, &acct, &headers, &upstream_model, &body);
            if let Some(k) = headers.get("x-idempotency-key").and_then(|v| v.to_str().ok()) {
                h.push(("x-idempotency-key".into(), k.to_string()));
            }
            let mut req = body;
            req["model"] = upstream_model.into();
            let v =
                read_json_checked(send_checked(&app, &acct, &format!("{base}/videos/{kind}"), &h, &req).await?).await?;
            if let Some(id) = v["request_id"].as_str().or(v["id"].as_str()) {
                let mut map = VIDEOS.lock();
                map.push((id.to_string(), acct.id.clone()));
                let excess = map.len().saturating_sub(500);
                map.drain(..excess);
            }
            Ok(v)
        }
    })
    .await
}

pub async fn video_status(app: Arc<App>, headers: HeaderMap, id: String) -> Outcome {
    let owner = VIDEOS.lock().iter().find(|(v, _)| *v == id).map(|(_, a)| a.clone());
    let candidates: Vec<Arc<Account>> = app
        .pool
        .all()
        .into_iter()
        .filter(|a| a.provider == Provider::Xai && owner.as_ref().is_none_or(|o| *o == a.id))
        .collect();
    let mut last = fail(404, "unknown video id");
    for acct in candidates {
        if crate::oauth::ensure_ready(&app, &acct).await.is_err() {
            continue;
        }
        let (base, h) = openai_base(&app, &acct, &headers, DEFAULT_VIDEO_MODEL, &Value::Null);
        let mut rb = app.http.client(acct.proxy_url.as_deref()).get(format!("{base}/videos/{id}"));
        for (k, v) in &h {
            rb = rb.header(k.as_str(), v.as_str());
        }
        match rb.send().await {
            Ok(r) => match read_json_checked(r).await {
                Ok(v) => return Ok(v),
                Err(MediaError { status, body, failure }) => {
                    if failure != MediaFailure::Upstream
                        || crate::proxy::request_scoped_status(acct.provider, status)
                        || crate::proxy::ambiguous_upstream_status(status)
                    {
                        return Err((status, body));
                    }
                    last = (status, body);
                }
            },
            Err(e) => last = fail(502, format!("upstream connection failed: {e}")),
        }
    }
    Err(last)
}

// --------------------------------------------------------------------- compact

/// `/v1/responses/compact`: server-side conversation compaction (Codex, xAI API).
pub async fn compact(app: Arc<App>, headers: HeaderMap, body: Value) -> Outcome {
    let Some(model) = body["model"].as_str().map(String::from) else { return Err(fail(400, "`model` is required")) };
    let (model, _) = crate::ir::split_model_suffix(&model);
    let app2 = app.clone();
    let session = crate::affinity::session_identity(&headers, &body);
    let client_headers = headers.clone();
    with_accounts(&app, &model, "compaction", session, &client_headers, move |acct, upstream_model| {
        let (app, headers, body) = (app2.clone(), headers.clone(), body.clone());
        async move {
            if !matches!(acct.provider, Provider::Codex | Provider::Xai) {
                return Err(MediaError::from(fail(
                    501,
                    format!("{} has no compaction endpoint", acct.provider.as_str()),
                )));
            }
            let (_, oauth) = creds(&acct);
            let mut req = body;
            if acct.provider == Provider::Codex && oauth {
                upstream::sanitize_codex_body(&mut req, &upstream_model, false);
                if upstream::account_uses_chatgpt_codex_audio_url(&acct) {
                    upstream::normalize_codex_input_audio(&mut req);
                }
            } else {
                req["model"] = upstream_model.clone().into();
            }
            if let Some(o) = req.as_object_mut() {
                o.remove("stream");
            }
            let (mut base, h) = openai_base(&app, &acct, &headers, &upstream_model, &req);
            if acct.provider == Provider::Xai && base == crate::device::xai::CLI_BASE {
                base = crate::device::xai::API_BASE.into();
            }
            read_json_checked(send_checked(&app, &acct, &format!("{base}/responses/compact"), &h, &req).await?).await
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_map_to_aspect_ratios() {
        assert_eq!(aspect_ratio("1024x1024"), Some("1:1"));
        assert_eq!(aspect_ratio("1536x1024"), Some("3:2"));
        assert_eq!(aspect_ratio("1024x1792"), Some("9:16"));
        assert_eq!(aspect_ratio("1024X1024"), Some("1:1"));
        assert_eq!(aspect_ratio("auto"), None);
        assert_eq!(aspect_ratio("0x1024"), None);
        assert_eq!(aspect_ratio("-1024x1024"), None);
    }

    #[test]
    fn xai_image_size_maps_to_aspect_ratio_and_resolution_only_on_official_endpoints() {
        let model = "grok-imagine-image-2.0";
        for (size, want_ratio, want_res) in [
            ("1024x1024", Some("1:1"), None),
            ("1792x1024", Some("16:9"), None),
            ("1024x1792", Some("9:16"), None),
            ("1536x1024", Some("3:2"), None),
            ("1024x1536", Some("2:3"), None),
            ("1920x1080", Some("16:9"), Some("2k")),
            ("1080x1920", Some("9:16"), Some("2k")),
            ("2048x2048", Some("1:1"), Some("2k")),
            ("2048x1152", Some("16:9"), Some("2k")),
            ("2048x1024", Some("2:1"), Some("2k")),
            ("1024x2048", Some("1:2"), Some("2k")),
            ("20:9", Some("20:9"), None),
            ("auto", Some("auto"), None),
            ("2k", None, Some("2k")),
            ("1k", None, Some("1k")),
        ] {
            let out = prepare_openai_image_request(
                Provider::Xai,
                "https://api.x.ai/v1",
                model,
                &json!({ "prompt": "a cat", "size": size, "stream": true }),
            );
            assert_eq!(out.get("aspect_ratio").and_then(Value::as_str), want_ratio, "{size}");
            assert_eq!(out.get("resolution").and_then(Value::as_str), want_res, "{size}");
            assert!(out.get("size").is_none(), "{size}: mapped size should be removed");
            assert!(out.get("stream").is_none());
        }
        assert!(is_official_xai_base("https://us.api.x.ai/v1"));
        assert!(is_official_xai_base("https://us-east-1.api.x.ai/v1"));
        assert!(!is_official_xai_base("https://api.x.ai.attacker.invalid/v1"));
        assert!(!is_official_xai_base("https://.api.x.ai/v1"));

        // Caller-supplied aspect_ratio and resolution are never overwritten.
        let keep_aspect = prepare_openai_image_request(
            Provider::Xai,
            "https://cli-chat-proxy.grok.com/v1",
            model,
            &json!({ "prompt": "a cat", "size": "2048x2048", "aspect_ratio": "16:9" }),
        );
        assert_eq!(keep_aspect["aspect_ratio"], "16:9");
        assert_eq!(keep_aspect["resolution"], "2k");
        assert!(keep_aspect.get("size").is_none());

        let keep_res = prepare_openai_image_request(
            Provider::Xai,
            "https://api.x.ai/v1",
            model,
            &json!({ "prompt": "a cat", "size": "2048x2048", "resolution": "1k" }),
        );
        assert_eq!(keep_res["aspect_ratio"], "1:1");
        assert_eq!(keep_res["resolution"], "1k");
        assert!(keep_res.get("size").is_none());

        // Blank/null size is cleaned; unrecognized size stays for upstream validation.
        let blank = prepare_openai_image_request(
            Provider::Xai,
            "https://api.x.ai/v1",
            model,
            &json!({ "prompt": "a cat", "size": "   " }),
        );
        assert!(blank.get("size").is_none());
        assert!(blank.get("aspect_ratio").is_none());

        let invalid = prepare_openai_image_request(
            Provider::Xai,
            "https://api.x.ai/v1",
            model,
            &json!({ "prompt": "a cat", "size": "banana" }),
        );
        assert_eq!(invalid["size"], "banana");
        assert!(invalid.get("aspect_ratio").is_none());

        // Custom xAI relay, Codex, and Compat keep OpenAI `size` untouched.
        for (provider, base) in [
            (Provider::Xai, "https://relay.example.invalid/v1"),
            (Provider::Xai, "http://api.x.ai/v1"),
            (Provider::Codex, "https://api.openai.com/v1"),
            (Provider::Compat, "https://api.x.ai/v1"),
        ] {
            let out =
                prepare_openai_image_request(provider, base, model, &json!({ "prompt": "a cat", "size": "1920x1080" }));
            assert_eq!(out["size"], "1920x1080", "{} {base}", provider.as_str());
            assert!(out.get("aspect_ratio").is_none());
            assert!(out.get("resolution").is_none());
        }
    }

    #[test]
    fn gemini_image_splits_reasoning_suffix_and_skips_thought_drafts() {
        let (model, reasoning) = crate::ir::split_model_suffix("gemini-nano-banana-3(high)");
        assert_eq!(model, "gemini-nano-banana-3");
        assert!(crate::vertex::requires_global_location(&model));
        let req = build_gemini_image_request(
            &model,
            &json!({ "prompt": "a mountain", "size": "1024x1024" }),
            reasoning.as_ref(),
        );
        assert_eq!(req["generationConfig"]["imageConfig"]["aspectRatio"], "1:1");
        assert_eq!(req["generationConfig"]["thinkingConfig"], json!({ "thinkingLevel": "high" }));

        let nb21 = build_gemini_image_request(
            "gemini-nano-banana-2.1",
            &json!({ "prompt": "a mountain" }),
            reasoning.as_ref(),
        );
        assert!(nb21["generationConfig"].get("thinkingConfig").is_none());

        let extracted = extract_gemini_images(&json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "inlineData": { "mimeType": "image/png", "data": "RFJBRlQ=" } },
                        { "inline_data": { "mime_type": "image/png", "data": "" } },
                        { "inline_data": { "mime_type": "image/webp", "data": "RklOQUw=" } }
                    ]
                }
            }]
        }));
        assert_eq!(extracted, vec![("image/webp".to_string(), "RklOQUw=".to_string())]);
    }

    #[test]
    fn edit_inputs_accept_every_shape() {
        let b = json!({ "image": "data:image/png;base64,AA", "images": [{ "image_url": "https://x/y.png" }, "data:image/jpeg;base64,BB"] });
        assert_eq!(image_inputs(&b).len(), 3);
    }

    #[test]
    fn openai_base_includes_codex_routing_hint_only_for_oauth_accounts() {
        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![crate::config::KeyEntry { api_key: "key".into(), ..Default::default() }],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let acct = &app.pool.all()[0];
        let headers = HeaderMap::new();
        let body = json!({ "model": "gpt-6-astra", "service_tier": "priority" });

        // API-key Codex omits x-codex-routing-hint.
        let (_, api_headers) = openai_base(&app, acct, &headers, "gpt-6-astra", &body);
        assert!(!api_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint")));

        // OAuth Codex emits x-codex-routing-hint with service_tier for /responses/compact.
        *acct.cred.write() = Credential::OAuth(crate::accounts::OAuth {
            access_token: "token".into(),
            account_id: Some("acct-1".into()),
            ..Default::default()
        });
        let (_, oauth_headers) = openai_base(&app, acct, &headers, "gpt-6-astra", &body);
        let hint =
            oauth_headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("x-codex-routing-hint")).map(|(_, v)| v.as_str());
        assert_eq!(hint, Some("model=gpt-6-astra;tier=priority"));
    }

    #[tokio::test]
    async fn media_errors_classify_out_of_band_and_never_fail_over_image_policy_blocks() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mode = Arc::new(Mutex::new("cf1010"));
        let calls = Arc::new(AtomicUsize::new(0));
        let mode_ref = mode.clone();
        let calls_ref = calls.clone();
        let router = axum::Router::new().route(
            "/responses",
            axum::routing::post(move || {
                let mode = mode_ref.clone();
                let calls = calls_ref.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    match *mode.lock() {
                        "cf1010" => (axum::http::StatusCode::FORBIDDEN, "error code: 1010").into_response(),
                        "spoof" => (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({
                                "error": { "message": "upstream boom" },
                                "_fusebox_request_fault": true
                            })),
                        )
                            .into_response(),
                        "redirect" => (
                            axum::http::StatusCode::FOUND,
                            [(axum::http::header::LOCATION, "https://example.com/")],
                            "r".repeat(600 * 1024),
                        )
                            .into_response(),
                        "policy_done_sse" => (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "event: response.done\ndata: {\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"image_content_policy_violation\",\"message\":\"safety block\"}}}\n\n",
                        )
                            .into_response(),
                        "cf1010_sse" => (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":403,\"message\":\"error code: 1010\"}}}\n\n",
                        )
                            .into_response(),
                        _ => (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"image_content_policy_violation\",\"message\":\"safety block\"}}}\n\n",
                        )
                            .into_response(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            codex_api_key: vec![
                crate::config::KeyEntry { api_key: "k1".into(), base_url: Some(origin.clone()), ..Default::default() },
                crate::config::KeyEntry { api_key: "k2".into(), base_url: Some(origin.clone()), ..Default::default() },
            ],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());
        let acct = app.pool.all()[0].clone();

        // 1. Cloudflare 1010 via `send` (used by embeddings) never leaks any synthetic marker.
        *mode.lock() = "cf1010";
        let (status, body) = send(&app, &acct, &format!("{origin}/responses"), &[], &json!({})).await.unwrap_err();
        assert_eq!(status, 403);
        assert_eq!(body["error"]["code"], "unauthorized_client");
        assert!(body.get("_fusebox_request_fault").is_none());

        // 2. Upstream JSON attempting to spoof `_fusebox_request_fault` is not treated as a request fault.
        *mode.lock() = "spoof";
        let err = send_checked(&app, &acct, &format!("{origin}/responses"), &[], &json!({})).await.unwrap_err();
        assert_eq!(err.status, 500);
        assert!(err.failure == MediaFailure::Upstream);

        // 3. Redirects (3xx) are bounded and turned into 502 instead of parsed as success JSON.
        *mode.lock() = "redirect";
        let resp = app.http.for_account(&acct).post(format!("{origin}/responses")).send().await.unwrap();
        let err = read_json_checked(resp).await.unwrap_err();
        assert_eq!(err.status, 502);
        assert!(err.failure == MediaFailure::Upstream);

        // 4. Codex image SSE `image_content_policy_violation` returns 400 with zero failover or cooldown.
        for a in app.pool.all() {
            *a.cred.write() = Credential::OAuth(crate::accounts::OAuth {
                access_token: "tok".into(),
                base_url: Some(origin.clone()),
                ..Default::default()
            });
            a.state.lock().credential_identity = a.cred.read().identity(a.provider);
        }
        for (case, want_status) in [("policy", 400), ("policy_done_sse", 400), ("cf1010_sse", 403)] {
            calls.store(0, Ordering::SeqCst);
            *mode.lock() = case;
            let err =
                images(app.clone(), HeaderMap::new(), json!({ "model": "gpt-image-2", "prompt": "blocked" }), false)
                    .await
                    .unwrap_err();
            assert_eq!(err.0, want_status, "{case}");
            if case == "cf1010_sse" {
                assert_eq!(err.1["error"]["code"], "unauthorized_client");
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{case}: must not fail over across accounts");
            for a in app.pool.all() {
                assert!(a.cooling_until("gpt-image-2").is_none());
                assert!(a.state.lock().last_error(Utc::now()).is_none());
            }
        }

        server.abort();
    }

    #[tokio::test]
    async fn unknown_outcomes_never_replay_media_or_compact_while_ordinary_failover_works() {
        use axum::response::IntoResponse;

        let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let mode: Arc<Mutex<&'static str>> = Arc::new(Mutex::new("cf_524_html"));
        let cf_html = "<!DOCTYPE html><html><head><title>524: A timeout occurred</title></head></html>";
        let gw_html = "<html><head><title>504 Gateway Time-out</title></head></html>";

        let primary_handler = {
            let (calls, mode) = (calls.clone(), mode.clone());
            move |axum::extract::Path(path): axum::extract::Path<String>| {
                let (calls, mode) = (calls.clone(), mode.clone());
                async move {
                    calls.lock().push(("primary".into(), path));
                    match *mode.lock() {
                        "invalid_json" => "{".into_response(),
                        "empty" => axum::http::StatusCode::NO_CONTENT.into_response(),
                        "cf_524_html" => (
                            axum::http::StatusCode::from_u16(524).unwrap(),
                            [(axum::http::header::CONTENT_TYPE, "text/html")],
                            cf_html,
                        )
                            .into_response(),
                        "504_html" => (
                            axum::http::StatusCode::GATEWAY_TIMEOUT,
                            [(axum::http::header::CONTENT_TYPE, "text/html")],
                            gw_html,
                        )
                            .into_response(),
                        "codex_sse_524" => (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"status\":524,\"message\":\"<!DOCTYPE html><html>524</html>\"}}}\n\n",
                        )
                            .into_response(),
                        "522" => (axum::http::StatusCode::from_u16(522).unwrap(), "connection timed out").into_response(),
                        "503" => (axum::http::StatusCode::SERVICE_UNAVAILABLE, "unavailable").into_response(),
                        other => panic!("unexpected media mode {other}"),
                    }
                }
            }
        };
        let backup_handler = {
            let calls = calls.clone();
            move |axum::extract::Path(path): axum::extract::Path<String>| {
                let calls = calls.clone();
                async move {
                    calls.lock().push(("backup".into(), path));
                    axum::Json(json!({"data": [{"b64_json": "synthetic"}], "output": []})).into_response()
                }
            }
        };

        let router = axum::Router::new()
            .route("/primary/{*path}", axum::routing::post(primary_handler))
            .route("/backup/{*path}", axum::routing::post(backup_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let cfg = crate::config::Config {
            auth_dir: "/nonexistent".into(),
            request_retry: 3,
            codex_api_key: vec![
                crate::config::KeyEntry {
                    api_key: "k1".into(),
                    base_url: Some(format!("{origin}/primary")),
                    priority: 10,
                    ..Default::default()
                },
                crate::config::KeyEntry {
                    api_key: "k2".into(),
                    base_url: Some(format!("{origin}/backup")),
                    priority: 0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let app = App::new(cfg, "/nonexistent/config.yaml".into());

        // 1. Neither timeouts nor unreadable successes can safely fail over.
        for (case, want_status) in [("cf_524_html", 524), ("504_html", 504), ("invalid_json", 502), ("empty", 502)] {
            *mode.lock() = case;
            for kind in ["gen", "edit", "compact"] {
                calls.lock().clear();
                let (status, body) = match kind {
                    "gen" => images(
                        app.clone(),
                        HeaderMap::new(),
                        json!({"model": "gpt-image-2", "prompt": "synthetic"}),
                        false,
                    )
                    .await
                    .unwrap_err(),
                    "edit" => images(
                        app.clone(),
                        HeaderMap::new(),
                        json!({"model": "gpt-image-2", "prompt": "synthetic", "image": "data:image/png;base64,AA"}),
                        true,
                    )
                    .await
                    .unwrap_err(),
                    _ => compact(app.clone(), HeaderMap::new(), json!({"model": "gpt-6.1-sol", "input": []}))
                        .await
                        .unwrap_err(),
                };
                assert_eq!(status, want_status, "{case}/{kind}: {body}");
                assert_eq!(calls.lock().len(), 1, "{case}/{kind} replayed: {:?}", *calls.lock());
                assert_eq!(calls.lock()[0].0, "primary");
                let msg = body["error"]["message"].as_str().unwrap_or_default();
                assert!(msg.contains("outcome unknown"), "{case}/{kind}: {msg}");
                assert!(!msg.contains("<!DOCTYPE") && !msg.contains("<html"), "{case}/{kind} leaked HTML: {msg}");
                let log = app.stats.recent.lock().back().cloned().unwrap();
                assert_eq!(log.status, want_status);
                assert_eq!(crate::diagnostics::request_outcome(&log), "unknown");
                assert_eq!(
                    log.failure_kind,
                    Some(if want_status == 502 {
                        crate::diagnostics::UPSTREAM_RESULT_UNKNOWN
                    } else {
                        crate::diagnostics::UPSTREAM_TIMEOUT_UNKNOWN_OUTCOME
                    })
                );
            }
        }

        // 2. Ordinary failover control: 522 and 503 still fail over to backup on images and compact.
        for case in ["522", "503"] {
            *mode.lock() = case;
            calls.lock().clear();
            let ok =
                images(app.clone(), HeaderMap::new(), json!({"model": "gpt-image-2", "prompt": "synthetic"}), false)
                    .await;
            assert!(ok.is_ok(), "images control {case}: {ok:?}");
            assert_eq!(calls.lock().len(), 2, "images control {case}");

            calls.lock().clear();
            let ok = compact(app.clone(), HeaderMap::new(), json!({"model": "gpt-6.1-sol", "input": []})).await;
            assert!(ok.is_ok(), "compact control {case}: {ok:?}");
            assert_eq!(calls.lock().len(), 2, "compact control {case}");
        }

        // 3. Codex OAuth image SSE error event with status 524 stops after 1 call with no HTML.
        for (idx, a) in app.pool.all().into_iter().enumerate() {
            let suffix = if idx == 0 { "primary" } else { "backup" };
            *a.cred.write() = Credential::OAuth(crate::accounts::OAuth {
                access_token: "tok".into(),
                base_url: Some(format!("{origin}/{suffix}")),
                ..Default::default()
            });
            a.state.lock().credential_identity = a.cred.read().identity(a.provider);
        }
        calls.lock().clear();
        *mode.lock() = "codex_sse_524";
        let (status, body) =
            images(app.clone(), HeaderMap::new(), json!({"model": "gpt-image-2", "prompt": "synthetic"}), false)
                .await
                .unwrap_err();
        assert_eq!(status, 524, "{body}");
        assert_eq!(calls.lock().len(), 1, "codex image SSE 524 replayed");
        let msg = body["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("outcome unknown") && !msg.contains("<html"), "{msg}");

        calls.lock().clear();
        *mode.lock() = "empty";
        let (status, body) =
            images(app.clone(), HeaderMap::new(), json!({"model":"gpt-image-2","prompt":"synthetic"}), false)
                .await
                .unwrap_err();
        assert_eq!(status, 502, "{body}");
        assert_eq!(calls.lock().len(), 1, "empty image stream replayed");

        server.abort();
    }
}
