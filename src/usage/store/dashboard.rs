//! One streaming pass for the metrics displayed by the Usage page. Request/attempt
//! identities and source evidence remain available in the ledger and raw records.
use super::snapshot::{Entry, FastMap, FastSet, Filters, NONE, Sealed};
use super::*;
use std::collections::BTreeMap;

const METRICS: [&str; 10] = [
    "estimated_cost_nanos",
    "input",
    "cache_read",
    "cache_write",
    "write_5m",
    "write_1h",
    "output",
    "reasoning",
    "write_30m",
    "write_12h",
];
const DIMS: [&str; 4] = ["provider", "model", "account", "client"];

#[derive(Default)]
struct Metrics {
    observations: i64,
    sums: [Option<i128>; 10],
    overflow: [bool; 10],
    known: [i64; 10],
    partial: i64,
    missing: i64,
    pricing_partial: i64,
    unpriced_reasons: BTreeMap<&'static str, i64>,
}
impl Metrics {
    fn cost(&self) -> Option<i64> {
        self.sums[0].and_then(|n| i64::try_from(n).ok())
    }
    fn add(&mut self, amounts: &[Option<i64>; 10], completeness: &str, pricing_partial: bool) {
        self.observations += 1;
        self.partial += i64::from(completeness == "partial");
        self.missing += i64::from(completeness == "missing");
        self.pricing_partial += i64::from(pricing_partial);
        for (i, amount) in amounts.iter().enumerate() {
            if let Some(amount) = amount {
                self.known[i] += 1;
                if !self.overflow[i] {
                    self.sums[i] = self.sums[i].unwrap_or(0).checked_add(i128::from(*amount));
                    self.overflow[i] = self.sums[i].is_none();
                }
            }
        }
    }
    /// Adds a rollup bucket: the same result as adding each of its entries.
    fn merge(&mut self, counts: [i64; 4], known: &[i64; 10], sums: &[i64; 10]) {
        self.merge_kept(counts, known, &sums.map(Some));
    }
    /// Adds a bucket of kept totals, where a sum past 64 bits (None) can no longer
    /// be recomputed from entries and is reported out of range.
    fn merge_kept(&mut self, counts: [i64; 4], known: &[i64; 10], sums: &[Option<i64>; 10]) {
        self.observations += counts[0];
        self.partial += counts[1];
        self.missing += counts[2];
        self.pricing_partial += counts[3];
        for i in 0..METRICS.len() {
            if known[i] > 0 {
                self.known[i] += known[i];
                if !self.overflow[i] {
                    self.sums[i] = sums[i].and_then(|n| self.sums[i].unwrap_or(0).checked_add(i128::from(n)));
                    self.overflow[i] = self.sums[i].is_none();
                }
            }
        }
    }
    /// Adds another group's metrics: the same result as adding each of its entries.
    fn absorb(&mut self, other: &Metrics) {
        self.observations += other.observations;
        self.partial += other.partial;
        self.missing += other.missing;
        self.pricing_partial += other.pricing_partial;
        for i in 0..METRICS.len() {
            if other.known[i] > 0 {
                self.known[i] += other.known[i];
                if !self.overflow[i] {
                    self.sums[i] = match (other.overflow[i], other.sums[i]) {
                        (false, Some(n)) => self.sums[i].unwrap_or(0).checked_add(n),
                        _ => None,
                    };
                    self.overflow[i] = self.sums[i].is_none();
                }
            }
        }
        for (reason, count) in &other.unpriced_reasons {
            *self.unpriced_reasons.entry(reason).or_default() += count;
        }
    }
    fn value(&self) -> Value {
        let sums = self.sums.map(|n| n.and_then(|n| i64::try_from(n).ok()));
        let overflow: Vec<_> = METRICS
            .iter()
            .enumerate()
            .filter_map(|(i, name)| (self.known[i] > 0 && sums[i].is_none()).then_some(*name))
            .collect();
        let tokens: serde_json::Map<_, _> =
            METRICS.iter().enumerate().skip(1).map(|(i, name)| ((*name).into(), json!(sums[i]))).collect();
        let missing: serde_json::Map<_, _> = [1, 2, 3, 6, 7]
            .into_iter()
            .map(|i| (METRICS[i].into(), json!(self.observations - self.known[i])))
            .collect();
        json!({"observations":self.observations,"estimated_cost_nanos":sums[0],
            "known_cost_nanos":if self.known[0]>0 && sums[0].is_none(){None}else{Some(sums[0].unwrap_or(0))},
            "aggregation_overflow":!overflow.is_empty(),"aggregation_overflow_fields":overflow,
            "unpriced":self.observations-self.known[0],"unpriced_reasons":self.unpriced_reasons,
            "partial":self.partial,"missing_usage":self.missing,
            "pricing_partial":self.pricing_partial,"tokens":tokens,"missing_token_counts":missing})
    }
}
#[derive(Default)]
struct Group {
    metrics: Metrics,
    accounts: BTreeSet<String>,
    provider: Option<String>,
}

// Repeated dimensions dominate large reads. Borrow their keys for lookups and
// allocate an owned key only when a group is first encountered.
fn update_group<T: Default>(groups: &mut BTreeMap<Option<String>, T>, key: &Option<String>, add: impl FnOnce(&mut T)) {
    if let Some(group) = groups.get_mut(key) {
        add(group);
    } else {
        let mut group = T::default();
        add(&mut group);
        groups.insert(key.clone(), group);
    }
}

/// Everything one summary accumulates, fed by rollup buckets and by entry rows alike.
struct Summary {
    dates: LocalDates,
    totals: Metrics,
    matched: i64,
    history_only: i64,
    weak_identity: i64,
    trends: [BTreeMap<NaiveDate, BTreeMap<Option<String>, Metrics>>; 2],
    breakdowns: [BTreeMap<Option<String>, Group>; 4],
    /// Per client, what each of its models used: the Usage page's top clients.
    client_models: BTreeMap<Option<String>, BTreeMap<Option<String>, Metrics>>,
}

impl Summary {
    fn new(tz: Zone) -> Self {
        Self {
            dates: LocalDates::new(tz),
            totals: Metrics::default(),
            matched: 0,
            history_only: 0,
            weak_identity: 0,
            trends: Default::default(),
            breakdowns: Default::default(),
            client_models: BTreeMap::new(),
        }
    }

    fn add(&mut self, date: NaiveDate, dims: &[Option<String>; 4], add: impl Fn(&mut Metrics)) {
        add(&mut self.totals);
        for (i, trend) in self.trends.iter_mut().enumerate() {
            update_group(trend.entry(date).or_default(), &dims[i], &add);
        }
        for (i, breakdown) in self.breakdowns.iter_mut().enumerate() {
            update_group(breakdown, &dims[i], |group| {
                add(&mut group.metrics);
                if let Some(account) = &dims[2]
                    && !group.accounts.contains(account)
                {
                    group.accounts.insert(account.clone());
                }
                if group.provider.is_none() || dims[0] < group.provider {
                    group.provider.clone_from(&dims[0]);
                }
            });
        }
        update_group(&mut self.client_models, &dims[3], |models| update_group(models, &dims[1], &add));
    }

    /// One pass over entry rows, as the summary always worked.
    fn scan(&mut self, conn: &Connection, table: &str, where_sql: &str, values: &[SqlValue]) -> Result<()> {
        let client = dimension("client_id", "o");
        let matched = history::proxy_matched(conn, "o")?;
        // Match against the entire journal, including proxy evidence outside this range/filter.
        // Only scalar accounting columns are read; no payload or pricing JSON is parsed.
        let mut statement = conn.prepare_cached(&format!(
            "SELECT CASE WHEN o.source='proxy' THEN 0 ELSE {matched} END,
             o.source<>'proxy',COALESCE(o.response_id,'')='',o.event_at_ms,o.provider,o.model,o.account_id,{client},
             o.cost_nanos,o.input,o.cache_read,o.cache_write,o.write_5m,o.write_1h,o.output,o.reasoning,o.write_30m,o.write_12h,o.completeness,o.pricing_partial
             FROM {table} WHERE {where_sql}"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(values))?;
        while let Some(row) = rows.next()? {
            read::check()?;
            if row.get::<_, bool>(0)? {
                self.matched += 1;
                continue;
            }
            let history = row.get::<_, bool>(1)?;
            self.history_only += i64::from(history);
            self.weak_identity += i64::from(history && row.get::<_, bool>(2)?);
            let date = self.dates.date(row.get(3)?).context("usage timestamp out of bounds")?;
            let dims: [Option<String>; 4] = [row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?];
            let mut amounts = [None; 10];
            for (i, amount) in amounts.iter_mut().enumerate() {
                *amount = row.get(8 + i)?;
            }
            let completeness = row.get_ref(18)?.as_str()?;
            let pricing_partial = row.get::<_, Option<i64>>(19)? == Some(1);
            self.add(date, &dims, |m| m.add(&amounts, completeness, pricing_partial));
        }
        Ok(())
    }

    /// Only unknown costs need this extra pass. The partial index keeps it tied
    /// to those records, and scalar columns avoid decoding usage documents.
    /// Apply the same global source deduplication as the main accounting scan.
    fn unpriced_reasons(&mut self, conn: &Connection, where_sql: &str, values: &[SqlValue]) -> Result<()> {
        let client = dimension("client_id", "o");
        let matched = history::proxy_matched(conn, "o")?;
        let mut statement = conn.prepare_cached(&format!(
            "SELECT o.event_at_ms,o.provider,o.model,o.account_id,{client},
             o.input,o.cache_read,o.cache_write,o.output,o.pricing_basis
             FROM usage_entries o WHERE o.cost_nanos IS NULL AND {where_sql}
             AND (o.source='proxy' OR NOT {matched})"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(values))?;
        while let Some(row) = rows.next()? {
            read::check()?;
            let date = self.dates.date(row.get(0)?).context("usage timestamp out of bounds")?;
            let dims = [row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?];
            let tokens: [Option<i64>; 4] = [row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?];
            let reason = history::unpriced_reason(tokens, row.get_ref(9)?.as_str()?);
            self.add(date, &dims, |metrics| *metrics.unpriced_reasons.entry(reason).or_default() += 1);
        }
        Ok(())
    }

    /// Adds whole rollup buckets. False when a bucket can't be used exactly (a sum
    /// left the 64-bit range, or the bucket crosses a local midnight in this
    /// timezone); the caller then recomputes everything from entries.
    /// `table` is `usage_rollup`, or `usage_entrypoint_rollup` for one entrypoint's calls.
    fn rollups(&mut self, conn: &Connection, table: &str, where_sql: &str, values: &[SqlValue]) -> Result<bool> {
        let mut statement = conn.prepare_cached(&format!(
            "SELECT bucket,provider,model,account_id,client,observations,partial,missing,pricing_partial,
               k0,k1,k2,k3,k4,k5,k6,k7,k8,k9,s0,s1,s2,s3,s4,s5,s6,s7,s8,s9 FROM {table} WHERE {where_sql}"
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(values))?;
        while let Some(row) = rows.next()? {
            read::check()?;
            let bucket: i64 = row.get(0)?;
            let first = bucket * rollup::BUCKET_MS;
            let date = self.dates.date(first).context("usage timestamp out of bounds")?;
            if self.dates.date(first + rollup::BUCKET_MS - 1).context("usage timestamp out of bounds")? != date {
                return Ok(false);
            }
            let dims: [Option<String>; 4] = [row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?];
            let counts: [i64; 4] = [row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?];
            let mut known = [0_i64; 10];
            let mut sums = [0_i64; 10];
            for i in 0..METRICS.len() {
                known[i] = row.get(9 + i)?;
                match row.get_ref(19 + i)? {
                    rusqlite::types::ValueRef::Integer(n) => sums[i] = n,
                    _ => return Ok(false),
                }
            }
            self.add(date, &dims, |m| m.merge(counts, &known, &sums));
        }
        Ok(true)
    }
}

/// Exact sums of sealed rows before they become [`Metrics`]: plain additions, no
/// maps and no names. Sums of 64-bit numbers in i128 cannot overflow here, so the
/// result is what adding each row to a `Metrics` gives.
#[derive(Clone, Copy, Default)]
struct Acc {
    /// Observations, partial, missing and pricing_partial.
    counts: [i64; 4],
    known: [i64; 10],
    sums: [i128; 10],
    /// Unpriced records by their position in `history::REASONS`.
    reasons: [i64; history::REASONS.len()],
}

impl Acc {
    /// `Metrics::merge` of a rollup bucket.
    #[inline]
    fn merge(&mut self, counts: &[u32; 4], known: &[u32; 10], sums: &[i64; 10]) {
        for (total, count) in self.counts.iter_mut().zip(counts) {
            *total += i64::from(*count);
        }
        for i in 0..METRICS.len() {
            if known[i] > 0 {
                self.known[i] += i64::from(known[i]);
                self.sums[i] += i128::from(sums[i]);
            }
        }
    }

    /// `Metrics::add` of one entry.
    #[inline]
    fn add(&mut self, entry: &Entry) {
        self.counts[0] += 1;
        self.counts[1] += i64::from(entry.completeness == 1);
        self.counts[2] += i64::from(entry.completeness == 2);
        self.counts[3] += i64::from(entry.pricing_partial);
        for (i, amount) in entry.amounts().iter().enumerate() {
            if let Some(amount) = amount {
                self.known[i] += 1;
                self.sums[i] += i128::from(*amount);
            }
        }
    }

    #[inline]
    fn absorb(&mut self, other: &Acc) {
        for i in 0..4 {
            self.counts[i] += other.counts[i];
        }
        for i in 0..METRICS.len() {
            self.known[i] += other.known[i];
            self.sums[i] += other.sums[i];
        }
        for (total, count) in self.reasons.iter_mut().zip(other.reasons) {
            *total += count;
        }
    }

    /// The same `Metrics` adding each row would have made.
    fn metrics(&self) -> Metrics {
        Metrics {
            observations: self.counts[0],
            sums: std::array::from_fn(|i| (self.known[i] > 0).then_some(self.sums[i])),
            overflow: [false; 10],
            known: self.known,
            partial: self.counts[1],
            missing: self.counts[2],
            pricing_partial: self.counts[3],
            unpriced_reasons: history::REASONS
                .iter()
                .zip(self.reasons)
                .filter(|(_, count)| *count > 0)
                .map(|(reason, count)| (*reason, count))
                .collect(),
        }
    }
}

/// Sealed rows by local day and interned names: one lookup per row.
type Days = FastMap<(NaiveDate, [u32; 4]), Acc>;

/// A breakdown group by interned ids.
#[derive(Default)]
struct IdGroup {
    acc: Acc,
    accounts: FastSet<u32>,
    /// The provider `Summary::add` would keep, as an id; None before the first row.
    provider: Option<u32>,
}

/// What sealed rows add to a summary, keyed by interned ids. Names are looked up
/// once per group when it joins the summary, never per row.
#[derive(Default)]
struct IdSummary {
    totals: Acc,
    trends: [FastMap<(NaiveDate, u32), Acc>; 2],
    breakdowns: [FastMap<u32, IdGroup>; 4],
    client_models: FastMap<(u32, u32), Acc>,
}

impl IdSummary {
    fn add(&mut self, sealed: &Sealed, date: NaiveDate, dims: &[u32; 4], acc: &Acc) {
        self.totals.absorb(acc);
        for (i, trend) in self.trends.iter_mut().enumerate() {
            trend.entry((date, dims[i])).or_default().absorb(acc);
        }
        for (i, breakdown) in self.breakdowns.iter_mut().enumerate() {
            let group = breakdown.entry(dims[i]).or_default();
            group.acc.absorb(acc);
            if dims[2] != NONE {
                group.accounts.insert(dims[2]);
            }
            // `Summary::add`'s rule: the first provider, then any that sorts before it.
            let provider = dims[0];
            match group.provider {
                Some(current) if current == provider => {}
                Some(current)
                    if sealed.name_str(current).is_some() && sealed.name_str(provider) >= sealed.name_str(current) => {}
                _ => group.provider = Some(provider),
            }
        }
        self.client_models.entry((dims[3], dims[1])).or_default().absorb(acc);
    }
}

impl Summary {
    /// The local day a whole bucket lies in; None when it straddles a local midnight.
    fn bucket_day(&mut self, cache: &mut Option<(i64, Option<NaiveDate>)>, bucket: i64) -> Result<Option<NaiveDate>> {
        if let Some((cached, day)) = *cache
            && cached == bucket
        {
            return Ok(day);
        }
        let first = bucket * rollup::BUCKET_MS;
        let day = self.dates.date(first).context("usage timestamp out of bounds")?;
        let last = self.dates.date(first + rollup::BUCKET_MS - 1).context("usage timestamp out of bounds")?;
        let day = (day == last).then_some(day);
        *cache = Some((bucket, day));
        Ok(day)
    }

    /// The local day of an entry at `at`, looked up once per 15-minute bucket: a bucket
    /// whose first and last instants share a day lies in it whole (offsets change only
    /// at bucket boundaries, which the rollups rely on too). Else the entry's own day.
    fn entry_day(&mut self, cache: &mut Option<(i64, Option<NaiveDate>)>, at: i64) -> Result<NaiveDate> {
        let bucket = at.div_euclid(rollup::BUCKET_MS);
        let day = match *cache {
            Some((cached, day)) if cached == bucket => day,
            _ => {
                let first = bucket * rollup::BUCKET_MS;
                let day = match (self.dates.date(first), self.dates.date(first + rollup::BUCKET_MS - 1)) {
                    (Some(a), Some(b)) if a == b => Some(a),
                    _ => None,
                };
                *cache = Some((bucket, day));
                day
            }
        };
        match day {
            Some(day) => Ok(day),
            None => self.dates.date(at).context("usage timestamp out of bounds"),
        }
    }

    /// Adds sealed groups, resolving each interned name once.
    fn add_days(&mut self, sealed: &Sealed, days: Days) -> Result<()> {
        let mut ids = IdSummary::default();
        for (i, ((date, dims), acc)) in days.iter().enumerate() {
            if i.is_multiple_of(4096) {
                read::check()?;
            }
            ids.add(sealed, *date, dims, acc);
        }
        drop(days);
        self.add_ids(sealed, ids);
        Ok(())
    }

    fn add_ids(&mut self, sealed: &Sealed, ids: IdSummary) {
        let IdSummary { totals, trends, breakdowns, client_models } = ids;
        self.totals.absorb(&totals.metrics());
        for (target, trend) in self.trends.iter_mut().zip(trends) {
            for ((date, id), acc) in trend {
                update_group(target.entry(date).or_default(), &sealed.name(id), |m| m.absorb(&acc.metrics()));
            }
        }
        for (target, breakdown) in self.breakdowns.iter_mut().zip(breakdowns) {
            for (id, group) in breakdown {
                let provider = group.provider.map(|p| sealed.name(p));
                update_group(target, &sealed.name(id), |g| {
                    g.metrics.absorb(&group.acc.metrics());
                    for account in &group.accounts {
                        if let Some(account) = sealed.name_str(*account)
                            && !g.accounts.contains(account)
                        {
                            g.accounts.insert(account.to_owned());
                        }
                    }
                    if let Some(provider) = provider
                        && (g.provider.is_none() || provider < g.provider)
                    {
                        g.provider = provider;
                    }
                });
            }
        }
        for ((client, model), acc) in client_models {
            update_group(&mut self.client_models, &sealed.name(client), |models| {
                update_group(models, &sealed.name(model), |m| m.absorb(&acc.metrics()))
            });
        }
    }

    /// `rollups` for whole buckets [first, end) of the sealed past. False when SQLite's
    /// rule would recompute from entries (a sum past 64 bits, a bucket across midnight).
    fn sealed_rollups(
        &mut self,
        sealed: &Sealed,
        want: &Filters,
        entrypoint: bool,
        first: i64,
        end: i64,
    ) -> Result<bool> {
        if sealed.inexact(entrypoint, first, end) {
            return Ok(false);
        }
        let mut days = Days::default();
        let mut day = None;
        let mut add = |summary: &mut Self, totals: &super::snapshot::Totals| -> Result<bool> {
            let Some(date) = summary.bucket_day(&mut day, totals.bucket)? else { return Ok(false) };
            days.entry((date, totals.dims)).or_default().merge(&totals.counts, &totals.known, &totals.sums);
            Ok(true)
        };
        if entrypoint {
            for (i, row) in sealed.entrypoint_rollup(first, end).iter().enumerate() {
                if i.is_multiple_of(4096) {
                    read::check()?;
                }
                if want.entrypoint.accepts(row.entrypoint) && want.dims(&row.totals.dims) && !add(self, &row.totals)? {
                    return Ok(false);
                }
            }
        } else {
            for (i, row) in sealed.rollup(first, end).iter().enumerate() {
                if i.is_multiple_of(4096) {
                    read::check()?;
                }
                if want.dims(&row.dims) && !add(self, row)? {
                    return Ok(false);
                }
            }
        }
        self.add_days(sealed, days)?;
        Ok(true)
    }

    /// `scan` of the imported entries in [start, end) of the sealed past.
    fn sealed_imports(&mut self, sealed: &Sealed, want: &Filters, start: i64, end: i64) -> Result<()> {
        let mut days = Days::default();
        let mut day = None;
        for (i, row) in Sealed::entries(&sealed.imports, start, end).iter().enumerate() {
            if i.is_multiple_of(4096) {
                read::check()?;
            }
            if !want.dims(&row.dims) || !want.source.accepts(row.source) || !want.entrypoint.accepts(row.entrypoint) {
                continue;
            }
            if row.matched {
                self.matched += 1;
                continue;
            }
            self.history_only += 1;
            self.weak_identity += i64::from(row.weak);
            let date = self.entry_day(&mut day, row.at)?;
            days.entry((date, row.dims)).or_default().add(row);
        }
        self.add_days(sealed, days)
    }

    /// `unpriced_reasons` for [start, end) of the sealed past: unmatched imports and
    /// proxy entries without a price.
    fn sealed_unpriced(&mut self, sealed: &Sealed, want: &Filters, start: i64, end: i64) -> Result<()> {
        let mut days = Days::default();
        let reasons = history::REASONS.len();
        for rows in [Sealed::entries(&sealed.imports, start, end), Sealed::entries(&sealed.unpriced, start, end)] {
            // Each list is in time order; the day cache follows one list at a time.
            let mut day = None;
            for (i, row) in rows.iter().enumerate() {
                if i.is_multiple_of(4096) {
                    read::check()?;
                }
                if row.matched || usize::from(row.reason) >= reasons {
                    continue;
                }
                if !want.dims(&row.dims) || !want.source.accepts(row.source) || !want.entrypoint.accepts(row.entrypoint)
                {
                    continue;
                }
                let date = self.entry_day(&mut day, row.at)?;
                days.entry((date, row.dims)).or_default().reasons[usize::from(row.reason)] += 1;
            }
        }
        self.add_days(sealed, days)
    }
}

impl Summary {
    /// Adds the totals kept after their records were deleted (see `history`). They
    /// hold nothing a live read also counts, so every path adds them the same way.
    /// `entrypoint` reads the entrypoint totals, for one entrypoint's calls.
    fn kept(&mut self, conn: &Connection, q: &Query, r: &Range, entrypoint: bool) -> Result<()> {
        // Imports name no entrypoint.
        if !history::exists(conn)? || entrypoint && q.source.as_deref().is_some_and(|s| s != "proxy") {
            return Ok(());
        }
        let (where_sql, values) = rollup::filter(q, history::buckets(r.start, r.end), !entrypoint, entrypoint);
        let (table, extra) = if entrypoint {
            ("usage_history_entrypoints", "'proxy',0,0")
        } else {
            ("usage_history", "source,matched,weak")
        };
        let mut statement = conn.prepare_cached(&format!(
            "SELECT bucket,provider,model,account_id,client,{extra},observations,partial,missing,pricing_partial,
               k0,k1,k2,k3,k4,k5,k6,k7,k8,k9,s0,s1,s2,s3,s4,s5,s6,s7,s8,s9,u0,u1,u2,u3,u4 FROM {} WHERE {where_sql}",
            history::named(table)
        ))?;
        let mut rows = statement.query(rusqlite::params_from_iter(values))?;
        while let Some(row) = rows.next()? {
            read::check()?;
            self.matched += row.get::<_, i64>(6)?;
            let counts: [i64; 4] = [row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?];
            if counts[0] <= 0 {
                continue;
            }
            let date =
                self.dates.date(row.get::<_, i64>(0)? * rollup::BUCKET_MS).context("usage timestamp out of bounds")?;
            let dims: [Option<String>; 4] = [row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?];
            let mut known = [0_i64; 10];
            let mut sums = [None; 10];
            for i in 0..METRICS.len() {
                known[i] = row.get(12 + i)?;
                if let rusqlite::types::ValueRef::Integer(n) = row.get_ref(22 + i)? {
                    sums[i] = Some(n);
                }
            }
            let mut reasons = [0_i64; 5];
            for (i, reason) in reasons.iter_mut().enumerate() {
                *reason = row.get(32 + i)?;
            }
            if row.get_ref(5)?.as_str()? != "proxy" {
                self.history_only += counts[0];
                self.weak_identity += row.get::<_, i64>(7)?;
            }
            self.add(date, &dims, |m| {
                m.merge_kept(counts, &known, &sums);
                for (reason, count) in history::REASONS.iter().zip(reasons) {
                    if count > 0 {
                        *m.unpriced_reasons.entry(reason).or_default() += count;
                    }
                }
            });
        }
        Ok(())
    }
}

/// Keep the usual dashboard on its rollups. Only this expanded section needs
/// per-call price snapshots. Shares the combined view's filters and winners.
pub(super) fn cost_details(conn: &Connection, q: &Query) -> Result<Value> {
    use crate::usage::{pricing::Snapshot, types::Tokens};
    #[derive(Default)]
    struct Estimate {
        calls: i64,
        nanos: i128,
    }
    impl Estimate {
        fn add(&mut self, amount: Option<i64>) {
            if let Some(amount) = amount {
                self.calls += 1;
                self.nanos += i128::from(amount);
            }
        }
        fn value(&self) -> Option<i64> {
            (self.calls > 0).then(|| i64::try_from(self.nanos).ok()).flatten()
        }
    }

    let r = range(q)?;
    let (where_sql, values) = filter(q, &r, "o");
    let where_sql = combined(conn, &where_sql)?;
    // Calls reduced to retained totals have no rate card. Count these for
    // coverage in the same read transaction, never as zero-dollar savings.
    let mut kept = Summary::new(r.tz.clone());
    kept.kept(conn, q, &r, q.entrypoint.is_some())?;
    let mut calls = kept.totals.observations;
    let (mut cache, mut speed) = (Estimate::default(), Estimate::default());
    let mut decoder = codec::Decoder::new(conn);
    let mut legacy = conn.prepare("SELECT payload FROM usage_observations WHERE id=?1")?;
    let mut statement = conn.prepare(&format!(
        "SELECT o.cost_nanos,x.snapshot_json,o.input,o.cache_read,o.cache_write,o.write_1h,o.output,o.id
         FROM usage_entries o INDEXED BY usage_entries_event_time JOIN usage_observations x ON x.id=o.id
         WHERE {where_sql}"
    ))?;
    let mut rows = statement.query(rusqlite::params_from_iter(values))?;
    while let Some(row) = rows.next()? {
        read::check()?;
        calls += 1;
        if row.get_ref(0)? == rusqlite::types::ValueRef::Null {
            continue;
        }
        let snapshot: Snapshot = serde_json::from_str(&decoder.decode(row.get_ref(1)?)?)?;
        if snapshot.rate.is_none() {
            continue;
        }
        let details = if snapshot.t3_rates() {
            let tokens = Tokens {
                input: row.get(2)?,
                cache_read: row.get(3)?,
                cache_write: row.get(4)?,
                write_1h: row.get(5)?,
                output: row.get(6)?,
                ..Default::default()
            };
            snapshot.comparisons(&tokens, false)
        } else {
            // Legacy provider pricing also needs region and all write lifetimes.
            let mut payload = legacy.query([row.get::<_, i64>(7)?])?;
            let payload = payload.next()?.context("missing usage observation")?;
            let o: Observation = serde_json::from_str(&decoder.decode(payload.get_ref(0)?)?)?;
            snapshot.comparisons(&o.tokens, matches!(o.inference_geo.as_deref(), Some("us" | "us-only")))
        };
        cache.add(details.cache_savings);
        speed.add(details.speed_premium);
    }
    Ok(json!({
        "calls": calls,
        "cache_savings_nanos": cache.value(), "cache_calls": cache.calls,
        "speed_premium_nanos": speed.value(), "speed_calls": speed.calls,
    }))
}

pub(super) fn summary(conn: &Connection, q: &Query) -> Result<Value> {
    summary_with(conn, q, true)
}

/// The same summary computed only from entries, as before rollups existed.
#[cfg(test)]
pub(super) fn summary_scan(conn: &Connection, q: &Query) -> Result<Value> {
    summary_with(conn, q, false)
}

/// The summary with whole buckets of the sealed past taken from `sealed`, and
/// everything after its cutoff, the partial buckets at either end and the kept totals
/// read from SQLite as `summary` reads them. None when only `summary` can answer.
pub(super) fn summary_sealed(conn: &Connection, q: &Query, sealed: &Sealed) -> Result<Option<Value>> {
    let r = range(q)?;
    let Some((first, last)) =
        rollup::whole_buckets(r.start, r.end).filter(|_| q.source.as_deref().is_none_or(|s| s == "proxy"))
    else {
        return Ok(None);
    };
    let everything = "usage_entries o INDEXED BY usage_entries_event_time";
    let filtered = q.entrypoint.is_some();
    let want = sealed.filters(q);
    let (cut, cut_ms) = (sealed.cutoff, sealed.cutoff_ms());
    let mut summary = Summary::new(r.tz.clone());
    if first < last.min(cut) && !summary.sealed_rollups(sealed, &want, filtered, first, last.min(cut))? {
        return Ok(None);
    }
    if first.max(cut) < last {
        let table = if filtered { "usage_entrypoint_rollup" } else { "usage_rollup" };
        let (rollup_sql, rollup_values) = rollup::filter(q, (first.max(cut), last), false, filtered);
        if !summary.rollups(conn, table, &rollup_sql, &rollup_values)? {
            return Ok(None);
        }
    }
    for (low, high) in [(r.start, first * rollup::BUCKET_MS), (last * rollup::BUCKET_MS, r.end)] {
        if low < high {
            let edge = Range { start: low, end: high, tz: r.tz.clone() };
            let (edge_sql, edge_values) = filter(q, &edge, "o");
            summary.scan(conn, everything, &format!("{edge_sql} AND o.source='proxy'"), &edge_values)?;
        }
    }
    // The live part of a range: from the cutoff (or the start) to the end.
    let live = |from: i64| Range { start: r.start.max(from), end: r.end, tz: r.tz.clone() };
    if q.source.as_deref().is_none_or(|s| s != "proxy") && !filtered {
        if r.start < r.end.min(cut_ms) {
            summary.sealed_imports(sealed, &want, r.start, r.end.min(cut_ms))?;
        }
        let tail = live(cut_ms);
        if tail.start < tail.end {
            let (sql, values) = filter(q, &tail, "o");
            summary.scan(
                conn,
                "usage_entries o INDEXED BY usage_entries_imported",
                &format!("{sql} AND o.source<>'proxy'"),
                &values,
            )?;
        }
    }
    if summary.totals.observations != summary.totals.known[0] || filtered {
        if r.start < r.end.min(cut_ms) {
            summary.sealed_unpriced(sealed, &want, r.start, r.end.min(cut_ms))?;
        }
        let tail = live(cut_ms);
        if tail.start < tail.end {
            let (sql, values) = filter(q, &tail, "o");
            summary.unpriced_reasons(conn, &sql, &values)?;
        }
    }
    let facets = if filtered {
        facets(conn, &Query { entrypoint: None, ..q.clone() }, &r, true, Some(sealed))?
    } else {
        facets(conn, q, &r, true, Some(sealed))?
    };
    finish(conn, q, &r, summary, filtered, facets).map(Some)
}

fn summary_with(conn: &Connection, q: &Query, use_rollups: bool) -> Result<Value> {
    let r = range(q)?;
    let (where_sql, values) = filter(q, &r, "o");
    let everything = "usage_entries o INDEXED BY usage_entries_event_time";
    let mut summary = Summary::new(r.tz.clone());
    // Rollups hold proxy entries only; a filter for another source reads entries.
    let buckets = rollup::whole_buckets(r.start, r.end)
        .filter(|_| use_rollups && q.source.as_deref().is_none_or(|s| s == "proxy"));
    // One entrypoint's calls are all in its own rollup, which has the same columns.
    // Without that filter the read is exactly what it was before entrypoints existed.
    let filtered = q.entrypoint.is_some();
    let table = if filtered { "usage_entrypoint_rollup" } else { "usage_rollup" };
    let complete = match buckets {
        Some(buckets) => {
            let (rollup_sql, rollup_values) = rollup::filter(q, buckets, false, filtered);
            summary.rollups(conn, table, &rollup_sql, &rollup_values)?
        }
        None => false,
    };
    if let (true, Some((first, last))) = (complete, buckets) {
        // Proxy entries in the partial buckets at either end of the range.
        for (low, high) in [(r.start, first * rollup::BUCKET_MS), (last * rollup::BUCKET_MS, r.end)] {
            if low < high {
                let edge = Range { start: low, end: high, tz: r.tz.clone() };
                let (edge_sql, edge_values) = filter(q, &edge, "o");
                summary.scan(conn, everything, &format!("{edge_sql} AND o.source='proxy'"), &edge_values)?;
            }
        }
        // Imported entries are never rolled up: whether one counts depends on proxy
        // evidence anywhere in the journal. None of them has an entrypoint.
        if q.source.as_deref().is_none_or(|s| s != "proxy") && !filtered {
            summary.scan(
                conn,
                "usage_entries o INDEXED BY usage_entries_imported",
                &format!("{where_sql} AND o.source<>'proxy'"),
                &values,
            )?;
        }
    } else {
        summary = Summary::new(r.tz.clone());
        if q.source.as_deref().is_some_and(|s| s != "proxy") {
            if !filtered {
                let sql = format!("{where_sql} AND o.source<>'proxy'");
                summary.scan(conn, "usage_entries o INDEXED BY usage_entries_imported", &sql, &values)?;
            }
        } else {
            summary.scan(conn, everything, &where_sql, &values)?;
        }
    }
    // Every entry without a price is counted in the totals; with none, the extra pass
    // finds nothing. An entrypoint's read counts only that entrypoint's calls, so it
    // always looks.
    if summary.totals.observations != summary.totals.known[0] || filtered {
        summary.unpriced_reasons(conn, &where_sql, &values)?;
    }
    // The filter menus offer every value; the facets rollup has no entrypoint.
    let facets = if filtered {
        facets(conn, &Query { entrypoint: None, ..q.clone() }, &r, use_rollups, None)?
    } else {
        facets(conn, q, &r, use_rollups, None)?
    };
    finish(conn, q, &r, summary, filtered, facets)
}

/// The kept totals, then the summary's output.
fn finish(
    conn: &Connection,
    q: &Query,
    r: &Range,
    mut summary: Summary,
    filtered: bool,
    facets: Value,
) -> Result<Value> {
    summary.kept(conn, q, r, filtered)?;
    let Summary { totals, matched, history_only, weak_identity, trends, breakdowns, mut client_models, .. } = summary;
    let mut totals = totals.value();
    totals["matched"] = json!(matched);
    totals["history_only"] = json!(history_only);
    totals["weak_identity"] = json!(weak_identity);
    let mut trend_values: [Vec<Value>; 2] = Default::default();
    for (output, groups) in trend_values.iter_mut().zip(trends) {
        for (date, groups) in groups {
            for (group, metrics) in groups {
                read::check()?;
                let mut value = metrics.value();
                value["date"] = json!(date.to_string());
                value["group"] = json!(group);
                output.push(value);
            }
        }
    }
    let trends = trend_values;
    let mut out = serde_json::Map::new();
    for (name, groups) in DIMS.into_iter().zip(breakdowns) {
        out.insert(name.into(), json!(breakdown_values(name, groups, &mut client_models)?));
    }
    let proxy_first: Option<i64> = conn
        .query_row("SELECT event_at_ms FROM usage_observations INDEXED BY usage_event_time WHERE source='proxy' ORDER BY event_at_ms LIMIT 1",[],|r|r.get(0))
        .optional()?;
    // Records are deleted after retention; the proxy began with its oldest kept totals.
    let proxy_first = match (history::first_proxy(conn)?, proxy_first) {
        (Some(kept), Some(first)) => Some(kept.min(first)),
        (kept, first) => kept.or(first),
    };
    let summarized_before = history::summarized_before(conn)?;
    let pricing = pricing(conn)?;
    let stack = q.stack.as_deref().unwrap_or("provider");
    read::check()?;
    Ok(json!({"range":{"start":r.start,"end":r.end,"timezone":r.tz.to_string()},
        "combined":{"basis":"One entry per provider response. Imported entries that share a response ID with a proxy entry are excluded.",
            "totals":totals,"proxy_first_event_at_ms":proxy_first,"summarized_before_ms":summarized_before,"stack":stack,
            "trend":trends[usize::from(stack=="model")],"trends":{"provider":trends[0],"model":trends[1]},"breakdowns":out},
        "facets":facets,
        "pricing":pricing}))
}

/// The stored catalogue's provenance. Parsing the whole catalogue costs more than the
/// rest of a cached read, so the answer is kept for as long as the stored text is the same.
fn pricing(conn: &Connection) -> Result<Value> {
    static LAST: std::sync::Mutex<Option<(String, Value)>> = std::sync::Mutex::new(None);
    let raw: String = conn.query_row("SELECT value FROM usage_meta WHERE key='catalogue'", [], |row| row.get(0))?;
    if let Some((text, value)) = LAST.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && *text == raw
    {
        return Ok(value.clone());
    }
    let catalogue: Catalogue = serde_json::from_str(&raw)?;
    let value = json!({"version":catalogue.version,"verified_at":catalogue.verified_at,
        "calculation":catalogue.calculation,"basis":catalogue.basis()});
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((raw, value.clone()));
    Ok(value)
}

/// What the entrypoint card and tab show for a group of calls.
#[derive(Default)]
struct Calls {
    observations: i64,
    partial: i64,
    missing: i64,
    pricing_partial: i64,
    /// Cost, input and output: how many calls reported each, and their sum.
    known: [i64; 3],
    sums: [i128; 3],
}
impl Calls {
    /// One bucket's sums for one entrypoint: observations, partial, missing,
    /// pricing_partial, then the known count and sum of cost, input and output.
    fn add_numbers(&mut self, numbers: &[i64; 10]) {
        self.observations += numbers[0];
        self.partial += numbers[1];
        self.missing += numbers[2];
        self.pricing_partial += numbers[3];
        for i in 0..3 {
            self.known[i] += numbers[4 + 2 * i];
            self.sums[i] += i128::from(numbers[5 + 2 * i]);
        }
    }
    fn absorb(&mut self, other: &Calls) {
        self.observations += other.observations;
        self.partial += other.partial;
        self.missing += other.missing;
        self.pricing_partial += other.pricing_partial;
        for i in 0..3 {
            self.known[i] += other.known[i];
            self.sums[i] += other.sums[i];
        }
    }
    fn value(&self) -> Value {
        let sum = |i: usize| (self.known[i] > 0).then(|| i64::try_from(self.sums[i]).ok()).flatten();
        json!({"observations":self.observations,"unpriced":self.observations-self.known[0],"partial":self.partial,
            "missing_usage":self.missing,"pricing_partial":self.pricing_partial,"estimated_cost_nanos":sum(0),
            "tokens":{"input":sum(1),"output":sum(2)}})
    }
}

/// Claude Code entrypoints for the Usage page: per entrypoint, and per entrypoint and
/// local day, the proxy calls whose client named one. A read of its own, so the
/// summary does no extra work: SQLite sums the entrypoint rollup by bucket, and only
/// the partial buckets at either end read entries.
pub(super) fn entrypoints(conn: &Connection, q: &Query) -> Result<Value> {
    entrypoints_with(conn, q, true, None)
}

/// The same read with whole buckets of the sealed past taken from `sealed`.
pub(super) fn entrypoints_sealed(conn: &Connection, q: &Query, sealed: &Sealed) -> Result<Option<Value>> {
    entrypoints_with(conn, q, true, Some(sealed)).map(Some)
}

/// The same entrypoint read made only from entries.
#[cfg(test)]
pub(super) fn entrypoints_scan(conn: &Connection, q: &Query) -> Result<Value> {
    entrypoints_with(conn, q, false, None)
}

fn entrypoints_with(conn: &Connection, q: &Query, use_rollups: bool, sealed: Option<&Sealed>) -> Result<Value> {
    let r = range(q)?;
    let mut groups: BTreeMap<String, Calls> = BTreeMap::new();
    let mut days: BTreeMap<(NaiveDate, String), Calls> = BTreeMap::new();
    let dates = std::cell::RefCell::new(LocalDates::new(r.tz.clone()));
    let date = |ms: i64| -> Result<NaiveDate> { dates.borrow_mut().date(ms).context("usage timestamp out of bounds") };
    // Imports never name an entrypoint.
    if q.source.as_deref().is_none_or(|s| s == "proxy") {
        let (where_sql, values) = filter(q, &r, "o");
        let entries = |groups: &mut BTreeMap<String, Calls>,
                       days: &mut BTreeMap<(NaiveDate, String), Calls>,
                       sql: &str,
                       values: &[SqlValue]|
         -> Result<()> {
            let mut statement = conn.prepare_cached(&format!(
                "SELECT o.event_at_ms,e.entrypoint,o.completeness,COALESCE(o.pricing_partial,0)=1,o.cost_nanos,o.input,o.output
                 FROM usage_entries o INDEXED BY usage_entries_event_time JOIN usage_entrypoints e ON e.id=o.id
                 WHERE {sql} AND o.source='proxy'"
            ))?;
            let mut rows = statement.query(rusqlite::params_from_iter(values))?;
            while let Some(row) = rows.next()? {
                read::check()?;
                let entrypoint: String = row.get(1)?;
                let completeness = row.get_ref(2)?.as_str()?;
                let pricing_partial: bool = row.get(3)?;
                let amounts: [Option<i64>; 3] = [row.get(4)?, row.get(5)?, row.get(6)?];
                let add = |c: &mut Calls| {
                    c.observations += 1;
                    c.partial += i64::from(completeness == "partial");
                    c.missing += i64::from(completeness == "missing");
                    c.pricing_partial += i64::from(pricing_partial);
                    for (i, amount) in amounts.iter().enumerate() {
                        if let Some(amount) = amount {
                            c.known[i] += 1;
                            c.sums[i] += i128::from(*amount);
                        }
                    }
                };
                add(days.entry((date(row.get(0)?)?, entrypoint.clone())).or_default());
                add(groups.entry(entrypoint).or_default());
            }
            Ok(())
        };
        let buckets = rollup::whole_buckets(r.start, r.end).filter(|_| use_rollups);
        let mut complete = false;
        if let Some((first, last)) = buckets {
            // One bucket's sums for one entrypoint: observations, partial, missing,
            // pricing_partial, then the known count and sum of cost, input and output.
            let bucket = |groups: &mut BTreeMap<String, Calls>,
                          days: &mut BTreeMap<(NaiveDate, String), Calls>,
                          start: i64,
                          entrypoint: String,
                          numbers: [i64; 10]|
             -> Result<bool> {
                let first = start * rollup::BUCKET_MS;
                let day = date(first)?;
                if date(first + rollup::BUCKET_MS - 1)? != day {
                    return Ok(false);
                }
                let add = |c: &mut Calls| {
                    c.observations += numbers[0];
                    c.partial += numbers[1];
                    c.missing += numbers[2];
                    c.pricing_partial += numbers[3];
                    for i in 0..3 {
                        c.known[i] += numbers[4 + 2 * i];
                        c.sums[i] += i128::from(numbers[5 + 2 * i]);
                    }
                };
                add(days.entry((day, entrypoint.clone())).or_default());
                add(groups.entry(entrypoint).or_default());
                Ok(true)
            };
            let read = (|| -> Result<bool> {
                // Whole sealed buckets from the snapshot, summed as SQLite would: a sum
                // past 64 bits sends the read to the entries, like SQLite's overflow error.
                let mut live_first = first;
                if let Some(sealed) = sealed
                    && first < last.min(sealed.cutoff)
                {
                    let end = last.min(sealed.cutoff);
                    if sealed.inexact(true, first, end) {
                        return Ok(false);
                    }
                    let want = sealed.filters(q);
                    // Rows come by bucket: sum one bucket's rows per entrypoint (failing
                    // on a sum past 64 bits, as SQLite's SUM does), then add the bucket to
                    // its day by interned id. Names are looked up once at the end.
                    let mut bucket_sums: Vec<(u32, [i64; 10])> = Vec::new();
                    let mut by_id: FastMap<u32, Calls> = FastMap::default();
                    let mut by_day: FastMap<(NaiveDate, u32), Calls> = FastMap::default();
                    let mut flush = |bucket: i64, sums: &mut Vec<(u32, [i64; 10])>| -> Result<bool> {
                        if sums.is_empty() {
                            return Ok(true);
                        }
                        let first = bucket * rollup::BUCKET_MS;
                        let day = date(first)?;
                        if date(first + rollup::BUCKET_MS - 1)? != day {
                            return Ok(false);
                        }
                        for (entrypoint, numbers) in sums.drain(..) {
                            by_day.entry((day, entrypoint)).or_default().add_numbers(&numbers);
                            by_id.entry(entrypoint).or_default().add_numbers(&numbers);
                        }
                        Ok(true)
                    };
                    let mut current = None;
                    for (i, row) in sealed.entrypoint_rollup(first, end).iter().enumerate() {
                        if i.is_multiple_of(4096) {
                            read::check()?;
                        }
                        if !want.entrypoint.accepts(row.entrypoint) || !want.dims(&row.totals.dims) {
                            continue;
                        }
                        let t = &row.totals;
                        if current != Some(t.bucket) {
                            if let Some(bucket) = current
                                && !flush(bucket, &mut bucket_sums)?
                            {
                                return Ok(false);
                            }
                            current = Some(t.bucket);
                        }
                        let row_numbers = [
                            i64::from(t.counts[0]),
                            i64::from(t.counts[1]),
                            i64::from(t.counts[2]),
                            i64::from(t.counts[3]),
                            i64::from(t.known[0]),
                            t.sums[0],
                            i64::from(t.known[1]),
                            t.sums[1],
                            i64::from(t.known[6]),
                            t.sums[6],
                        ];
                        let slot = match bucket_sums.iter().position(|(id, _)| *id == row.entrypoint) {
                            Some(slot) => slot,
                            None => {
                                bucket_sums.push((row.entrypoint, [0; 10]));
                                bucket_sums.len() - 1
                            }
                        };
                        let numbers = &mut bucket_sums[slot].1;
                        for (n, add) in numbers.iter_mut().zip(row_numbers) {
                            match n.checked_add(add) {
                                Some(sum) => *n = sum,
                                None => return Ok(false),
                            }
                        }
                    }
                    if let Some(bucket) = current
                        && !flush(bucket, &mut bucket_sums)?
                    {
                        return Ok(false);
                    }
                    for (entrypoint, calls) in by_id {
                        let name = sealed.name(entrypoint).unwrap_or_default();
                        groups.entry(name).or_default().absorb(&calls);
                    }
                    for ((day, entrypoint), calls) in by_day {
                        let name = sealed.name(entrypoint).unwrap_or_default();
                        days.entry((day, name)).or_default().absorb(&calls);
                    }
                    live_first = end;
                }
                if live_first < last {
                    let (sql, values) = rollup::filter(q, (live_first, last), false, true);
                    // Summing in SQLite fails on a total past 64 bits; then the entries are read instead.
                    let mut statement = conn.prepare_cached(&format!(
                        "SELECT bucket,entrypoint,SUM(observations),SUM(partial),SUM(missing),SUM(pricing_partial),
                           SUM(k0),SUM(s0),SUM(k1),SUM(s1),SUM(k6),SUM(s6)
                         FROM usage_entrypoint_rollup WHERE {sql} GROUP BY bucket,entrypoint"
                    ))?;
                    let mut rows = statement.query(rusqlite::params_from_iter(values))?;
                    while let Some(row) = rows.next()? {
                        read::check()?;
                        let mut numbers = [0_i64; 10];
                        for (i, number) in numbers.iter_mut().enumerate() {
                            match row.get_ref(2 + i)? {
                                rusqlite::types::ValueRef::Integer(n) => *number = n,
                                _ => return Ok(false),
                            }
                        }
                        if !bucket(&mut groups, &mut days, row.get(0)?, row.get(1)?, numbers)? {
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            })();
            complete = match read {
                Ok(complete) => complete,
                Err(e)
                    if e.downcast_ref::<rusqlite::Error>()
                        .is_some_and(|e| e.to_string().contains("integer overflow")) =>
                {
                    false
                }
                Err(e) => return Err(e),
            };
            if complete {
                for (low, high) in [(r.start, first * rollup::BUCKET_MS), (last * rollup::BUCKET_MS, r.end)] {
                    if low < high {
                        let (edge_sql, edge_values) =
                            filter(q, &Range { start: low, end: high, tz: r.tz.clone() }, "o");
                        entries(&mut groups, &mut days, &edge_sql, &edge_values)?;
                    }
                }
            }
        }
        if !complete {
            groups.clear();
            days.clear();
            entries(&mut groups, &mut days, &where_sql, &values)?;
        }
        if history::exists(conn)? {
            let (sql, values) = rollup::filter(q, history::buckets(r.start, r.end), false, true);
            let mut statement = conn.prepare_cached(&format!(
                "SELECT bucket,entrypoint,observations,partial,missing,pricing_partial,k0,s0,k1,s1,k6,s6 FROM {} WHERE {sql}",
                history::named("usage_history_entrypoints")
            ))?;
            let mut rows = statement.query(rusqlite::params_from_iter(values))?;
            while let Some(row) = rows.next()? {
                read::check()?;
                let day = date(row.get::<_, i64>(0)? * rollup::BUCKET_MS)?;
                let mut numbers = [0_i128; 10];
                for (i, number) in numbers.iter_mut().enumerate() {
                    *number = match row.get_ref(2 + i)? {
                        rusqlite::types::ValueRef::Integer(n) => i128::from(n),
                        rusqlite::types::ValueRef::Real(n) => n as i128,
                        _ => 0,
                    };
                }
                let entrypoint: String = row.get(1)?;
                let add = |c: &mut Calls| {
                    c.observations += numbers[0] as i64;
                    c.partial += numbers[1] as i64;
                    c.missing += numbers[2] as i64;
                    c.pricing_partial += numbers[3] as i64;
                    for i in 0..3 {
                        c.known[i] += numbers[4 + 2 * i] as i64;
                        c.sums[i] += numbers[5 + 2 * i];
                    }
                };
                add(days.entry((day, entrypoint.clone())).or_default());
                add(groups.entry(entrypoint).or_default());
            }
        }
    }
    read::check()?;
    let mut breakdown: Vec<_> = groups.into_iter().collect();
    breakdown.sort_by(|a, b| {
        b.1.sums[0].cmp(&a.1.sums[0]).then(b.1.observations.cmp(&a.1.observations)).then(a.0.cmp(&b.0))
    });
    let breakdown: Vec<Value> = breakdown
        .into_iter()
        .take(500)
        .map(|(id, calls)| {
            let mut value = calls.value();
            value["id"] = json!(id);
            value
        })
        .collect();
    let trend: Vec<Value> = days
        .into_iter()
        .map(|((day, id), calls)| {
            json!({"date":day.to_string(),"group":id,"observations":calls.observations,
                "unpriced":calls.observations-calls.known[0],"estimated_cost_nanos":calls.value()["estimated_cost_nanos"]})
        })
        .collect();
    Ok(json!({"range":{"start":r.start,"end":r.end,"timezone":r.tz.to_string()},"breakdown":breakdown,"trend":trend}))
}

/// Select bounded output before expanding aggregates into nested JSON. Large
/// journals can contain far more model/account/client groups than the UI shows.
fn top<T>(mut values: Vec<T>, limit: usize, compare: impl Fn(&T, &T) -> std::cmp::Ordering) -> Vec<T> {
    if values.len() > limit {
        values.select_nth_unstable_by(limit, &compare);
        values.truncate(limit);
    }
    values.sort_unstable_by(compare);
    values
}

fn breakdown_values(
    name: &str,
    groups: BTreeMap<Option<String>, Group>,
    client_models: &mut BTreeMap<Option<String>, BTreeMap<Option<String>, Metrics>>,
) -> Result<Vec<Value>> {
    read::check()?;
    let groups = top(groups.into_iter().collect::<Vec<_>>(), 500, |a, b| {
        b.1.metrics
            .cost()
            .cmp(&a.1.metrics.cost())
            .then(b.1.metrics.observations.cmp(&a.1.metrics.observations))
            .then(a.0.cmp(&b.0))
    });
    let mut values = Vec::with_capacity(groups.len());
    for (id, group) in groups {
        read::check()?;
        let mut value = group.metrics.value();
        if name == "client" {
            value["models"] = client_model_values(client_models.remove(&id).unwrap_or_default());
        }
        value["id"] = json!(id);
        value["accounts"] = json!(group.accounts.len());
        value["provider"] = json!(group.provider);
        values.push(value);
    }
    read::check()?;
    Ok(values)
}

/// A client's models, largest list price first: the model, its calls and its cost.
fn client_model_values(models: BTreeMap<Option<String>, Metrics>) -> Value {
    // None when nothing was priced or the sum left the supported range.
    let cost = |m: &Metrics| m.sums[0];
    let models = top(models.into_iter().collect::<Vec<_>>(), 50, |a, b| {
        cost(&b.1).cmp(&cost(&a.1)).then(b.1.observations.cmp(&a.1.observations)).then(a.0.cmp(&b.0))
    });
    models
        .into_iter()
        .map(|(id, m)| {
            json!({"id":id,"observations":m.observations,"unpriced":m.observations-m.known[0],"unpriced_reasons":m.unpriced_reasons,
                "estimated_cost_nanos":cost(&m).and_then(|n| i64::try_from(n).ok())})
        })
        .collect()
}

fn collect_facets(conn: &Connection, sql: &str, values: &[SqlValue], facets: &mut [BTreeSet<String>; 5]) -> Result<()> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query(rusqlite::params_from_iter(values))?;
    while let Some(row) = rows.next()? {
        read::check()?;
        for (i, facet) in facets.iter_mut().enumerate() {
            if let Some(value) = row.get::<_, Option<String>>(i)? {
                facet.insert(value);
            }
        }
    }
    Ok(())
}

fn facets(conn: &Connection, q: &Query, r: &Range, use_rollups: bool, sealed: Option<&Sealed>) -> Result<Value> {
    let mut facets: [BTreeSet<String>; 5] = Default::default();
    // Distinct dimension tuples keep memory tied to facets, not record count, and
    // retain raw-only origins whose canonical evidence is selected elsewhere.
    let client = dimension("client_id", "o");
    let raw = |range: &Range| {
        let (sql, values) = filter(q, range, "o");
        (
            format!(
                "SELECT DISTINCT o.provider,o.model,o.account_id,{client},o.source FROM usage_observations o INDEXED BY usage_event_time WHERE {sql}"
            ),
            values,
        )
    };
    match rollup::whole_buckets(r.start, r.end).filter(|_| use_rollups) {
        Some((first, last)) => {
            // Whole sealed buckets from the snapshot, the rest from the facets rollup.
            let live_first = match sealed {
                Some(sealed) if first < last.min(sealed.cutoff) => {
                    let want = sealed.filters(q);
                    // One flag per interned name and facet; names are copied once at the end.
                    let names = sealed.name_count();
                    let mut seen: [Vec<bool>; 5] = std::array::from_fn(|_| vec![false; names]);
                    for (i, row) in sealed.facets(first, last.min(sealed.cutoff)).iter().enumerate() {
                        if i.is_multiple_of(4096) {
                            read::check()?;
                        }
                        let dims = [row.dims[0], row.dims[1], row.dims[2], row.dims[3]];
                        if want.dims(&dims) && want.source.accepts(row.dims[4]) {
                            for (set, id) in seen.iter_mut().zip(row.dims) {
                                if let Some(flag) = set.get_mut(id as usize) {
                                    *flag = true;
                                }
                            }
                        }
                    }
                    for (facet, ids) in facets.iter_mut().zip(seen) {
                        for (id, _) in ids.iter().enumerate().filter(|(_, seen)| **seen) {
                            if let Some(name) = sealed.name_str(id as u32)
                                && !facet.contains(name)
                            {
                                facet.insert(name.to_owned());
                            }
                        }
                    }
                    last.min(sealed.cutoff).max(first)
                }
                _ => first,
            };
            if live_first < last {
                let (sql, values) = rollup::filter(q, (live_first, last), true, false);
                collect_facets(
                    conn,
                    &format!("SELECT DISTINCT provider,model,account_id,client,source FROM usage_facets WHERE {sql}"),
                    &values,
                    &mut facets,
                )?;
            }
            for (low, high) in [(r.start, first * rollup::BUCKET_MS), (last * rollup::BUCKET_MS, r.end)] {
                if low < high {
                    let (sql, values) = raw(&Range { start: low, end: high, tz: r.tz.clone() });
                    collect_facets(conn, &sql, &values, &mut facets)?;
                }
            }
        }
        None => {
            let (sql, values) = raw(r);
            collect_facets(conn, &sql, &values, &mut facets)?;
        }
    }
    if history::exists(conn)? {
        let (sql, values) = rollup::filter(q, history::buckets(r.start, r.end), true, false);
        collect_facets(
            conn,
            &format!(
                "SELECT DISTINCT provider,model,account_id,client,source FROM {} WHERE {sql}",
                history::named("usage_history_facets")
            ),
            &values,
            &mut facets,
        )?;
    }
    let mut out = serde_json::Map::new();
    let mut collector_labels = CollectorLabels::default();
    for (i, (name, values)) in
        ["providers", "models", "accounts", "clients", "sources"].into_iter().zip(facets).enumerate()
    {
        let mut items = Vec::new();
        for value in values.into_iter().take(500) {
            read::check()?;
            items.push(if matches!(i, 2 | 3) {
                let label = if i == 3 {
                    collector_labels.get(conn, &value)?.unwrap_or(&value).to_owned()
                } else {
                    value.clone()
                };
                json!({"id":value,"label":label})
            } else {
                json!(value)
            });
        }
        out.insert(name.into(), json!(items));
    }
    read::check()?;
    Ok(json!(out))
}

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;
