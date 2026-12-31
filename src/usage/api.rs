//! Management-only analytics; ingestion uses a separate credential boundary.
use super::{
    collector, imports,
    store::{Query as UsageQuery, Store},
};
use crate::state::App;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

pub fn router() -> Router<Arc<App>> {
    Router::new()
        .route("/usage/summary", get(retired_summary))
        .route("/usage/dashboard", get(dashboard))
        .route("/usage/cost-details", get(cost_details))
        .route("/usage/entrypoints", get(entrypoints))
        .route("/usage/speed", get(speed))
        .route("/usage/forecast", get(forecast))
        .route("/usage/observations", get(observations))
        .route("/usage/requests", get(requests).post(search_requests))
        .route("/usage/status", get(status))
        .route("/usage/export", get(export))
        .route("/usage/imports", post(configure))
        .route("/usage/imports/scan", post(scan))
        .route("/usage/imports/backfill", post(backfill))
        .route("/usage/collectors", post(enroll))
        .route("/usage/collectors/{id}/rotate", post(rotate))
        .route("/usage/collectors/{id}/revoke", post(revoke))
        .route("/usage/retention", post(purge))
}
fn store(app: &App) -> Result<Store, Box<Response>> {
    app.usage
        .clone()
        .ok_or_else(|| Box::new(error(StatusCode::SERVICE_UNAVAILABLE, "Analytics unavailable or disabled")))
}
fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}
fn result(value: anyhow::Result<Value>) -> Response {
    match value {
        Ok(v) => Json(v).into_response(),
        Err(cause) => match cause.downcast_ref::<super::store::ReadError>() {
            Some(super::store::ReadError::QueueTimeout) => {
                error(StatusCode::SERVICE_UNAVAILABLE, "Usage analytics is busy; retry shortly")
            }
            Some(super::store::ReadError::ExecutionTimeout) => {
                error(StatusCode::GATEWAY_TIMEOUT, "Usage query timed out; narrow the date range or filters")
            }
            Some(super::store::ReadError::Cancelled) => {
                error(StatusCode::from_u16(499).unwrap(), "Usage query cancelled")
            }
            None => error(
                StatusCode::BAD_REQUEST,
                "Usage operation failed; check the range, settings, permissions and storage health",
            ),
        },
    }
}
fn labels(app: &App, v: &mut Value) {
    let accounts = app.pool.all();
    // Labels by account id, the first account with an id winning as before.
    let mut by_id: std::collections::HashMap<&str, &str> = std::collections::HashMap::with_capacity(accounts.len());
    for a in &accounts {
        by_id.entry(a.id.as_str()).or_insert(a.label.as_str());
    }
    let label = |id: &Value| id.as_str().and_then(|id| by_id.get(id).copied());
    let cfg = app.cfg();
    if let Some(items) = v.pointer_mut("/facets/accounts").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(l) = label(&item["id"]) {
                item["label"] = l.into();
            }
        }
    }
    // Named clients by name, shared keys as "Shared key 73d46a0a…" rather than a hash.
    // A collector keeps the label the store gave it.
    if let Some(items) = v.pointer_mut("/facets/clients").and_then(Value::as_array_mut) {
        for item in items {
            let id = item["id"].as_str().filter(|id| !id.is_empty() && !id.starts_with("collector:")).map(String::from);
            if let Some(id) = id {
                item["label"] = crate::mgmt::client_label(&cfg, &id).into();
            }
        }
    }
    if let Some(items) = v.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(l) = label(&item["account_id"]) {
                item["account_label"] = l.into();
            }
            if let Some(id) = item["client_id"].as_str().filter(|id| !id.is_empty()).map(String::from) {
                item["client_label"] = crate::mgmt::client_label(&cfg, &id).into();
            }
        }
    }
}
async fn requests(app: State<Arc<App>>, Query(query): Query<super::store::RequestQuery>) -> Response {
    search_requests(app, Json(query)).await
}

async fn search_requests(State(app): State<Arc<App>>, Json(query): Json<super::store::RequestQuery>) -> Response {
    let store = match store(&app) {
        Ok(store) => store,
        Err(r) => return *r,
    };
    let mut page = match store.requests(query).await {
        Ok(page) => page,
        Err(e) => return result(Err(e)),
    };
    // Only the management API can resolve stable fingerprints to current labels.
    let accounts: std::collections::HashMap<_, _> =
        app.pool.all().into_iter().filter_map(|a| Some((crate::diagnostics::fingerprint(Some(&a.id))?, a))).collect();
    let label = |row: &mut Value| {
        if let Some(id) = row["account_id"].as_str() {
            if let Some(a) = accounts.get(id) {
                row["account_id"] = json!(a.id);
                row["account"] = json!(a.label);
            } else {
                row["account"] = json!(format!("Removed · {}", id.chars().take(8).collect::<String>()));
            }
        }
        if let Some(id) = row["previous_account"].as_str() {
            if let Some(a) = accounts.get(id) {
                row["previous_account"] = json!(a.id);
            } else {
                row["previous_account_label"] = json!(format!("Removed · {}", id.chars().take(8).collect::<String>()));
            }
        }
    };
    for key in ["items", "accounts"] {
        for row in page[key].as_array_mut().into_iter().flatten() {
            label(row);
            if let Some(attempts) = row.get_mut("routing_attempts").and_then(Value::as_array_mut) {
                attempts.iter_mut().for_each(label);
            }
        }
    }
    Json(page).into_response()
}

async fn retired_summary() -> Response {
    // Preserve management authentication, but never open the ledger or reserve a
    // read slot for this retired endpoint. The replacement has a different shape.
    (
        StatusCode::GONE,
        Json(json!({
            "error":"Usage summary retired; use /api/usage/dashboard for combined accounting metrics",
            "code":"usage_summary_retired",
            "replacement":"/api/usage/dashboard"
        })),
    )
        .into_response()
}
async fn dashboard(State(app): State<Arc<App>>, Query(q): Query<UsageQuery>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match s.dashboard(q).await {
        Ok(mut v) => {
            labels(&app, &mut v);
            Json(v).into_response()
        }
        Err(e) => result(Err(e)),
    }
}
async fn cost_details(State(app): State<Arc<App>>, Query(q): Query<UsageQuery>) -> Response {
    match store(&app) {
        Ok(s) => result(s.cost_details(q).await),
        Err(r) => *r,
    }
}
/// Claude Code entrypoints: no client names or ids, only the labels clients sent.
async fn entrypoints(State(app): State<Arc<App>>, Query(q): Query<UsageQuery>) -> Response {
    match store(&app) {
        Ok(s) => result(s.entrypoints(q).await),
        Err(r) => *r,
    }
}
/// Output speed per model and speed tier, from proxy calls' own timings.
async fn speed(State(app): State<Arc<App>>, Query(q): Query<UsageQuery>) -> Response {
    match store(&app) {
        Ok(s) => result(s.speed(q).await),
        Err(r) => *r,
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForecastQuery {
    timezone: Option<String>,
}
/// Where today's and this month's cost, client budgets and subscription limits are heading.
async fn forecast(State(app): State<Arc<App>>, Query(q): Query<ForecastQuery>) -> Response {
    result(crate::forecast::read(&app, q.timezone.as_deref().unwrap_or("UTC")).await)
}
async fn observations(State(app): State<Arc<App>>, Query(q): Query<UsageQuery>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    // The same JSON as the labelled `details` value, written without parsing each
    // record's pricing snapshot.
    match s.details_page(q).await {
        Ok(mut page) => {
            labels(&app, &mut page.value);
            match page.to_json() {
                Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
                Err(e) => result(Err(e)),
            }
        }
        Err(e) => result(Err(e)),
    }
}
async fn status(State(app): State<Arc<App>>) -> Response {
    let Some(s) = &app.usage else {
        return Json(json!({"health":{"state":if app.usage_error.is_some(){"error"}else{"disabled"},"message":app.usage_error},"imports":[],"collectors":[]})).into_response();
    };
    let (i, c) = tokio::join!(imports::status(s), collector::status(s));
    match (i,c){(Ok(i),Ok(c))=>Json(json!({"health":s.health(),"imports":i["imports"],"import_candidates":i["candidates"],"collectors":c["collectors"],"pricing":super::pricing::catalogue_info(),"database":s.database_stats()})).into_response(),_=>error(StatusCode::SERVICE_UNAVAILABLE,"Usage status unavailable")}
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportConfig {
    source: String,
    root: String,
    enabled: bool,
}
async fn configure(State(app): State<Arc<App>>, Json(v): Json<ImportConfig>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    result(imports::configure(&s, &v.source, &v.root, v.enabled).await)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    source: Option<String>,
}
async fn scan(State(app): State<Arc<App>>, Json(v): Json<Source>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    result(imports::scan(&s, v.source).await)
}
async fn backfill(State(app): State<Arc<App>>, Json(v): Json<Source>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    result(imports::backfill(&s, v.source).await)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Label {
    label: String,
}
async fn enroll(State(app): State<Arc<App>>, Json(v): Json<Label>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    secret_result(collector::enroll(&s, v.label).await)
}
async fn rotate(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    secret_result(collector::rotate(&s, id).await)
}
fn secret_result(value: anyhow::Result<Value>) -> Response {
    let mut r = result(value);
    r.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    r
}
async fn revoke(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let cleared = id.clone();
    let res = collector::revoke(&s, id).await;
    if res.is_ok() {
        app.collector_live.clear_collector(&cleared);
        crate::mgmt::broadcast_live_state(&app);
        let _ = crate::watch::refresh(&app, Some(cleared)).await;
    }
    result(res)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Purge {
    before: String,
}
async fn purge(State(app): State<Arc<App>>, Json(v): Json<Purge>) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let before = match chrono::DateTime::parse_from_rfc3339(&v.before) {
        Ok(d) => d.timestamp_millis(),
        Err(_) => return error(StatusCode::BAD_REQUEST, "before must be an RFC3339 timestamp"),
    };
    if before > chrono::Utc::now().timestamp_millis() {
        return error(StatusCode::BAD_REQUEST, "Cannot purge future periods");
    }
    result(s.purge(before).await)
}
pub async fn ingest(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let auth = match collector::authenticate_batch(&s, headers, body).await {
        Ok(auth) => auth,
        Err(resp) => return *resp,
    };
    // Provision any newly ready watch accounts BEFORE resolving observation attribution so
    // usage sent alongside the first quota report gets attributed on the very first batch.
    if !auth.provision_candidates.is_empty() {
        crate::watch::auto_create_from_reports(
            &app,
            &auth.collector_id,
            &auth.collector_label,
            &auth.provision_candidates,
        )
        .await;
    }
    let watch_map = crate::watch::account_map(&app.pool);
    let (response, notice) = collector::commit_authenticated_batch(&s, auth, &watch_map).await;
    // A stored quota reading shows on the watch-only accounts of its collector at once.
    if let Some(id) = notice.quota_from
        && let Err(e) = crate::watch::refresh(&app, Some(id)).await
    {
        tracing::warn!("showing a collector's quota failed: {e:#}");
    }
    if let Some(live) = notice.live {
        crate::watch::apply_live(&app, live);
    }
    response
}

async fn export(
    State(app): State<Arc<App>>,
    Query(mut fields): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    let format = fields.remove("format");
    // Reuse the typed URL decoder: serde flatten erases URL scalar parsing and
    // otherwise rejects browser pagination ("50" as a string rather than u32).
    let encoded = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(fields).finish();
    let Ok(uri) = format!("/?{encoded}").parse::<axum::http::Uri>() else {
        return error(StatusCode::BAD_REQUEST, "Invalid export query");
    };
    let q = match Query::<UsageQuery>::try_from_uri(&uri) {
        Ok(Query(q)) => q,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid export query"),
    };
    let s = match store(&app) {
        Ok(s) => s,
        Err(r) => return *r,
    };
    let (mime, name, body) = match format.as_deref().unwrap_or("json") {
        "json" => match s.details(q).await {
            Ok(v) => ("application/json", "usage.json", v.to_string()),
            Err(e) => return result(Err(e)),
        },
        // The same rows and text as a CSV made from the JSON page, read straight from
        // the stored columns.
        "csv" => match s.export_csv(q).await {
            Ok(csv) => ("text/csv; charset=utf-8", "usage.csv", csv),
            Err(e) => return result(Err(e)),
        },
        _ => {
            // An invalid query still reports its own error first, as before.
            if let Err(e) = s.details(q).await {
                return result(Err(e));
            }
            return error(StatusCode::BAD_REQUEST, "Export format must be csv or json");
        }
    };
    (
        [
            (header::CONTENT_TYPE, mime.to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
        body,
    )
        .into_response()
}
#[cfg(test)]
fn csv_cell(v: &Value) -> String {
    let text = match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    let mut cell = String::new();
    super::store::csv_cell_text(&text, &mut cell);
    cell
}
/// The CSV the export made from the JSON page before reading columns directly: the
/// reference the direct export is compared with.
#[cfg(test)]
pub(crate) fn csv_from_details(v: &Value) -> String {
    let fields = [
        "id",
        "event_at_ms",
        "source",
        "provider",
        "actual_model",
        "account_id",
        "client_id",
        "origin_id",
        "completeness",
        "estimated_cost_nanos",
    ];
    let mut csv = super::store::CSV_HEADER.to_string();
    if let Some(items) = v["items"].as_array() {
        for i in items {
            let mut cells: Vec<String> = fields.iter().map(|f| csv_cell(&i[*f])).collect();
            for f in [
                "input",
                "cache_read",
                "cache_write",
                "write_5m",
                "write_1h",
                "output",
                "reasoning",
                "write_30m",
                "write_12h",
            ] {
                cells.push(csv_cell(&i["tokens"][f]));
            }
            csv.push_str(&cells.join(","));
            csv.push_str("\r\n");
        }
    }
    csv
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn csv_formula_and_quotes() {
        assert_eq!(csv_cell(&json!("  =cmd()")), "\"'  =cmd()\"");
        assert_eq!(csv_cell(&json!("a\"b")), "\"a\"\"b\"");
        assert_eq!(csv_cell(&Value::Null), "\"\"");
    }

    #[tokio::test]
    async fn bounded_read_errors_keep_status_and_hide_private_context() {
        use super::super::store::ReadError;
        for (cause, status) in
            [(ReadError::QueueTimeout, 503), (ReadError::ExecutionTimeout, 504), (ReadError::Cancelled, 499)]
        {
            let response = result(Err(anyhow::Error::new(cause).context("PRIVATE database path and request details")));
            assert_eq!(response.status().as_u16(), status);
            let bytes = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(body["error"].as_str().is_some_and(|message| !message.contains("PRIVATE")));
        }
    }
}
