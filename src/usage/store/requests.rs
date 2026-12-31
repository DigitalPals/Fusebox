//! Management-only proxy diagnostics. Separate from billable observations: requests
//! can fail before selection, and a single request can generate many observations.
use super::*;
use crate::{diagnostics::fingerprint, state::RequestLog};
use std::time::{Duration, Instant};

const MAX_REQUESTS: i64 = 50_000;
const PAGE: usize = 50;

pub(super) fn ensure(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage_requests(
            id INTEGER PRIMARY KEY AUTOINCREMENT, started INTEGER NOT NULL,
            account TEXT, provider TEXT NOT NULL, model TEXT NOT NULL, program TEXT NOT NULL,
            outcome TEXT NOT NULL, status INTEGER NOT NULL, failure TEXT,
            latency INTEGER NOT NULL, ttft INTEGER, prompt INTEGER, cached INTEGER, retries INTEGER NOT NULL,
            detail TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS usage_requests_started ON usage_requests(started);",
    )?;
    Ok(())
}

pub(super) fn expire(conn: &Connection, days: u32) -> Result<()> {
    purge(conn, cutoff(conn, days)?)
}

fn cutoff(conn: &Connection, days: u32) -> Result<i64> {
    let watermark: i64 =
        conn.query_row("SELECT CAST(value AS INTEGER) FROM usage_meta WHERE key='purge_before_ms'", [], |r| r.get(0))?;
    Ok(watermark.max(Utc::now().timestamp_millis() - i64::from(days) * 86_400_000))
}

pub(super) fn purge(conn: &Connection, cutoff: i64) -> Result<()> {
    // Collector outboxes and databases from earlier versions have no request log.
    if conn.table_exists(None, "usage_requests")? {
        conn.execute("DELETE FROM usage_requests WHERE started < ?1", [cutoff])?;
    }
    Ok(())
}

struct Record {
    started: i64,
    account: Option<String>,
    program: String,
    model: String,
    provider: String,
    outcome: &'static str,
    status: u16,
    failure: Option<&'static str>,
    latency: u64,
    ttft: Option<u64>,
    prompt: Option<u64>,
    cached: Option<u64>,
    retries: usize,
    detail: String,
}

// The request model is client-supplied. Keep plain model identifiers only, never
// a URL, query string, credential, path, arbitrary error text or raw header.
fn model_id(model: &str) -> &str {
    let lower = model.to_ascii_lowercase();
    if (1..=128).contains(&model.len())
        && model.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._:".contains(&c))
        && !["sk-", "fbx_", "fbxc_", "xai-", "aiza", "eyj", "ya29."].iter().any(|prefix| lower.starts_with(prefix))
    {
        model
    } else {
        "redacted"
    }
}

impl Record {
    fn new(log: &RequestLog, observation: Option<&Observation>) -> Self {
        // Explicit allowlist. Never serialize RequestLog, account labels or key ids.
        let routes: Vec<_> = log
            .routing_attempts
            .iter()
            .map(|a| {
                json!({
                    "account_id": fingerprint(Some(&a.account_id)), "provider": a.provider,
                    "model": a.model.as_deref().map(model_id), "reason": a.reason,
                    "previous_account": fingerprint(a.previous_account.as_deref()),
                    "attempt_id": a.attempt_id, "started_at": a.started_at, "elapsed_ms": a.elapsed_ms, "ttft_ms": a.ttft_ms,
                    "destination": a.destination, "transport": a.transport, "status": a.status, "failure": a.failure,
                })
            })
            .collect();
        let logical_id = observation
            .and_then(|o| o.logical_request_id.as_deref())
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .map(|id| id.to_string());
        let session = log.session_id.as_deref().filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()));
        let detail = json!({
            "ts": log.ts, "request_id": log.id, "logical_request_id": logical_id,
            "client": log.client, "client_app": log.client_app, "client_version": log.client_version,
            "session_id": session, "session_source": log.session_source,
            "routing_strategy": log.routing_strategy, "routing_reason": log.routing_reason,
            "routing_warning": log.routing_warning, "routing_attempts": routes,
            "unavailable": log.unavailable, "transport": log.transport, "stream": log.stream,
            "attempts": log.attempts, "chunks": log.chunks, "usage_completeness": log.usage_completeness,
            "input_tokens": log.input_tokens, "output_tokens": log.output_tokens, "cache_tokens": log.cache_tokens,
            "cache_diagnostics": log.cache_diagnostics,
        });
        let outcome = match log.failure_kind {
            Some("server_shutdown") => "shutdown",
            _ => crate::diagnostics::request_outcome(log),
        };
        let mut program = log.client_app.unwrap_or(log.client).to_string();
        if let Some(version) = &log.client_version {
            program.push(' ');
            program.push_str(version);
        }
        // Use the same native counts as usage accounting. A missing field is
        // unknown and must never turn into a reported cache miss.
        let complete = observation.filter(|o| o.completeness == "complete");
        let prompt = complete.and_then(|o| o.tokens.input_total());
        let cached = complete.filter(|_| prompt.is_some()).and_then(|o| o.tokens.cache_read);
        Self {
            started: log.ts.timestamp_millis(),
            account: fingerprint(Some(&log.account_id)),
            program,
            model: model_id(&log.model).into(),
            provider: log.provider.clone(),
            outcome,
            status: log.status,
            failure: log.failure_kind,
            latency: log.latency_ms,
            ttft: log.ttft_ms,
            prompt,
            cached,
            retries: log.routing_attempts.len().saturating_sub(1),
            detail: detail.to_string(),
        }
    }
}

/// A full queue must never take an accounting slot or hold up a response.
#[derive(Default)]
pub(super) struct Pending {
    records: parking_lot::Mutex<Vec<Record>>,
    dropped: AtomicU64,
}

impl Store {
    pub(crate) fn record_request(&self, log: &RequestLog, observation: Option<&Observation>) {
        if self.snapshot.is_none() {
            return;
        }
        let record = Record::new(log, observation);
        let mut pending = self.requests.records.lock();
        if pending.len() >= 512 || record.detail.len() > 64 * 1024 || self.health.closed.load(Ordering::Acquire) {
            self.requests.dropped.fetch_add(1, Ordering::Relaxed);
        } else {
            pending.push(record);
        }
    }

    pub(crate) async fn requests(&self, query: RequestQuery) -> Result<Value> {
        let mut page = self.read(move |conn| search(conn, query)).await?;
        page["dropped"] = self.requests.dropped.load(Ordering::Relaxed).into();
        Ok(page)
    }
}

/// Called by the existing writer on idle ticks, between batches, and before
/// every barrier. All database work happens after releasing the queue lock.
pub(super) struct Writer {
    pub pending: Arc<Pending>,
    pub retention_days: u32,
    pub last_write: Instant,
    pub last_trim: Instant,
}

impl Writer {
    pub fn tick(&mut self, conn: &mut Connection, state: Option<&snapshot::State>, barrier: bool) {
        let Some(state) = state else { return };
        if !barrier && self.last_write.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.last_write = Instant::now();
        let batch = std::mem::take(&mut *self.pending.records.lock());
        let trim = self.last_trim.elapsed() >= Duration::from_secs(3600);
        if batch.is_empty() && !trim {
            return;
        }
        if trim {
            self.last_trim = Instant::now();
        }
        if let Err(e) = write(conn, &batch, self.retention_days, trim) {
            self.pending.dropped.fetch_add(batch.len() as u64, Ordering::Relaxed);
            tracing::warn!("could not save request diagnostics: {e}");
        }
        // This transaction never changes the usage rows the snapshot reads.
        state.explain(conn, None);
    }
}

fn write(conn: &mut Connection, batch: &[Record], days: u32, trim: bool) -> Result<()> {
    let tx = conn.transaction()?;
    let cutoff = cutoff(&tx, days)?;
    if trim {
        purge(&tx, cutoff)?;
    }
    {
        let mut insert = tx.prepare_cached(
            "INSERT INTO usage_requests(started,account,provider,model,program,outcome,status,failure,latency,ttft,prompt,cached,retries,detail)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)")?;
        for r in batch.iter().filter(|r| r.started >= cutoff) {
            insert.execute(params![
                r.started, r.account, r.provider, r.model, r.program, r.outcome, r.status, r.failure, r.latency,
                r.ttft, r.prompt, r.cached, r.retries, r.detail
            ])?;
        }
    }
    // AUTOINCREMENT never reuses ids after a purge. A gap can only tighten the bound.
    tx.execute("DELETE FROM usage_requests WHERE id <= (SELECT max(id) FROM usage_requests) - ?1", [MAX_REQUESTS])?;
    tx.commit()?;
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RequestQuery {
    pub q: String,
    pub outcome: String,
    pub before: Option<i64>,
    pub since: Option<i64>,
    pub account: Option<String>,
}

fn search(conn: &mut Connection, query: RequestQuery) -> Result<Value> {
    ensure!(query.q.len() <= 128 && query.account.as_ref().is_none_or(|a| a.len() <= 256), "invalid search");
    ensure!(
        matches!(query.outcome.as_str(), "" | "success" | "failed" | "cancelled" | "shutdown" | "unknown" | "retried"),
        "invalid outcome"
    );
    let tx = conn; // Store::read already opened a consistent read transaction.
    let term = query.q.trim().to_ascii_lowercase();
    let account = fingerprint(query.account.as_deref()).unwrap_or_default();
    let since = query.since.unwrap_or(0);
    // A status search includes retries. Never match token counts, timestamps,
    // fragments of unrelated hashes or the names of JSON fields.
    let matches = if term.len() == 3 && term.bytes().all(|b| b.is_ascii_digit()) {
        "status=CAST(?4 AS INTEGER) OR (instr(detail,?4) AND EXISTS (
            SELECT 1 FROM json_each(detail,'$.routing_attempts') a
            WHERE json_extract(a.value,'$.status')=CAST(?4 AS INTEGER)))"
    } else {
        "?4='' OR instr(lower(model),?4) OR instr(lower(program),?4) OR instr(provider,?4)
        OR instr(failure,?4) OR instr(replace(failure,'_',' '),?4)
        OR CAST(json_extract(detail,'$.request_id') AS TEXT)=ltrim(?4,'#')
        OR instr(json_extract(detail,'$.session_id'),?4)
        OR instr(json_extract(detail,'$.logical_request_id'),?4)
        OR instr(json_extract(detail,'$.routing_reason'),?4)
        OR EXISTS (SELECT 1 FROM json_each(detail,'$.routing_attempts') a WHERE
            instr(json_extract(a.value,'$.attempt_id'),?4) OR instr(json_extract(a.value,'$.provider'),?4)
            OR instr(lower(json_extract(a.value,'$.model')),?4) OR instr(json_extract(a.value,'$.failure'),?4)
            OR instr(replace(json_extract(a.value,'$.failure'),'_',' '),?4))"
    };
    let filter = format!(
        "FROM usage_requests WHERE started>=?1
        AND (?2='' OR outcome=?2 OR (?2='retried' AND retries>0))
        AND (?3='' OR account=?3 OR instr(detail,?3))
        AND ({matches})"
    );
    let args = params![since, query.outcome, account, term];
    let mut items = Vec::new();
    {
        let mut stmt = tx.prepare(&format!(
            "SELECT id,account,provider,model,outcome,status,failure,latency,ttft,detail {filter}
             AND id<?5 ORDER BY id DESC LIMIT ?6"
        ))?;
        let mut rows =
            stmt.query(params![since, query.outcome, account, term, query.before.unwrap_or(i64::MAX), PAGE + 1])?;
        while let Some(row) = rows.next()? {
            let mut item: Value = serde_json::from_str(&row.get::<_, String>(9)?)?;
            // Negative dashboard ids cannot collide with the in-memory log.
            item["id"] = (-row.get::<_, i64>(0)?).into();
            item["account_id"] = row.get::<_, Option<String>>(1)?.into();
            item["provider"] = row.get::<_, String>(2)?.into();
            item["model"] = row.get::<_, String>(3)?.into();
            item["outcome"] = row.get::<_, String>(4)?.into();
            item["status"] = row.get::<_, u16>(5)?.into();
            item["failure_kind"] = row.get::<_, Option<String>>(6)?.into();
            item["latency_ms"] = row.get::<_, u64>(7)?.into();
            item["ttft_ms"] = row.get::<_, Option<u64>>(8)?.into();
            items.push(item);
        }
    }
    let next = if items.len() > PAGE {
        items.pop();
        items.last().and_then(|v| v["id"].as_i64()).map(|n| -n)
    } else {
        None
    };
    let mut total = 0u64;
    let mut outcomes = std::collections::BTreeMap::new();
    {
        let mut stmt = tx.prepare(&format!("SELECT outcome,count(*) {filter} GROUP BY outcome"))?;
        let mut rows = stmt.query(args)?;
        while let Some(row) = rows.next()? {
            let count = row.get::<_, u64>(1)?;
            outcomes.insert(row.get::<_, String>(0)?, count);
            total += count;
        }
    }
    let groups = |sql: String| -> Result<Vec<Value>> {
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query(args)?;
        let mut groups = Vec::new();
        while let Some(row) = rows.next()? {
            groups.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
        }
        Ok(groups)
    };
    let accounts = groups(format!(
        "SELECT json_object('account_id',account,'requests',count(*),
             'latency_ms',round(avg(json_extract(detail,'$.routing_attempts[#-1].elapsed_ms'))),
             'ttft_ms',round(avg(json_extract(detail,'$.routing_attempts[#-1].ttft_ms'))),
             'cache_percent',round(100.0*total(cached)/nullif(total(prompt),0),1),
             'cache_samples',count(cached)) {filter} AND outcome='success' AND account IS NOT NULL
             GROUP BY account ORDER BY count(*) DESC,account LIMIT 50"
    ))?;
    let failures = groups(format!(
        "SELECT json_object('provider',provider,'model',model,'program',program,'failure',failure,'status',status,'count',count(*))
         {filter} AND outcome IN ('failed','unknown') GROUP BY provider,model,program,failure,status
         ORDER BY count(*) DESC,provider,model,program,failure,status LIMIT 20"))?;
    Ok(
        json!({"items":items, "total":total, "outcomes":outcomes, "next":next, "accounts":accounts, "failures":failures}),
    )
}
