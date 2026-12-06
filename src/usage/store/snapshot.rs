//! A read-side copy of the sealed past, so the Usage page's reads stop rescanning
//! hundreds of thousands of SQLite rows for days that no longer change.
//!
//! SQLite stays the only source of truth: nothing here is written to the database
//! and the schema is unchanged. A [`Sealed`] snapshot holds, for every 15-minute
//! bucket that ended more than an hour ago, the rows the Usage page reads there:
//! the proxy rollups, the entrypoint rollup, the filter facets, the speed rollup,
//! the imported entries (with whether a proxy entry matched them, decided when the
//! snapshot was built) and the proxy entries without a price. Names are interned
//! as numbers. A read takes whole sealed buckets from the snapshot and everything
//! later (at most about two hours) from SQLite, into the same accumulators.
//!
//! A snapshot is only trusted while nothing it copied can have changed:
//!
//! - The writer accounts for each of its commits (see [`State::explain`]). A commit
//!   that touched a row before the highest cutoff any snapshot uses or is being
//!   built at (`guard`), or a proxy entry that an imported entry before it shares a
//!   response with, bumps `epoch`; so does any commit whose effect the writer
//!   cannot bound (a custom call that changed more than bookkeeping, retention,
//!   the speed backfill). Live proxy traffic touches only the last hour.
//! - Commits by any other connection (another store, a command-line tool) change
//!   the writer connection's `PRAGMA data_version`, which the writer checks as it
//!   accounts; it bumps `epoch` when it moved.
//! - After accounting, the writer records the sentinel connection's data version
//!   as `explained`. A read trusts a snapshot only when, after its own read
//!   transaction began, the sentinel still reports that version (so every commit
//!   its transaction can see has been accounted for) and the epoch is the one the
//!   snapshot was built at. Anything else reads SQLite directly, exactly as before.
//!
//! A builder raises `guard` before it reads the epoch and starts its transaction,
//! so a commit it misses is accounted for against its cutoff.
use super::*;
use std::{cell::RefCell, collections::HashMap, time::Duration};

/// Buckets newer than this many before the current one are live: an hour.
const LIVE_BUCKETS: i64 = 4;
/// A snapshot this many buckets behind the current cutoff is rebuilt, so the live
/// tail read from SQLite stays at most about two hours.
const REBUILD_AFTER_BUCKETS: i64 = 4;
/// Don't build while the past is still changing: the last bump must be this old.
const QUIET_MS: i64 = 2_000;
/// Above this many rows the snapshot would cost too much memory; reads use SQLite.
pub(super) const MAX_ROWS: usize = 1_000_000;
/// The interned id of a NULL name.
pub(super) const NONE: u32 = u32::MAX;
const CACHE_ENTRIES: usize = 32;
const UNKNOWN: i64 = i64::MIN;

/// Rows kept for each table, before the cutoff.
#[derive(Clone, Copy)]
pub(super) struct Totals {
    pub bucket: i64,
    /// Provider, model, account and client.
    pub dims: [u32; 4],
    /// Observations, partial, missing and pricing_partial.
    pub counts: [u32; 4],
    pub known: [u32; 10],
    pub sums: [i64; 10],
}

impl Totals {
    pub fn counts(&self) -> [i64; 4] {
        self.counts.map(i64::from)
    }
    pub fn known(&self) -> [i64; 10] {
        self.known.map(i64::from)
    }
}

#[derive(Clone, Copy)]
pub(super) struct EntrypointTotals {
    pub entrypoint: u32,
    pub totals: Totals,
}

#[derive(Clone, Copy)]
pub(super) struct Facet {
    pub bucket: i64,
    /// Provider, model, account, client and source.
    pub dims: [u32; 5],
}

#[derive(Clone, Copy)]
pub(super) struct Speed {
    pub bucket: i64,
    pub dims: [u32; 4],
    pub speed: i64,
    /// Calls, timed, output, stream_ms and ttft_ms.
    pub sums: [i64; 5],
}

/// An imported entry, or a proxy entry without a price.
#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub at: i64,
    pub dims: [u32; 4],
    pub source: u32,
    pub entrypoint: u32,
    /// A proxy entry shares its response (imports only).
    pub matched: bool,
    /// An import without a response id.
    pub weak: bool,
    /// 0 complete (or anything else), 1 partial, 2 missing.
    pub completeness: u8,
    pub pricing_partial: bool,
    /// The position in `history::REASONS` of why it has no price; `u8::MAX` when priced.
    pub reason: u8,
    /// Which amounts are known, one bit per metric.
    known: u16,
    amounts: [i64; 10],
}

impl Entry {
    pub fn amounts(&self) -> [Option<i64>; 10] {
        std::array::from_fn(|i| (self.known & (1 << i) != 0).then_some(self.amounts[i]))
    }
    pub fn completeness(&self) -> &'static str {
        match self.completeness {
            1 => "partial",
            2 => "missing",
            _ => "complete",
        }
    }
    pub fn reason(&self) -> Option<&'static str> {
        history::REASONS.get(usize::from(self.reason)).copied()
    }
}

/// The sealed past, built from one read transaction.
pub(super) struct Sealed {
    pub epoch: u64,
    /// Bucket number: everything here is from buckets before it.
    pub cutoff: i64,
    names: Vec<Box<str>>,
    ids: HashMap<Box<str>, u32>,
    pub rollup: Vec<Totals>,
    pub entrypoint_rollup: Vec<EntrypointTotals>,
    pub facets: Vec<Facet>,
    pub speed: Vec<Speed>,
    /// Imported entries, by time.
    pub imports: Vec<Entry>,
    /// Proxy entries without a price, by time.
    pub unpriced: Vec<Entry>,
    /// Buckets of `usage_rollup` and `usage_entrypoint_rollup` holding a sum past 64
    /// bits (stored REAL): reads that include one fall back to SQLite, as before.
    inexact: Vec<i64>,
    inexact_entrypoint: Vec<i64>,
}

/// A filter on one interned name: absent, unknown (matches nothing) or this id.
#[derive(Clone, Copy)]
pub(super) enum Want {
    Any,
    Nothing,
    Id(u32),
}

impl Want {
    pub fn accepts(self, id: u32) -> bool {
        match self {
            Self::Any => true,
            Self::Nothing => false,
            Self::Id(want) => want == id,
        }
    }
}

/// A query's filters as interned ids.
#[derive(Clone, Copy)]
pub(super) struct Filters {
    pub dims: [Want; 4],
    pub source: Want,
    pub entrypoint: Want,
}

impl Filters {
    pub fn dims(&self, dims: &[u32; 4]) -> bool {
        self.dims.iter().zip(dims).all(|(want, id)| want.accepts(*id))
    }
}

/// The rows of a bucket-sorted list in buckets [first, end).
fn buckets<T>(rows: &[T], bucket: impl Fn(&T) -> i64, first: i64, end: i64) -> &[T] {
    let from = rows.partition_point(|r| bucket(r) < first);
    let to = rows.partition_point(|r| bucket(r) < end);
    &rows[from..to.max(from)]
}

impl Sealed {
    pub fn name(&self, id: u32) -> Option<String> {
        self.names.get(id as usize).map(|n| n.to_string())
    }

    pub fn names(&self, dims: &[u32; 4]) -> [Option<String>; 4] {
        dims.map(|id| self.name(id))
    }

    fn want(&self, value: &Option<String>) -> Want {
        match value {
            None => Want::Any,
            Some(v) => self.ids.get(v.as_str()).map_or(Want::Nothing, |id| Want::Id(*id)),
        }
    }

    pub fn filters(&self, q: &Query) -> Filters {
        Filters {
            dims: [self.want(&q.provider), self.want(&q.model), self.want(&q.account), self.want(&q.client)],
            source: self.want(&q.source),
            entrypoint: self.want(&q.entrypoint),
        }
    }

    /// Whether a sum in buckets [first, end) left the 64-bit range.
    pub fn inexact(&self, entrypoint: bool, first: i64, end: i64) -> bool {
        let list = if entrypoint { &self.inexact_entrypoint } else { &self.inexact };
        !buckets(list, |b| *b, first, end).is_empty()
    }

    pub fn rollup(&self, first: i64, end: i64) -> &[Totals] {
        buckets(&self.rollup, |r| r.bucket, first, end)
    }

    pub fn entrypoint_rollup(&self, first: i64, end: i64) -> &[EntrypointTotals] {
        buckets(&self.entrypoint_rollup, |r| r.totals.bucket, first, end)
    }

    pub fn facets(&self, first: i64, end: i64) -> &[Facet] {
        buckets(&self.facets, |r| r.bucket, first, end)
    }

    pub fn speed(&self, first: i64, end: i64) -> &[Speed] {
        buckets(&self.speed, |r| r.bucket, first, end)
    }

    /// Entries with `start <= at < end`.
    pub fn entries(rows: &[Entry], start: i64, end: i64) -> &[Entry] {
        let from = rows.partition_point(|r| r.at < start);
        let to = rows.partition_point(|r| r.at < end);
        &rows[from..to.max(from)]
    }

    /// The end of the sealed past, in milliseconds.
    pub fn cutoff_ms(&self) -> i64 {
        self.cutoff * rollup::BUCKET_MS
    }

    fn build(conn: &Connection, epoch: u64, cutoff: i64) -> Result<Option<Self>> {
        let mut b = Builder::default();
        let mut sealed = Self {
            epoch,
            cutoff,
            names: Vec::new(),
            ids: HashMap::new(),
            rollup: Vec::new(),
            entrypoint_rollup: Vec::new(),
            facets: Vec::new(),
            speed: Vec::new(),
            imports: Vec::new(),
            unpriced: Vec::new(),
            inexact: Vec::new(),
            inexact_entrypoint: Vec::new(),
        };
        b.intern(Some("proxy"));
        let numbers = (0..10).map(|i| format!("k{i}")).chain((0..10).map(|i| format!("s{i}"))).collect::<Vec<_>>();
        // Proxy rollups, with and without an entrypoint. Both are keyed by bucket first.
        for entrypoint in [false, true] {
            let sql = format!(
                "SELECT bucket,provider,model,account_id,client,observations,partial,missing,pricing_partial,{},{} FROM {} WHERE bucket<?1 ORDER BY bucket",
                numbers.join(","),
                if entrypoint { "entrypoint" } else { "NULL" },
                if entrypoint { "usage_entrypoint_rollup" } else { "usage_rollup" }
            );
            let mut statement = conn.prepare(&sql)?;
            let mut rows = statement.query([cutoff])?;
            while let Some(row) = rows.next()? {
                b.row()?;
                let bucket: i64 = row.get(0)?;
                let dims = [b.get(row, 1)?, b.get(row, 2)?, b.get(row, 3)?, b.get(row, 4)?];
                let mut counts = [0_u32; 4];
                for (i, count) in counts.iter_mut().enumerate() {
                    *count = small(row.get(5 + i)?)?;
                }
                let mut known = [0_u32; 10];
                let mut sums = [0_i64; 10];
                let mut exact = true;
                for i in 0..10 {
                    known[i] = small(row.get(9 + i)?)?;
                    match row.get_ref(19 + i)? {
                        rusqlite::types::ValueRef::Integer(n) => sums[i] = n,
                        _ => exact = false,
                    }
                }
                let totals = Totals { bucket, dims, counts, known, sums };
                if entrypoint {
                    let inexact = &mut sealed.inexact_entrypoint;
                    if !exact && inexact.last() != Some(&bucket) {
                        inexact.push(bucket);
                    }
                    let entrypoint = b.get(row, 29)?;
                    sealed.entrypoint_rollup.push(EntrypointTotals { entrypoint, totals });
                } else {
                    if !exact && sealed.inexact.last() != Some(&bucket) {
                        sealed.inexact.push(bucket);
                    }
                    sealed.rollup.push(totals);
                }
            }
        }
        {
            let mut statement = conn.prepare(
                "SELECT bucket,provider,model,account_id,client,source FROM usage_facets WHERE bucket<?1 ORDER BY bucket",
            )?;
            let mut rows = statement.query([cutoff])?;
            while let Some(row) = rows.next()? {
                b.row()?;
                let dims = [b.get(row, 1)?, b.get(row, 2)?, b.get(row, 3)?, b.get(row, 4)?, b.get(row, 5)?];
                sealed.facets.push(Facet { bucket: row.get(0)?, dims });
            }
        }
        {
            let mut statement = conn.prepare(
                "SELECT bucket,provider,model,account_id,client,speed,calls,timed,output,stream_ms,ttft_ms
                 FROM usage_speed_rollup WHERE bucket<?1 ORDER BY bucket",
            )?;
            let mut rows = statement.query([cutoff])?;
            while let Some(row) = rows.next()? {
                b.row()?;
                let dims = [b.get(row, 1)?, b.get(row, 2)?, b.get(row, 3)?, b.get(row, 4)?];
                let mut sums = [0_i64; 5];
                for (i, sum) in sums.iter_mut().enumerate() {
                    *sum = row.get(6 + i)?;
                }
                sealed.speed.push(Speed { bucket: row.get(0)?, dims, speed: row.get(5)?, sums });
            }
        }
        let cutoff_ms = cutoff.saturating_mul(rollup::BUCKET_MS);
        let client = dimension("client_id", "o");
        let amounts = rollup::AMOUNTS.map(|c| format!("o.{c}")).join(",");
        let entrypoint = rollup::entrypoint_of("o");
        // Imported entries, with the summary's match decided once, here.
        {
            let matched = history::proxy_matched(conn, "o")?;
            let mut statement = conn.prepare(&format!(
                "SELECT o.event_at_ms,{matched},COALESCE(o.response_id,'')='',o.provider,o.model,o.account_id,{client},o.source,
                   {entrypoint},o.completeness,o.pricing_partial,o.pricing_basis,{amounts}
                 FROM usage_entries o INDEXED BY usage_entries_imported WHERE o.source<>'proxy' AND o.event_at_ms<?1
                 ORDER BY o.event_at_ms"
            ))?;
            let mut rows = statement.query([cutoff_ms])?;
            while let Some(row) = rows.next()? {
                b.row()?;
                let entry = b.entry(row, row.get(1)?, row.get(2)?)?;
                sealed.imports.push(entry);
            }
        }
        // Proxy entries without a price, for their unpriced reasons.
        {
            let mut statement = conn.prepare(&format!(
                "SELECT o.event_at_ms,0,0,o.provider,o.model,o.account_id,{client},o.source,
                   {entrypoint},o.completeness,o.pricing_partial,o.pricing_basis,{amounts}
                 FROM usage_entries o WHERE o.cost_nanos IS NULL AND o.source='proxy' AND o.event_at_ms<?1
                 ORDER BY o.event_at_ms"
            ))?;
            let mut rows = statement.query([cutoff_ms])?;
            while let Some(row) = rows.next()? {
                b.row()?;
                let entry = b.entry(row, false, false)?;
                sealed.unpriced.push(entry);
            }
        }
        if b.rows > MAX_ROWS {
            return Ok(None);
        }
        sealed.names = b.names;
        sealed.ids = b.ids;
        Ok(Some(sealed))
    }
}

fn small(n: i64) -> Result<u32> {
    u32::try_from(n).map_err(|_| anyhow!("usage rollup count out of range for the snapshot"))
}

#[derive(Default)]
struct Builder {
    names: Vec<Box<str>>,
    ids: HashMap<Box<str>, u32>,
    rows: usize,
}

impl Builder {
    fn row(&mut self) -> Result<()> {
        self.rows += 1;
        if self.rows > MAX_ROWS {
            bail!("usage snapshot row limit");
        }
        if self.rows.is_multiple_of(4096) {
            read::check()?;
        }
        Ok(())
    }

    fn intern(&mut self, name: Option<&str>) -> u32 {
        let Some(name) = name else { return NONE };
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.into());
        self.ids.insert(name.into(), id);
        id
    }

    fn get(&mut self, row: &rusqlite::Row<'_>, i: usize) -> Result<u32> {
        let name = match row.get_ref(i)? {
            rusqlite::types::ValueRef::Null => None,
            value => Some(value.as_str()?),
        };
        Ok(self.intern(name))
    }

    /// Columns: time, matched, weak, provider, model, account, client, source,
    /// entrypoint, completeness, pricing_partial, pricing_basis, then the amounts.
    fn entry(&mut self, row: &rusqlite::Row<'_>, matched: bool, weak: bool) -> Result<Entry> {
        let mut known = 0_u16;
        let mut amounts = [0_i64; 10];
        for (i, amount) in amounts.iter_mut().enumerate() {
            if let Some(n) = row.get::<_, Option<i64>>(12 + i)? {
                known |= 1 << i;
                *amount = n;
            }
        }
        let completeness = match row.get_ref(9)?.as_str()? {
            "partial" => 1,
            "missing" => 2,
            _ => 0,
        };
        let reason = if known & 1 == 0 {
            let tokens = [1, 2, 3, 6].map(|i| (known & (1 << i) != 0).then_some(amounts[i]));
            let reason = history::unpriced_reason(tokens, row.get_ref(11)?.as_str()?);
            history::REASONS.iter().position(|r| *r == reason).unwrap_or(history::REASONS.len() - 1) as u8
        } else {
            u8::MAX
        };
        Ok(Entry {
            at: row.get(0)?,
            dims: [self.get(row, 3)?, self.get(row, 4)?, self.get(row, 5)?, self.get(row, 6)?],
            source: self.get(row, 7)?,
            entrypoint: self.get(row, 8)?,
            matched,
            weak,
            completeness,
            pricing_partial: row.get::<_, Option<i64>>(10)? == Some(1),
            reason,
            known,
            amounts,
        })
    }
}

/// Snapshot validity, the sentinel connection and the result cache, shared by every
/// handle of one store and its writer.
pub(super) struct State {
    path: Arc<PathBuf>,
    epoch: AtomicU64,
    /// The highest cutoff (ms) a snapshot uses or is being built at.
    guard: AtomicI64,
    /// The sentinel data version the writer last accounted for.
    explained: AtomicI64,
    /// The writer connection's own data version at its last check.
    writer_version: AtomicI64,
    last_bump_ms: AtomicI64,
    closed: AtomicBool,
    sentinel: parking_lot::Mutex<Option<Connection>>,
    current: parking_lot::Mutex<Option<Arc<Sealed>>>,
    building: parking_lot::Mutex<()>,
    cache: parking_lot::Mutex<Vec<(Key, Value)>>,
}

#[derive(PartialEq, Eq)]
struct Key {
    epoch: u64,
    version: i64,
    query: String,
}

impl State {
    pub fn new(path: &Path) -> Self {
        Self {
            path: Arc::new(path.to_path_buf()),
            epoch: AtomicU64::new(0),
            guard: AtomicI64::new(i64::MIN),
            explained: AtomicI64::new(UNKNOWN),
            writer_version: AtomicI64::new(UNKNOWN),
            last_bump_ms: AtomicI64::new(i64::MIN),
            closed: AtomicBool::new(false),
            sentinel: parking_lot::Mutex::new(None),
            current: parking_lot::Mutex::new(None),
            building: parking_lot::Mutex::new(()),
            cache: parking_lot::Mutex::new(Vec::new()),
        }
    }

    fn bump(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.last_bump_ms.store(Utc::now().timestamp_millis(), Ordering::SeqCst);
    }

    /// The sentinel connection's data version; None once closed or on any failure.
    fn data_version(&self) -> Option<i64> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let mut sentinel = self.sentinel.lock();
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        if sentinel.is_none() {
            let conn = Connection::open_with_flags(
                self.path.as_path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()?;
            conn.busy_timeout(Duration::from_millis(100)).ok()?;
            *sentinel = Some(conn);
        }
        let version = sentinel.as_ref()?.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0));
        match version {
            Ok(version) => Some(version),
            Err(_) => {
                *sentinel = None;
                None
            }
        }
    }

    /// The writer accounts for its commits so far. `affected_from` is the earliest
    /// time a commit since the last call touched, `i64::MIN` when unknown, None
    /// when it touched nothing a snapshot holds.
    pub fn explain(&self, conn: &Connection, affected_from: Option<i64>) {
        // The sentinel first: a commit by another connection after this point is
        // then either seen by the writer's check below or not yet explained.
        let version = self.data_version();
        match conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0)) {
            Ok(own) => {
                if self.writer_version.swap(own, Ordering::SeqCst) != own {
                    self.bump();
                }
            }
            Err(_) => self.bump(),
        }
        if affected_from.is_some_and(|at| at < self.guard.load(Ordering::SeqCst)) {
            self.bump();
        }
        self.explained.store(version.unwrap_or(UNKNOWN), Ordering::SeqCst);
    }

    /// Drops the sentinel, the snapshot and the cache; nothing is kept afterwards.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.explained.store(UNKNOWN, Ordering::SeqCst);
        *self.sentinel.lock() = None;
        *self.current.lock() = None;
        self.cache.lock().clear();
    }

    /// After the caller's read transaction began: every commit it can see is
    /// accounted for and none of them changed the sealed past of `sealed`.
    fn trusted(&self, sealed: &Sealed) -> bool {
        let Some(version) = self.data_version() else { return false };
        let explained = self.explained.load(Ordering::SeqCst);
        version != UNKNOWN && version == explained && self.epoch.load(Ordering::SeqCst) == sealed.epoch
    }

    /// A snapshot this read can use, built now when none is current. The caller's
    /// read transaction is restarted for a build, which then serves the whole read.
    fn usable(&self, conn: &mut Connection) -> Result<Option<Arc<Sealed>>> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        // Start this read's transaction before checking anything.
        conn.query_row("SELECT COUNT(*) FROM usage_meta", [], |r| r.get::<_, i64>(0))?;
        let now = Utc::now().timestamp_millis();
        let cutoff = now.div_euclid(rollup::BUCKET_MS) - LIVE_BUCKETS;
        let current = self.current.lock().clone();
        if let Some(sealed) = current.filter(|s| cutoff - s.cutoff < REBUILD_AFTER_BUCKETS)
            && self.trusted(&sealed)
        {
            return Ok(Some(sealed));
        }
        if now.saturating_sub(self.last_bump_ms.load(Ordering::SeqCst)) < QUIET_MS {
            return Ok(None);
        }
        // One build at a time; reads meanwhile use SQLite.
        let Some(_building) = self.building.try_lock() else { return Ok(None) };
        self.guard.fetch_max(cutoff.saturating_mul(rollup::BUCKET_MS), Ordering::SeqCst);
        let epoch = self.epoch.load(Ordering::SeqCst);
        conn.execute_batch("ROLLBACK; BEGIN;")?;
        conn.query_row("SELECT COUNT(*) FROM usage_meta", [], |r| r.get::<_, i64>(0))?;
        let built = match Sealed::build(conn, epoch, cutoff) {
            Ok(Some(built)) => Arc::new(built),
            Ok(None) => return Ok(None),
            Err(e) => {
                read::check()?;
                if interrupted(&e) {
                    return Err(e);
                }
                tracing::debug!("usage snapshot unavailable, reading SQLite: {e:#}");
                return Ok(None);
            }
        };
        if self.closed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        *self.current.lock() = Some(built.clone());
        Ok(self.trusted(&built).then_some(built))
    }
}

fn interrupted(error: &anyhow::Error) -> bool {
    error.chain().filter_map(|e| e.downcast_ref::<rusqlite::Error>()).any(|e| {
        matches!(
            e.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted | rusqlite::ErrorCode::DatabaseBusy)
        )
    })
}

/// Answers a Usage page read: from the result cache when the database is unchanged,
/// else from the snapshot and SQLite, else from SQLite alone (`plain`).
pub(super) fn answer(
    conn: &mut Connection,
    state: Option<&State>,
    endpoint: &str,
    q: &Query,
    sealed_read: impl FnOnce(&Connection, &Sealed) -> Result<Option<Value>>,
    plain: impl FnOnce(&Connection) -> Result<Value>,
) -> Result<Value> {
    let Some(state) = state else { return plain(&*conn) };
    // An invalid query fails exactly as the plain read would.
    let r = match range(q) {
        Ok(r) => r,
        Err(_) => return plain(&*conn),
    };
    // Sampled before this read's transaction starts: a commit after it changes the
    // version, so a cached result is never older than its key says.
    let epoch = state.epoch.load(Ordering::SeqCst);
    let key = state.data_version().map(|version| Key {
        epoch,
        version,
        query: serde_json::to_string(&(
            endpoint,
            r.start,
            r.end,
            r.tz.to_string(),
            [&q.provider, &q.model, &q.account, &q.client, &q.entrypoint, &q.source],
            [&q.group_by, &q.view, &q.stack],
            [q.limit, q.offset],
        ))
        .unwrap_or_default(),
    });
    if let Some(key) = &key {
        let mut cache = state.cache.lock();
        if let Some(i) = cache.iter().position(|(k, _)| k == key) {
            let entry = cache.remove(i);
            let value = entry.1.clone();
            cache.push(entry);
            return Ok(value);
        }
    }
    let value = match state.usable(conn)? {
        Some(sealed) => match sealed_read(&*conn, &sealed)? {
            Some(value) => value,
            None => plain(&*conn)?,
        },
        None => plain(&*conn)?,
    };
    if let Some(key) = key
        && !state.closed.load(Ordering::SeqCst)
    {
        let mut cache = state.cache.lock();
        // Results of an older database state can never be asked for again.
        cache.retain(|(k, _)| k.epoch == key.epoch && k.version == key.version);
        if cache.len() >= CACHE_ENTRIES {
            cache.remove(0);
        }
        cache.push((key, value.clone()));
    }
    Ok(value)
}

// What the writer changed while running one batch or call. Only the writer thread
// tracks; its connection's update hook reports each changed row of a rowid table.
#[derive(Default)]
struct Track {
    active: bool,
    /// Inside `insert_batch`, whose effect is measured exactly instead.
    batch_depth: u32,
    hooked: u64,
    /// A row changed in a table that can hold the sealed past.
    harmful: bool,
    excused_changes: u64,
    excused_hooked: u64,
    earliest: Option<i64>,
}

thread_local! {
    static TRACK: RefCell<Track> = RefCell::new(Track::default());
}

/// Tables whose rows never reach a snapshot: bookkeeping, settings and documents.
fn harmless(table: &str) -> bool {
    matches!(
        table,
        "usage_meta"
            | "usage_writer_sessions"
            | "usage_dictionaries"
            | "usage_import_roots"
            | "usage_import_checkpoints"
            | "usage_collectors"
            | "usage_collector_outbox"
            | "usage_collector_local_meta"
            | "usage_collector_batches"
            | "usage_collector_quota"
            | "usage_client_totals"
    )
}

/// Reports every changed row of a rowid table on the writer connection.
pub(super) fn install_hook(conn: &mut Connection) -> Result<()> {
    conn.update_hook(Some(|_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
        TRACK.with(|t| {
            let mut t = t.borrow_mut();
            if t.active {
                let outside = t.batch_depth == 0;
                t.hooked += 1;
                if outside && !harmless(table) {
                    t.harmful = true;
                }
            }
        });
    }))?;
    Ok(())
}

fn schema_version(conn: &Connection) -> Option<i64> {
    conn.query_row("PRAGMA schema_version", [], |r| r.get(0)).ok()
}

/// Runs one writer command and accounts for what it committed.
pub(super) fn tracked<R>(conn: &mut Connection, state: Option<&State>, f: impl FnOnce(&mut Connection) -> R) -> R {
    let Some(state) = state else { return f(conn) };
    let changes = conn.total_changes();
    let schema = schema_version(conn);
    TRACK.with(|t| *t.borrow_mut() = Track { active: true, ..Track::default() });
    let result = f(conn);
    let track = TRACK.with(|t| std::mem::take(&mut *t.borrow_mut()));
    let changed = conn.total_changes().wrapping_sub(changes);
    let schema_changed = schema_version(conn) != schema || schema.is_none();
    let affected = if changed == 0 && !schema_changed {
        None
    } else if schema_changed
        || track.harmful
        // Changes the hook never saw (WITHOUT ROWID tables, truncation) are unbounded.
        || changed.checked_sub(track.excused_changes) != track.hooked.checked_sub(track.excused_hooked)
    {
        Some(i64::MIN)
    } else {
        track.earliest
    };
    state.explain(conn, affected);
    result
}

/// `insert_batch`'s own accounting: its changes are excused from the generic rule
/// and replaced by the earliest time it touched, which it measures itself.
pub(super) fn excused<T>(
    conn: &mut Connection,
    f: impl FnOnce(&mut Connection) -> Result<(T, Option<i64>)>,
) -> Result<T> {
    let active = TRACK.with(|t| t.borrow().active);
    if !active {
        return f(conn).map(|(value, _)| value);
    }
    let changes = conn.total_changes();
    let hooked = TRACK.with(|t| {
        let mut t = t.borrow_mut();
        t.batch_depth += 1;
        t.hooked
    });
    let result = f(conn);
    let changed = conn.total_changes().wrapping_sub(changes);
    let at = result.as_ref().ok().and_then(|(_, at)| *at);
    TRACK.with(|t| {
        let mut t = t.borrow_mut();
        let newly = t.hooked.wrapping_sub(hooked);
        let earliest = match (t.earliest, at) {
            (Some(e), Some(at)) => Some(e.min(at)),
            (e, at) => e.or(at),
        };
        t.batch_depth -= 1;
        t.excused_changes += changed;
        t.excused_hooked += newly;
        t.earliest = earliest;
    });
    result.map(|(value, _)| value)
}

#[cfg(test)]
impl State {
    pub(super) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }
    pub(super) fn current(&self) -> Option<Arc<Sealed>> {
        self.current.lock().clone()
    }
    /// Lets a test build at once after writes.
    pub(super) fn settle(&self) {
        self.last_bump_ms.store(i64::MIN, Ordering::SeqCst);
    }
}

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;
