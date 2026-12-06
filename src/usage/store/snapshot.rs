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
//! later (at most about two hours) from SQLite, into the same accumulators. Reads
//! aggregate by interned id and look a name up once per group they return. The
//! observations page counts its sealed buckets here too (the facets rollup counts
//! every stored record), so only its rows themselves come from SQLite.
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
use std::{
    cell::RefCell,
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
    time::Duration,
};

/// Buckets newer than this many before the current one are live: an hour.
const LIVE_BUCKETS: i64 = 4;
/// A snapshot this many buckets behind the current cutoff is rebuilt, so the live
/// tail read from SQLite stays at most about two hours.
const REBUILD_AFTER_BUCKETS: i64 = 4;
/// Don't build while the past is still changing: the last bump must be this old.
/// The writer's first accounting after startup is not a change and starts no wait,
/// so a freshly started server builds on its first read.
const QUIET_MS: i64 = 2_000;
/// Above this many rows or bytes the snapshot would cost too much memory; reads use SQLite.
pub(super) const MAX_ROWS: usize = 1_000_000;
/// Default byte budget for the in-memory sealed snapshot (96 MiB). Override with
/// `FUSEBOX_USAGE_SNAPSHOT_MAX_MB` (`0` disables the snapshot and reads SQLite directly).
const DEFAULT_MAX_BYTES: usize = 96 << 20;
/// After a build exceeds the row or byte budget, skip rebuilds for this long unless
/// the epoch moves (e.g. after retention purge).
const OVERSIZED_COOLDOWN_MS: i64 = 5 * 60 * 1_000;
/// The interned id of a NULL name.
pub(super) const NONE: u32 = u32::MAX;
/// The interned id of the source `proxy`, always interned first.
pub(super) const PROXY: u32 = 0;
const CACHE_ENTRIES: usize = 4;
const MAX_CACHE_BYTES: usize = 4 << 20;
const UNKNOWN: i64 = i64::MIN;

fn snapshot_max_bytes() -> usize {
    std::env::var("FUSEBOX_USAGE_SNAPSHOT_MAX_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(DEFAULT_MAX_BYTES, |mb| mb.saturating_mul(1 << 20))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct SentinelStamp {
    pub generation: u64,
    pub version: i64,
}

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
    /// How many stored records (`usage_observations`) the row counts.
    pub observations: u32,
}

/// A fast hasher for the small integer keys of snapshot aggregation (interned ids,
/// days, buckets). Not for anything an outsider chooses: no flooding protection.
#[derive(Default, Clone, Copy)]
pub(super) struct Fx(u64);

impl Fx {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for Fx {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_le_bytes(*word));
        }
        if !rest.is_empty() {
            let mut word = [0_u8; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.add(u64::from(n));
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.add(u64::from(n));
    }
    #[inline]
    fn write_i32(&mut self, n: i32) {
        self.add(n as u32 as u64);
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        self.add(n);
    }
    #[inline]
    fn write_i64(&mut self, n: i64) {
        self.add(n as u64);
    }
    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }
}

/// A map keyed by interned ids, days or buckets.
pub(super) type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;
pub(super) type FastSet<K> = std::collections::HashSet<K, BuildHasherDefault<Fx>>;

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
}

/// The sealed past, built from one read transaction.
pub(super) struct Sealed {
    pub epoch: u64,
    /// Upper bound on the sentinel data version seen when this snapshot was built.
    built_at: SentinelStamp,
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

    /// The interned name, borrowed; None for [`NONE`].
    pub fn name_str(&self, id: u32) -> Option<&str> {
        self.names.get(id as usize).map(|n| &**n)
    }

    /// How many names are interned: every id but [`NONE`] is below it.
    pub fn name_count(&self) -> usize {
        self.names.len()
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

    /// `SELECT COUNT(*)` of the raw observations page over whole sealed buckets
    /// [first, end): every stored record, counted by the facets rollup. Not for a
    /// read filtered by entrypoint, which the facets don't know.
    pub fn count_raw(&self, want: &Filters, first: i64, end: i64) -> Result<i64> {
        let mut total = 0_i64;
        for (i, row) in self.facets(first, end).iter().enumerate() {
            if i.is_multiple_of(4096) {
                read::check()?;
            }
            let dims = [row.dims[0], row.dims[1], row.dims[2], row.dims[3]];
            if want.dims(&dims) && want.source.accepts(row.dims[4]) {
                total += i64::from(row.observations);
            }
        }
        Ok(total)
    }

    /// `SELECT COUNT(*)` of the combined observations page over whole sealed buckets
    /// [first, end): the proxy entries (from the rollup, or the entrypoint rollup for
    /// one entrypoint) and the imported entries no proxy entry matched.
    pub fn count_combined(&self, want: &Filters, entrypoint: bool, first: i64, end: i64) -> Result<i64> {
        let mut total = 0_i64;
        // Proxy entries have source 'proxy', interned first.
        if want.source.accepts(PROXY) {
            if entrypoint {
                for (i, row) in self.entrypoint_rollup(first, end).iter().enumerate() {
                    if i.is_multiple_of(4096) {
                        read::check()?;
                    }
                    if want.entrypoint.accepts(row.entrypoint) && want.dims(&row.totals.dims) {
                        total += i64::from(row.totals.counts[0]);
                    }
                }
            } else {
                for (i, row) in self.rollup(first, end).iter().enumerate() {
                    if i.is_multiple_of(4096) {
                        read::check()?;
                    }
                    if want.dims(&row.dims) {
                        total += i64::from(row.counts[0]);
                    }
                }
            }
        }
        let (from, to) = (first.saturating_mul(rollup::BUCKET_MS), end.saturating_mul(rollup::BUCKET_MS));
        for (i, row) in Self::entries(&self.imports, from, to).iter().enumerate() {
            if i.is_multiple_of(4096) {
                read::check()?;
            }
            if !row.matched
                && want.dims(&row.dims)
                && want.source.accepts(row.source)
                && want.entrypoint.accepts(row.entrypoint)
            {
                total += 1;
            }
        }
        Ok(total)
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

    fn build(conn: &Connection, epoch: u64, cutoff: i64, max_bytes: usize) -> Result<Build> {
        let mut b = Builder::new(max_bytes);
        let mut sealed = Self {
            epoch,
            built_at: SentinelStamp { generation: 0, version: UNKNOWN },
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
        let proxy = b.intern(Some("proxy"));
        debug_assert_eq!(proxy, PROXY);
        let numbers = (0..10).map(|i| format!("k{i}")).chain((0..10).map(|i| format!("s{i}"))).collect::<Vec<_>>();
        // Proxy rollups, with and without an entrypoint. Both are keyed by bucket first.
        for entrypoint in [false, true] {
            let sql = format!(
                "SELECT bucket,provider,model,account_id,client,observations,partial,missing,pricing_partial,{},{} FROM {} WHERE bucket<?1 ORDER BY bucket",
                numbers.join(","),
                if entrypoint { "entrypoint" } else { "NULL" },
                if entrypoint { "usage_entrypoint_rollup" } else { "usage_rollup" }
            );
            let row_bytes =
                if entrypoint { std::mem::size_of::<EntrypointTotals>() } else { std::mem::size_of::<Totals>() };
            let mut statement = conn.prepare(&sql)?;
            let mut rows = statement.query([cutoff])?;
            while let Some(row) = rows.next()? {
                if !b.row(row_bytes)? {
                    return Ok(Build::TooLarge);
                }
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
                "SELECT bucket,provider,model,account_id,client,source,observations FROM usage_facets WHERE bucket<?1 ORDER BY bucket",
            )?;
            let mut rows = statement.query([cutoff])?;
            while let Some(row) = rows.next()? {
                if !b.row(std::mem::size_of::<Facet>())? {
                    return Ok(Build::TooLarge);
                }
                let dims = [b.get(row, 1)?, b.get(row, 2)?, b.get(row, 3)?, b.get(row, 4)?, b.get(row, 5)?];
                let observations = small(row.get(6)?)?;
                sealed.facets.push(Facet { bucket: row.get(0)?, dims, observations });
            }
        }
        {
            let mut statement = conn.prepare(
                "SELECT bucket,provider,model,account_id,client,speed,calls,timed,output,stream_ms,ttft_ms
                 FROM usage_speed_rollup WHERE bucket<?1 ORDER BY bucket",
            )?;
            let mut rows = statement.query([cutoff])?;
            while let Some(row) = rows.next()? {
                if !b.row(std::mem::size_of::<Speed>())? {
                    return Ok(Build::TooLarge);
                }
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
                if !b.row(std::mem::size_of::<Entry>())? {
                    return Ok(Build::TooLarge);
                }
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
                if !b.row(std::mem::size_of::<Entry>())? {
                    return Ok(Build::TooLarge);
                }
                let entry = b.entry(row, false, false)?;
                sealed.unpriced.push(entry);
            }
        }
        if b.rows > MAX_ROWS || b.bytes > b.max_bytes {
            return Ok(Build::TooLarge);
        }
        sealed.names = b.names;
        sealed.ids = b.ids;
        // Kept for as long as the snapshot is current: give back the growth slack.
        sealed.names.shrink_to_fit();
        sealed.ids.shrink_to_fit();
        sealed.rollup.shrink_to_fit();
        sealed.entrypoint_rollup.shrink_to_fit();
        sealed.facets.shrink_to_fit();
        sealed.speed.shrink_to_fit();
        sealed.imports.shrink_to_fit();
        sealed.unpriced.shrink_to_fit();
        sealed.inexact.shrink_to_fit();
        sealed.inexact_entrypoint.shrink_to_fit();
        Ok(Build::Built(Box::new(sealed)))
    }
}

enum Build {
    Built(Box<Sealed>),
    TooLarge,
}

enum Reuse {
    Use(Arc<Sealed>),
    SkipRebuild,
    Rebuild,
}

fn small(n: i64) -> Result<u32> {
    u32::try_from(n).map_err(|_| anyhow!("usage rollup count out of range for the snapshot"))
}

struct Builder {
    names: Vec<Box<str>>,
    ids: HashMap<Box<str>, u32>,
    rows: usize,
    bytes: usize,
    max_bytes: usize,
}

impl Builder {
    fn new(max_bytes: usize) -> Self {
        Self { names: Vec::new(), ids: HashMap::new(), rows: 0, bytes: 0, max_bytes }
    }

    fn row(&mut self, row_bytes: usize) -> Result<bool> {
        self.rows += 1;
        self.bytes = self.bytes.saturating_add(row_bytes);
        if self.rows > MAX_ROWS || self.bytes > self.max_bytes {
            return Ok(false);
        }
        if self.rows.is_multiple_of(4096) {
            read::check()?;
        }
        Ok(true)
    }

    fn intern(&mut self, name: Option<&str>) -> u32 {
        let Some(name) = name else { return NONE };
        if let Some(id) = self.ids.get(name) {
            return *id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.into());
        self.ids.insert(name.into(), id);
        self.bytes = self.bytes.saturating_add(name.len() * 2 + 64);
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

struct Sentinel {
    conn: Option<Connection>,
    generation: u64,
}

#[derive(Default)]
struct Cache {
    entries: Vec<(Key, Value, usize)>,
    bytes: usize,
}

fn estimate_value_bytes(v: &Value) -> usize {
    let base = std::mem::size_of::<Value>();
    match v {
        Value::String(s) => base + s.len(),
        Value::Array(items) => base + items.iter().map(estimate_value_bytes).sum::<usize>(),
        Value::Object(map) => base + map.iter().map(|(k, val)| k.len() + 32 + estimate_value_bytes(val)).sum::<usize>(),
        _ => base,
    }
}

impl Cache {
    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    fn get(&mut self, key: &Key) -> Option<Value> {
        let i = self.entries.iter().position(|(k, _, _)| k == key)?;
        let entry = self.entries.remove(i);
        let value = entry.1.clone();
        self.entries.push(entry);
        Some(value)
    }

    fn insert(&mut self, key: Key, value: &Value) {
        let size = estimate_value_bytes(value);
        if size > MAX_CACHE_BYTES {
            return;
        }
        // Never let a slower read overwrite or evict entries for a newer database state.
        let newer_present = self.entries.iter().any(|(k, _, _)| {
            (k.epoch, k.stamp.generation, k.stamp.version) > (key.epoch, key.stamp.generation, key.stamp.version)
        });
        if newer_present {
            return;
        }
        let mut retained_bytes = 0usize;
        self.entries.retain(|(k, _, sz)| {
            let keep = k.epoch == key.epoch && k.stamp == key.stamp && k.query != key.query;
            if keep {
                retained_bytes += *sz;
            }
            keep
        });
        self.bytes = retained_bytes;
        while !self.entries.is_empty() && (self.entries.len() >= CACHE_ENTRIES || self.bytes + size > MAX_CACHE_BYTES) {
            let (_, _, old_size) = self.entries.remove(0);
            self.bytes = self.bytes.saturating_sub(old_size);
        }
        self.bytes += size;
        self.entries.push((key, value.clone(), size));
    }
}

/// Snapshot validity, the sentinel connection and the result cache, shared by every
/// handle of one store and its writer.
pub(super) struct State {
    path: Arc<PathBuf>,
    epoch: AtomicU64,
    /// The highest cutoff (ms) a snapshot uses or is being built at.
    guard: AtomicI64,
    /// The sentinel stamp (connection generation + data version) the writer last accounted for.
    explained: parking_lot::Mutex<Option<SentinelStamp>>,
    /// The writer connection's own data version at its last check.
    writer_version: AtomicI64,
    last_bump_ms: AtomicI64,
    closed: AtomicBool,
    max_bytes: usize,
    sentinel: parking_lot::Mutex<Sentinel>,
    current: parking_lot::Mutex<Option<Arc<Sealed>>>,
    building: parking_lot::Mutex<()>,
    /// `(epoch, retry_after_ms)` recorded when a build exceeded `MAX_ROWS` or `max_bytes`.
    oversized: parking_lot::Mutex<Option<(u64, i64)>>,
    cache: parking_lot::Mutex<Cache>,
}

#[derive(PartialEq, Eq)]
struct Key {
    epoch: u64,
    stamp: SentinelStamp,
    query: String,
}

impl State {
    pub fn new(path: &Path) -> Self {
        Self::with_max_bytes(path, snapshot_max_bytes())
    }

    pub(super) fn with_max_bytes(path: &Path, max_bytes: usize) -> Self {
        Self {
            path: Arc::new(path.to_path_buf()),
            epoch: AtomicU64::new(0),
            guard: AtomicI64::new(i64::MIN),
            explained: parking_lot::Mutex::new(None),
            writer_version: AtomicI64::new(UNKNOWN),
            last_bump_ms: AtomicI64::new(i64::MIN),
            closed: AtomicBool::new(false),
            max_bytes,
            sentinel: parking_lot::Mutex::new(Sentinel { conn: None, generation: 0 }),
            current: parking_lot::Mutex::new(None),
            building: parking_lot::Mutex::new(()),
            oversized: parking_lot::Mutex::new(None),
            cache: parking_lot::Mutex::new(Cache::default()),
        }
    }

    fn bump(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.last_bump_ms.store(Utc::now().timestamp_millis(), Ordering::SeqCst);
    }

    /// The sentinel connection's generation and data version; None once closed or on any failure.
    /// Dropping or reopening the sentinel always advances `gen` so a fresh SQLite connection
    /// restarting `PRAGMA data_version` at `1` can never match an older stamp.
    fn data_version(&self) -> Option<SentinelStamp> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let mut reset = false;
        let result = {
            let mut sentinel = self.sentinel.lock();
            if self.closed.load(Ordering::SeqCst) {
                return None;
            }
            if sentinel.conn.is_none() {
                let conn = Connection::open_with_flags(
                    self.path.as_path(),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .ok()?;
                conn.busy_timeout(Duration::from_millis(100)).ok()?;
                sentinel.generation = sentinel.generation.wrapping_add(1);
                sentinel.conn = Some(conn);
            }
            let generation = sentinel.generation;
            let version = sentinel.conn.as_ref()?.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0));
            match version {
                Ok(version) => Some(SentinelStamp { generation, version }),
                Err(_) => {
                    sentinel.conn = None;
                    sentinel.generation = sentinel.generation.wrapping_add(1);
                    reset = true;
                    None
                }
            }
        };
        if reset {
            *self.explained.lock() = None;
            *self.current.lock() = None;
            self.cache.lock().clear();
        }
        result
    }

    /// The writer accounts for its commits so far. `affected_from` is the earliest
    /// time a commit since the last call touched, `i64::MIN` when unknown, None
    /// when it touched nothing a snapshot holds.
    pub fn explain(&self, conn: &Connection, affected_from: Option<i64>) {
        // The sentinel first: a commit by another connection after this point is
        // then either seen by the writer's check below or not yet explained.
        let version = self.data_version();
        match conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0)) {
            Ok(own) => match self.writer_version.swap(own, Ordering::SeqCst) {
                same if same == own => {}
                // The writer's first check only sets its baseline: a snapshot built
                // before it is still dropped (the epoch moves), but nothing is known
                // to be changing, so the next read builds at once.
                UNKNOWN => {
                    self.epoch.fetch_add(1, Ordering::SeqCst);
                }
                _ => self.bump(),
            },
            Err(_) => self.bump(),
        }
        if affected_from.is_some_and(|at| at < self.guard.load(Ordering::SeqCst)) {
            self.bump();
        }
        *self.explained.lock() = version;
    }

    /// Drops the sentinel, the snapshot and the cache; nothing is kept afterwards.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        *self.explained.lock() = None;
        {
            let mut sentinel = self.sentinel.lock();
            sentinel.conn = None;
            sentinel.generation = sentinel.generation.wrapping_add(1);
        }
        *self.current.lock() = None;
        *self.oversized.lock() = None;
        self.cache.lock().clear();
    }

    /// After the caller's read transaction began: every commit it can see is
    /// accounted for and none of them changed the sealed past of `sealed`.
    fn trusted(&self, sealed: &Sealed) -> bool {
        let Some(stamp) = self.data_version() else { return false };
        let explained = *self.explained.lock();
        explained == Some(stamp)
            && self.epoch.load(Ordering::SeqCst) == sealed.epoch
            && sealed.built_at.generation == stamp.generation
    }

    /// A snapshot this read can use, built now when none is current. The caller's
    /// read transaction is restarted for a build, which then serves the whole read.
    pub(super) fn usable(&self, conn: &mut Connection) -> Result<Option<Arc<Sealed>>> {
        if self.closed.load(Ordering::SeqCst) || self.max_bytes == 0 {
            return Ok(None);
        }
        // Sample before this read's transaction starts: any snapshot whose `built_at`
        // is `<= reader_floor` (on the same sentinel generation) cannot include writes
        // newer than this read's SQLite tail.
        let reader_floor = self.data_version();
        self.usable_with_floor(conn, reader_floor)
    }

    fn try_reuse_current(&self, cutoff: i64, epoch_now: u64, reader_floor: Option<SentinelStamp>) -> Reuse {
        // Clone and drop the `current` mutex guard before calling `trusted()` or
        // `data_version()`, whose sentinel-reset path also locks `current`.
        let current = self.current.lock().clone();
        let Some(sealed) = current.filter(|s| cutoff - s.cutoff < REBUILD_AFTER_BUCKETS && s.epoch == epoch_now) else {
            return Reuse::Rebuild;
        };
        if self.trusted(&sealed) {
            let not_newer_than_reader = reader_floor
                .is_some_and(|rf| rf.generation == sealed.built_at.generation && sealed.built_at.version <= rf.version);
            return if not_newer_than_reader { Reuse::Use(sealed) } else { Reuse::SkipRebuild };
        }
        // If the current snapshot matches this epoch/cutoff and sentinel generation,
        // only the writer's `explain()` hasn't caught up yet; read SQLite rather
        // than discarding and rebuilding a good snapshot.
        if self.data_version().is_some_and(|stamp| stamp.generation == sealed.built_at.generation) {
            Reuse::SkipRebuild
        } else {
            Reuse::Rebuild
        }
    }

    fn usable_with_floor(
        &self,
        conn: &mut Connection,
        reader_floor: Option<SentinelStamp>,
    ) -> Result<Option<Arc<Sealed>>> {
        if self.closed.load(Ordering::SeqCst) || self.max_bytes == 0 {
            return Ok(None);
        }
        // Start this read's transaction before checking anything.
        conn.query_row("SELECT COUNT(*) FROM usage_meta", [], |r| r.get::<_, i64>(0))?;
        let now = Utc::now().timestamp_millis();
        let cutoff = now.div_euclid(rollup::BUCKET_MS) - LIVE_BUCKETS;
        let epoch_now = self.epoch.load(Ordering::SeqCst);
        match self.try_reuse_current(cutoff, epoch_now, reader_floor) {
            Reuse::Use(sealed) => return Ok(Some(sealed)),
            Reuse::SkipRebuild => return Ok(None),
            Reuse::Rebuild => {}
        }
        if self.oversized.lock().is_some_and(|(at_epoch, until)| at_epoch == epoch_now && now < until) {
            return Ok(None);
        }
        if now.saturating_sub(self.last_bump_ms.load(Ordering::SeqCst)) < QUIET_MS {
            return Ok(None);
        }
        // One build at a time; reads meanwhile use SQLite.
        let Some(_building) = self.building.try_lock() else { return Ok(None) };
        let epoch_now = self.epoch.load(Ordering::SeqCst);
        // Re-check under the build lock so a delayed reader never discards a snapshot
        // that another reader just published.
        match self.try_reuse_current(cutoff, epoch_now, reader_floor) {
            Reuse::Use(sealed) => return Ok(Some(sealed)),
            Reuse::SkipRebuild => return Ok(None),
            Reuse::Rebuild => {}
        }
        if self.oversized.lock().is_some_and(|(at_epoch, until)| at_epoch == epoch_now && now < until) {
            return Ok(None);
        }
        // Drop the stale snapshot before allocating its replacement so we don't keep
        // our own reference to the old copy while building the new one.
        *self.current.lock() = None;
        self.guard.fetch_max(cutoff.saturating_mul(rollup::BUCKET_MS), Ordering::SeqCst);
        let epoch = self.epoch.load(Ordering::SeqCst);
        conn.execute_batch("ROLLBACK; BEGIN;")?;
        conn.query_row("SELECT COUNT(*) FROM usage_meta", [], |r| r.get::<_, i64>(0))?;
        let mut built = match Sealed::build(conn, epoch, cutoff, self.max_bytes) {
            Ok(Build::Built(built)) => *built,
            Ok(Build::TooLarge) => {
                tracing::info!(
                    max_bytes = self.max_bytes,
                    max_rows = MAX_ROWS,
                    "usage snapshot exceeded memory or row budget; falling back to SQLite"
                );
                *self.oversized.lock() = Some((epoch, Utc::now().timestamp_millis() + OVERSIZED_COOLDOWN_MS));
                return Ok(None);
            }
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
        let Some(built_at) = self.data_version() else {
            return Ok(None);
        };
        built.built_at = built_at;
        let built = Arc::new(built);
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
    let Some(state) = state.filter(|s| s.max_bytes > 0) else { return plain(&*conn) };
    // An invalid query fails exactly as the plain read would.
    let r = match range(q) {
        Ok(r) => r,
        Err(_) => return plain(&*conn),
    };
    // Sampled before this read's transaction starts: a commit after it changes the
    // version, so a cached result is never older than its key says.
    let epoch = state.epoch.load(Ordering::SeqCst);
    let key = state.data_version().map(|stamp| Key {
        epoch,
        stamp,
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
    if let Some(key) = &key
        && let Some(value) = state.cache.lock().get(key)
    {
        return Ok(value);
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
        && state.epoch.load(Ordering::SeqCst) == key.epoch
        && state.data_version() == Some(key.stamp)
    {
        state.cache.lock().insert(key, &value);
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
            | "usage_collector_progress"
            | "usage_collector_live"
            | "usage_collector_watch_state"
            | "usage_collector_quota_plan"
            | "usage_collector_supersessions"
            | "usage_collector_t3_seen"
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
    pub(super) fn explained_stamp(&self) -> Option<SentinelStamp> {
        *self.explained.lock()
    }
    pub(super) fn current(&self) -> Option<Arc<Sealed>> {
        self.current.lock().clone()
    }
    pub(super) fn drop_sentinel(&self) {
        let mut sentinel = self.sentinel.lock();
        sentinel.conn = None;
        sentinel.generation = sentinel.generation.wrapping_add(1);
    }
    pub(super) fn is_oversized(&self) -> bool {
        self.oversized.lock().is_some()
    }
    /// Lets a test build at once after writes.
    pub(super) fn settle(&self) {
        self.last_bump_ms.store(i64::MIN, Ordering::SeqCst);
    }
}

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;
