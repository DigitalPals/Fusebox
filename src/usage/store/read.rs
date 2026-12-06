//! Bounded independent reads: dropping a caller cancels its SQLite work, not just
//! the response future. Rust aggregation loops cooperate through `check()`.
use super::{Store, database_failure};
use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode, InterruptHandle};
use std::{
    cell::RefCell,
    fmt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{sync::OwnedSemaphorePermit, task::AbortHandle};

const QUEUE_TIMEOUT: Duration = Duration::from_secs(2);
// Unoptimised test builds on shared CI runners are many times slower than a release.
const EXECUTION_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 120 } else { 10 });
const CANCELLED: u8 = 1;
const EXPIRED: u8 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReadError {
    QueueTimeout,
    ExecutionTimeout,
    Cancelled,
}
impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::QueueTimeout => "Usage query queue deadline exceeded",
            Self::ExecutionTimeout => "Usage query execution deadline exceeded",
            Self::Cancelled => "Usage query cancelled",
        })
    }
}
impl std::error::Error for ReadError {}

#[derive(Clone, Copy)]
struct Budget {
    queue: Duration,
    execution: Duration,
}

struct Control {
    stopped: AtomicU8,
    deadline: Instant,
    interrupt: parking_lot::Mutex<Option<InterruptHandle>>,
    // A job can be queued in Tokio's blocking pool after admission. Keep its
    // permit here until it actually starts, so cancellation releases that slot
    // immediately even if all blocking threads are occupied.
    pending_permit: parking_lot::Mutex<Option<OwnedSemaphorePermit>>,
}
impl Control {
    fn check(&self) -> std::result::Result<(), ReadError> {
        match self.stopped.load(Ordering::Acquire) {
            CANCELLED => Err(ReadError::Cancelled),
            EXPIRED => Err(ReadError::ExecutionTimeout),
            _ if Instant::now() >= self.deadline => Err(ReadError::ExecutionTimeout),
            _ => Ok(()),
        }
    }
    fn stop(&self, reason: u8) {
        let _ = self.stopped.compare_exchange(0, reason, Ordering::AcqRel, Ordering::Acquire);
        self.pending_permit.lock().take();
        if let Some(handle) = self.interrupt.lock().as_ref() {
            handle.interrupt();
        }
    }
}

struct CancelOnDrop {
    control: Arc<Control>,
    abort: Option<AbortHandle>,
    complete: bool,
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.complete {
            self.control.stop(CANCELLED);
            if let Some(abort) = &self.abort {
                // This prevents a queued blocking job from starting. Running
                // jobs instead stop through SQLite interruption/cooperative checks.
                abort.abort();
            }
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Control>>> = const { RefCell::new(None) };
}
struct Scope(Option<Arc<Control>>);
impl Scope {
    fn enter(control: Arc<Control>) -> Self {
        Self(CURRENT.with(|current| current.replace(Some(control))))
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        CURRENT.with(|current| current.replace(self.0.take()));
    }
}

/// Direct/reference calculations outside a managed reader have no deadline.
pub(super) fn check() -> Result<()> {
    CURRENT.with(|current| {
        if let Some(control) = current.borrow().as_ref() {
            control.check()?;
        }
        Ok(())
    })
}

// SQLite's default busy timeout can otherwise retain a cancelled read for five
// seconds without calling the progress handler. Check cancellation while waiting.
fn busy(attempt: i32) -> bool {
    if attempt >= 500 || check().is_err() {
        return false;
    }
    std::thread::sleep(Duration::from_millis(10));
    check().is_ok()
}

/// Read-only connections kept open between reads, at most one per read slot, so a
/// read reuses its prepared statements, page cache and dictionaries instead of
/// opening the database again. Collector outboxes keep a connection per read.
pub(super) struct Pool {
    idle: parking_lot::Mutex<Vec<Connection>>,
    /// Set by shutdown: nothing is kept afterwards, every read opens its own.
    closed: AtomicBool,
    enabled: bool,
}

impl Pool {
    pub(super) const SIZE: usize = 4;

    pub(super) fn new(enabled: bool) -> Self {
        Self { idle: parking_lot::Mutex::new(Vec::new()), closed: AtomicBool::new(false), enabled }
    }

    fn take(&self) -> Option<Connection> {
        if !self.enabled || self.closed.load(Ordering::Acquire) {
            return None;
        }
        self.idle.lock().pop()
    }

    /// Keeps a connection whose read ended cleanly; anything else is closed.
    fn put(&self, conn: Connection) {
        if !self.enabled || self.closed.load(Ordering::Acquire) || !conn.is_autocommit() {
            return;
        }
        let mut idle = self.idle.lock();
        // Checked again under the lock: shutdown sets `closed` before draining.
        if idle.len() < Self::SIZE && !self.closed.load(Ordering::Acquire) {
            idle.push(conn);
        }
    }

    /// Closes every kept connection; later reads open and close their own.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let connections = std::mem::take(&mut *self.idle.lock());
        drop(connections);
    }
}

fn open(path: &Path, pooled: bool) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    super::configure_connection(&conn)?;
    #[cfg(test)]
    super::register_aggregates(&conn)?;
    conn.execute_batch("PRAGMA query_only=ON;")?;
    if pooled {
        // A bounded page cache per kept reader; no mmap, which would map the whole
        // file into each reader and can fault (SIGBUS) when the file shrinks.
        conn.execute_batch("PRAGMA cache_size=-4096; PRAGMA temp_store=MEMORY;")?;
    }
    Ok(conn)
}

pub(super) async fn run<F, R>(store: &Store, f: F) -> Result<R>
where
    F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
    R: Send + 'static,
{
    run_with_budget(store, Budget { queue: QUEUE_TIMEOUT, execution: EXECUTION_TIMEOUT }, f).await
}

async fn run_with_budget<F, R>(store: &Store, budget: Budget, f: F) -> Result<R>
where
    F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
    R: Send + 'static,
{
    let permit = tokio::time::timeout(budget.queue, store.read_slots.clone().acquire_owned())
        .await
        .map_err(|_| ReadError::QueueTimeout)?
        .context("usage readers closed")?;
    let control = Arc::new(Control {
        stopped: AtomicU8::new(0),
        deadline: Instant::now() + budget.execution,
        interrupt: parking_lot::Mutex::new(None),
        pending_permit: parking_lot::Mutex::new(Some(permit)),
    });
    let mut cancellation = CancelOnDrop { control: control.clone(), abort: None, complete: false };
    let path = store.path.clone();
    let health = store.health.clone();
    let pool = store.readers.clone();
    let worker_control = control.clone();
    let worker = tokio::task::spawn_blocking(move || {
        // Declared first so it is released last, after the connection is back.
        let _permit = worker_control.pending_permit.lock().take();
        worker_control.check()?;
        let _scope = Scope::enter(worker_control.clone());
        let mut connection: Option<Connection> = None;
        let result = (|| {
            let conn = match pool.take() {
                Some(conn) => connection.insert(conn),
                None => connection.insert(open(path.as_path(), pool.enabled)?),
            };
            *worker_control.interrupt.lock() = Some(conn.get_interrupt_handle());
            let progress = worker_control.clone();
            conn.progress_handler(1000, Some(move || progress.check().is_err()))?;
            conn.busy_handler(Some(busy))?;
            worker_control.check()?;
            conn.execute_batch("BEGIN;")?;
            worker_control.check()?;
            f(conn)
        })();
        if let Some(conn) = connection.take() {
            release(&pool, &worker_control, conn, result.is_ok());
        }
        // Preserve genuine storage failures. Expected cancellation/timeout may
        // surface as SQLITE_INTERRUPT or SQLITE_BUSY (inside the busy handler).
        let result = match worker_control.check() {
            Err(reason) if result.as_ref().err().is_none_or(interrupted_or_busy) => Err(reason.into()),
            _ => result,
        };
        if let Err(error) = &result
            && database_failure(error)
        {
            health.fail(error);
        }
        result
    });
    cancellation.abort = Some(worker.abort_handle());
    match tokio::time::timeout_at(tokio::time::Instant::from_std(control.deadline), worker).await {
        Ok(result) => {
            cancellation.complete = true;
            result.context("usage query worker panicked")?
        }
        Err(_) => {
            control.stop(EXPIRED);
            Err(ReadError::ExecutionTimeout.into())
        }
    }
}

/// Ends the read and returns the connection to the pool, or closes it. A connection
/// goes back only after a clean read whose transaction is gone, without this read's
/// interrupt handle or progress handler, so it can never pin the WAL or be stopped
/// by a later cancellation of this read.
fn release(pool: &Pool, control: &Control, mut conn: Connection, succeeded: bool) {
    let rolled_back = conn.is_autocommit() || conn.execute_batch("ROLLBACK").is_ok();
    // Detach under the lock: once cleared, `stop` can no longer reach this connection.
    *control.interrupt.lock() = None;
    let detached = conn.progress_handler(0, None::<fn() -> bool>).is_ok();
    // A stop that raced the end of the read may have interrupted the connection.
    let reusable = succeeded && rolled_back && detached && conn.is_autocommit() && control.check().is_ok();
    if reusable {
        pool.put(conn);
    }
}

fn interrupted_or_busy(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<rusqlite::Error>())
        .any(|e| matches!(e.sqlite_error_code(), Some(ErrorCode::OperationInterrupted | ErrorCode::DatabaseBusy)))
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
