//! What was spent when, by provider and client: the forecast's history. It counts what the
//! dashboard's summary counts (proxy rollups, imported entries no proxy entry matched and
//! the totals kept after retention), but reads only the columns a forecast needs.
use super::rollup::BUCKET_MS;
use super::*;

/// One 15-minute bucket's cost for a provider and client; the names are positions in
/// [`Spent::names`].
#[derive(Clone, Copy)]
pub(crate) struct Row {
    /// When the bucket starts, in ms.
    pub at: i64,
    pub provider: Option<u32>,
    pub client: Option<u32>,
    pub nanos: i64,
}

/// Rows in no particular order; several can share a bucket and names.
#[derive(Default)]
pub(crate) struct Spent {
    names: Vec<String>,
    ids: HashMap<String, u32>,
    pub rows: Vec<Row>,
}

impl Spent {
    pub fn name(&self, id: Option<u32>) -> Option<&str> {
        self.names.get(id? as usize).map(String::as_str)
    }

    fn intern(&mut self, name: Option<&str>) -> Option<u32> {
        let name = name?;
        if let Some(id) = self.ids.get(name) {
            return Some(*id);
        }
        let id = self.names.len() as u32;
        self.names.push(name.to_string());
        self.ids.insert(name.to_string(), id);
        Some(id)
    }

    pub fn push(&mut self, at: i64, provider: Option<&str>, client: Option<&str>, nanos: i64) {
        let (provider, client) = (self.intern(provider), self.intern(client));
        self.rows.push(Row { at: at.div_euclid(BUCKET_MS) * BUCKET_MS, provider, client, nanos });
    }

    /// Time, provider, client and cost of every row of a statement.
    fn collect(&mut self, conn: &Connection, sql: &str, range: [i64; 2]) -> Result<()> {
        let mut statement = conn.prepare_cached(sql)?;
        let mut rows = statement.query(range)?;
        while let Some(row) = rows.next()? {
            read::check()?;
            let nanos = match row.get_ref(3)? {
                rusqlite::types::ValueRef::Integer(n) => n,
                // A sum past 64 bits; the dashboard reports it as out of range.
                rusqlite::types::ValueRef::Real(n) => n as i64,
                _ => continue,
            };
            if nanos != 0 {
                self.push(row.get(0)?, row.get_ref(1)?.as_str_or_null()?, row.get_ref(2)?.as_str_or_null()?, nanos);
            }
        }
        Ok(())
    }
}

pub(super) fn spent(conn: &Connection, start: i64, end: i64) -> Result<Spent> {
    let mut spent = Spent::default();
    let buckets = [start.div_euclid(BUCKET_MS), end.div_euclid(BUCKET_MS)];
    spent.collect(
        conn,
        &format!("SELECT bucket*{BUCKET_MS},provider,client,s0 FROM usage_rollup WHERE bucket>=?1 AND bucket<?2"),
        buckets,
    )?;
    spent.collect(
        conn,
        &format!(
            "SELECT o.event_at_ms,o.provider,{},o.cost_nanos FROM usage_entries o INDEXED BY usage_entries_imported
             WHERE o.event_at_ms>=?1 AND o.event_at_ms<?2 AND o.source<>'proxy' AND NOT {}",
            rollup::client("o"),
            history::proxy_matched(conn, "o")?
        ),
        [start, end],
    )?;
    if history::exists(conn)? {
        spent.collect(
            conn,
            &format!(
                "SELECT h.bucket*{BUCKET_MS},d.provider,d.client,h.s0 FROM {} WHERE h.bucket>=?1 AND h.bucket<?2",
                history::named("usage_history")
            ),
            buckets,
        )?;
    }
    Ok(spent)
}
