//! Single-writer WAL actor and concurrent read-only WAL connection pool.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use crate::error::{StoreError, StoreResult};
use crate::events::UnsettledDeliveries;
#[cfg(any(test, feature = "test-support"))]
use crate::migrations::{AppliedMigration, list_applied_migrations};
use crate::migrations::{BUILTIN_MIGRATIONS, Migration, SchemaProfile, run_migrations_with_legacy};
use crate::sidecar::MainHealthReads;
use crate::tracker::IssueChanges;

/// Default event ring-buffer age retention (7 days in seconds).
pub const DEFAULT_EVENT_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;

/// Default event ring-buffer maximum retained rows.
pub const DEFAULT_EVENT_MAX_ROWS: usize = 50_000;

/// Default number of concurrent read-only WAL connections in the reader pool.
pub const DEFAULT_READER_POOL_SIZE: usize = 16;

/// Default bounded capacity of the single-writer actor queue.
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 1024;

/// SQLite PRAGMA busy timeout in milliseconds enforced on every connection.
pub const BUSY_TIMEOUT_MS: i64 = 5000;

const BUSY_RETRY_INITIAL_DELAY_MS: u64 = 1;
const BUSY_RETRY_MAX_DELAY_MS: u64 = 50;

pub(crate) fn is_sqlite_busy_or_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Retries a SQLite operation that may fail immediately with `SQLITE_BUSY` or
/// `SQLITE_LOCKED` without waiting for `busy_timeout` (for example, a
/// `SHARED -> EXCLUSIVE` lock-upgrade deadlock during concurrent
/// `PRAGMA journal_mode = WAL;` initialization on a new database).
pub(crate) fn retry_on_sqlite_busy<T, E, F>(mut op: F, is_busy: impl Fn(&E) -> bool) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    use std::time::{Duration, Instant};

    let budget = Duration::from_millis(BUSY_TIMEOUT_MS.cast_unsigned());
    let deadline = Instant::now() + budget;
    let mut delay_ms = BUSY_RETRY_INITIAL_DELAY_MS;

    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(err) if is_busy(&err) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(err);
                }
                let jitter_ms = fastrand::u64(0..=delay_ms);
                let sleep_ms = delay_ms
                    .saturating_add(jitter_ms)
                    .min(BUSY_RETRY_MAX_DELAY_MS);
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(Duration::from_millis(sleep_ms).min(remaining));
                delay_ms = delay_ms.saturating_mul(2).min(BUSY_RETRY_MAX_DELAY_MS);
            }
            Err(err) => return Err(err),
        }
    }
}

/// Configuration for opening a [`Store`].
#[derive(Debug, Clone)]
pub struct StoreConfig {
    /// Number of concurrent read-only WAL connections.
    pub reader_pool_size: usize,
    /// Bounded queue capacity for the single-writer actor.
    pub writer_queue_capacity: usize,
    /// Age retention window in seconds for the `events` ring buffer.
    pub event_retention_secs: i64,
    /// Maximum retained row count for the `events` ring buffer.
    pub event_max_rows: usize,
    /// Caller-supplied append-only migrations applied after those selected by the schema profile.
    pub extra_migrations: Vec<Migration>,
    /// Built-in migration subset applied for this daemon database (defaults to [`SchemaProfile::Full`]).
    pub schema_profile: SchemaProfile,
    /// Optional injected Unix timestamp used when recording newly applied migrations.
    pub initial_now_unix: Option<i64>,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            reader_pool_size: DEFAULT_READER_POOL_SIZE,
            writer_queue_capacity: DEFAULT_WRITER_QUEUE_CAPACITY,
            event_retention_secs: DEFAULT_EVENT_RETENTION_SECS,
            event_max_rows: DEFAULT_EVENT_MAX_ROWS,
            extra_migrations: Vec::new(),
            schema_profile: SchemaProfile::Full,
            initial_now_unix: None,
        }
    }
}

impl StoreConfig {
    /// Selects which built-in migration profile to apply when opening the store.
    pub const fn with_schema_profile(mut self, profile: SchemaProfile) -> Self {
        self.schema_profile = profile;
        self
    }
}

/// Applies the frozen SQLite PRAGMAs required on every writer connection.
pub fn configure_writer_connection(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    retry_on_sqlite_busy(
        || conn.execute_batch("PRAGMA journal_mode = WAL;"),
        is_sqlite_busy_or_locked,
    )?;
    conn.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA journal_size_limit = 67108864;",
    )?;
    verify_common_pragmas(conn)?;
    Ok(())
}

/// Applies the frozen SQLite PRAGMAs plus `query_only = ON` on every reader connection.
pub fn configure_reader_connection(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA query_only = ON;",
    )?;
    verify_common_pragmas(conn)?;
    let query_only: i64 = conn.query_row("PRAGMA query_only;", [], |row| row.get(0))?;
    if query_only != 1 {
        return Err(StoreError::PragmaVerificationFailed {
            pragma: "query_only",
            expected: "1".to_owned(),
            actual: query_only.to_string(),
        });
    }
    Ok(())
}

fn verify_common_pragmas(conn: &Connection) -> StoreResult<()> {
    let journal_mode: String = retry_on_sqlite_busy(
        || conn.query_row("PRAGMA journal_mode;", [], |row| row.get(0)),
        is_sqlite_busy_or_locked,
    )?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::PragmaVerificationFailed {
            pragma: "journal_mode",
            expected: "wal".to_owned(),
            actual: journal_mode,
        });
    }

    let synchronous: i64 = conn.query_row("PRAGMA synchronous;", [], |row| row.get(0))?;
    if synchronous != 1 {
        return Err(StoreError::PragmaVerificationFailed {
            pragma: "synchronous",
            expected: "1 (NORMAL)".to_owned(),
            actual: synchronous.to_string(),
        });
    }

    let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys;", [], |row| row.get(0))?;
    if foreign_keys != 1 {
        return Err(StoreError::PragmaVerificationFailed {
            pragma: "foreign_keys",
            expected: "1".to_owned(),
            actual: foreign_keys.to_string(),
        });
    }

    let busy_timeout: i64 = conn.query_row("PRAGMA busy_timeout;", [], |row| row.get(0))?;
    if busy_timeout != BUSY_TIMEOUT_MS {
        return Err(StoreError::PragmaVerificationFailed {
            pragma: "busy_timeout",
            expected: BUSY_TIMEOUT_MS.to_string(),
            actual: busy_timeout.to_string(),
        });
    }

    Ok(())
}

type WriterOp = Box<dyn FnOnce(&mut Connection) + Send + 'static>;

enum WriterCommand {
    Exec(WriterOp),
    Shutdown {
        reply: oneshot::Sender<StoreResult<()>>,
    },
}

fn open_reader_connection(path: &Path) -> StoreResult<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    configure_reader_connection(&conn)?;
    Ok(conn)
}

struct ReaderPool {
    path: PathBuf,
    semaphore: Arc<Semaphore>,
    conns: Arc<Mutex<Vec<Connection>>>,
    closed: Arc<AtomicBool>,
}

impl ReaderPool {
    fn open(path: &Path, size: usize) -> StoreResult<Self> {
        let initial = open_reader_connection(path)?;
        let mut conns = Vec::with_capacity(size.min(4));
        conns.push(initial);
        Ok(Self {
            path: path.to_path_buf(),
            semaphore: Arc::new(Semaphore::new(size)),
            conns: Arc::new(Mutex::new(conns)),
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn read<T, F>(&self, op: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StoreResult<T> + Send + 'static,
    {
        if self.closed.load(Ordering::Acquire) {
            return Err(StoreError::ReaderPoolClosed);
        }

        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StoreError::ReaderPoolClosed)?;

        let existing_conn = {
            let mut guard = self
                .conns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.closed.load(Ordering::Acquire) {
                return Err(StoreError::ReaderPoolClosed);
            }
            guard.pop()
        };

        let path = self.path.clone();
        let conns = Arc::clone(&self.conns);
        let closed = Arc::clone(&self.closed);

        tokio::task::spawn_blocking(move || {
            if closed.load(Ordering::Acquire) {
                return Err(StoreError::ReaderPoolClosed);
            }
            let conn = match existing_conn {
                Some(conn) => conn,
                None => open_reader_connection(&path)?,
            };
            let leased = LeasedReader {
                conn: Some(conn),
                conns,
                closed,
                _permit: permit,
            };
            leased
                .conn
                .as_ref()
                .ok_or(StoreError::ReaderPoolClosed)
                .and_then(op)
        })
        .await
        .map_err(|err| StoreError::TaskJoin(err.to_string()))?
    }

    fn close(&self) {
        self.semaphore.close();
        let mut guard = self
            .conns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.closed.store(true, Ordering::Release);
        guard.clear();
    }
}

struct LeasedReader {
    conn: Option<Connection>,
    conns: Arc<Mutex<Vec<Connection>>>,
    closed: Arc<AtomicBool>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for LeasedReader {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut guard = self
                .conns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.closed.load(Ordering::Acquire) {
                guard.push(conn);
            }
        }
    }
}

enum ShutdownProgress {
    Open,
    Closing,
    Draining {
        reply_rx: oneshot::Receiver<StoreResult<()>>,
    },
    Joining {
        join_task: Option<tokio::task::JoinHandle<Result<(), String>>>,
        writer_result: Option<StoreResult<()>>,
    },
    Done,
}

struct StoreInner {
    path: PathBuf,
    config: StoreConfig,
    writer_tx: mpsc::Sender<WriterCommand>,
    writer_slots: Arc<Semaphore>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    reader_pool: ReaderPool,
    shutdown_state: tokio::sync::Mutex<ShutdownProgress>,
    unsettled_deliveries: Arc<UnsettledDeliveries>,
    issue_changes: Arc<IssueChanges>,
    main_health_reads: Arc<MainHealthReads>,
}

/// Async handle to Foreman's SQLite WAL store.
///
/// Cloning `Store` is cheap and shares the underlying single-writer actor and
/// concurrent read-only WAL connection pool.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.inner.path)
            .field("reader_pool_size", &self.inner.config.reader_pool_size)
            .field(
                "event_retention_secs",
                &self.inner.config.event_retention_secs,
            )
            .field("event_max_rows", &self.inner.config.event_max_rows)
            .finish()
    }
}

impl Store {
    /// Opens a WAL-mode SQLite store and applies all built-in migrations.
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        Self::open_with_config(path, StoreConfig::default())
    }

    /// Opens (or creates) a WAL-mode SQLite store at `path` with custom configuration.
    pub fn open_with_config(path: impl AsRef<Path>, config: StoreConfig) -> StoreResult<Self> {
        let path = path.as_ref();
        validate_path_and_config(path, &config)?;

        let file_name = path.file_name().ok_or_else(|| StoreError::InvalidValue {
            field: "path",
            detail: format!("SQLite path must include a file name: {}", path.display()),
        })?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let canonical_parent = ensure_parent_dir_private(parent)?;
        let resolved_path = canonical_parent.join(file_name);

        prepare_private_sqlite_file(&resolved_path)?;

        let writer_flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut writer_conn = Connection::open_with_flags(&resolved_path, writer_flags)?;
        configure_writer_connection(&writer_conn)?;

        let builtin = config.schema_profile.builtin_migrations();
        let mut migrations = Vec::with_capacity(builtin.len() + config.extra_migrations.len());
        migrations.extend_from_slice(builtin);
        migrations.extend(config.extra_migrations.iter().cloned());

        let legacy_allowed = if config.schema_profile == SchemaProfile::Full {
            &[][..]
        } else {
            BUILTIN_MIGRATIONS
        };
        let now_unix = config
            .initial_now_unix
            .unwrap_or_else(|| chrono::Utc::now().timestamp());
        let applied =
            run_migrations_with_legacy(&mut writer_conn, &migrations, legacy_allowed, now_unix)?;
        if !applied.is_empty() {
            tracing::debug!(
                path = %resolved_path.display(),
                applied_count = applied.len(),
                "applied sqlite schema migrations"
            );
        }

        harden_sqlite_sidecars(&resolved_path)?;

        let reader_pool = ReaderPool::open(&resolved_path, config.reader_pool_size)?;

        let (writer_tx, writer_rx) = mpsc::channel::<WriterCommand>(config.writer_queue_capacity);
        let writer_slots = Arc::new(Semaphore::new(config.writer_queue_capacity));
        let unsettled_deliveries = Arc::<UnsettledDeliveries>::default();
        let writer_handle = spawn_writer_thread(
            writer_conn,
            writer_rx,
            Arc::clone(&writer_slots),
            Arc::clone(&unsettled_deliveries),
        )?;

        Ok(Self {
            inner: Arc::new(StoreInner {
                path: resolved_path,
                writer_slots,
                config,
                writer_tx,
                writer_handle: Mutex::new(Some(writer_handle)),
                reader_pool,
                shutdown_state: tokio::sync::Mutex::new(ShutdownProgress::Open),
                unsettled_deliveries,
                issue_changes: Arc::default(),
                main_health_reads: Arc::default(),
            }),
        })
    }

    /// Returns the path of the backing SQLite database file.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Returns the store configuration.
    pub fn config(&self) -> &StoreConfig {
        &self.inner.config
    }

    pub(crate) fn unsettled_deliveries(&self) -> &Arc<UnsettledDeliveries> {
        &self.inner.unsettled_deliveries
    }

    pub(crate) fn issue_changes(&self) -> &Arc<IssueChanges> {
        &self.inner.issue_changes
    }

    pub(crate) fn main_health_reads(&self) -> &Arc<MainHealthReads> {
        &self.inner.main_health_reads
    }

    /// Executes an atomic `BEGIN IMMEDIATE` write transaction on the dedicated writer thread.
    pub async fn write_tx<T, F>(&self, op: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StoreResult<T> + Send + 'static,
    {
        self.write_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = op(&tx)?;
            tx.commit()?;
            Ok(value)
        })
        .await
    }

    /// Executes a closure with exclusive access to the single writer connection.
    pub async fn write_conn<T, F>(&self, op: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> StoreResult<T> + Send + 'static,
    {
        // Waiting directly on mpsc can strand a slot on an unpolled future.
        // Keep backpressure separate so shutdown can always reserve after a dequeue.
        let slot = Arc::clone(&self.inner.writer_slots)
            .acquire_owned()
            .await
            .map_err(|_| StoreError::WriterClosed)?;

        let (reply_tx, reply_rx) = oneshot::channel();
        let cmd = WriterCommand::Exec(Box::new(move |conn| {
            drop(slot);
            let result = op(conn);
            let _ = reply_tx.send(result);
        }));

        self.inner
            .writer_tx
            .try_send(cmd)
            .map_err(|_| StoreError::WriterClosed)?;

        reply_rx.await.map_err(|_| StoreError::WriterClosed)?
    }

    /// Executes a read-only query concurrently on the WAL reader pool.
    pub async fn read<T, F>(&self, op: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StoreResult<T> + Send + 'static,
    {
        self.inner.reader_pool.read(op).await
    }

    /// Runs every query in the closure against the same WAL snapshot.
    pub async fn read_tx<T, F>(&self, op: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StoreResult<T> + Send + 'static,
    {
        self.read(move |conn| {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let value = op(&tx)?;
            tx.commit()?;
            Ok(value)
        })
        .await
    }

    /// Returns all migrations recorded in `_schema_migrations`.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn applied_migrations(&self) -> StoreResult<Vec<AppliedMigration>> {
        self.read(list_applied_migrations).await
    }

    /// Runs a non-blocking passive WAL checkpoint (`PRAGMA wal_checkpoint(PASSIVE)`).
    pub async fn wal_checkpoint_passive(&self) -> StoreResult<()> {
        self.write_conn(|conn| {
            conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
            Ok(())
        })
        .await
    }

    /// Runs passive checkpoints until shutdown is set, its sender closes, or the writer closes.
    pub fn spawn_wal_checkpoint_task(
        &self,
        interval: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let store = self.clone();
        tokio::spawn(async move {
            while tokio::time::timeout(interval, shutdown.wait_for(|&stop| stop))
                .await
                .is_err()
            {
                match store.wal_checkpoint_passive().await {
                    Ok(()) => {}
                    Err(StoreError::WriterClosed) => break,
                    Err(error) => tracing::warn!(%error, "periodic WAL checkpoint failed"),
                }
            }
        })
    }

    /// Gracefully drains all previously queued writes, releases abandoned webhook
    /// deliveries, closes the writer thread, and closes the reader connection pool.
    ///
    /// Cancellation-safe and resumable: if an in-flight `shutdown()` future is dropped
    /// at any `.await` point (including while waiting for bounded queue capacity or
    /// draining the writer thread), a subsequent `shutdown()` call resumes from the
    /// exact interrupted phase until shutdown completes. Calling `shutdown` after
    /// completion is a no-op returning `Ok(())`.
    pub async fn shutdown(&self) -> StoreResult<()> {
        let mut state = self.inner.shutdown_state.lock().await;

        loop {
            match &mut *state {
                ShutdownProgress::Open => {
                    self.inner.writer_slots.close();
                    *state = ShutdownProgress::Closing;
                }
                ShutdownProgress::Closing => match self.inner.writer_tx.reserve().await {
                    Ok(permit) => {
                        let (reply_tx, reply_rx) = oneshot::channel();
                        permit.send(WriterCommand::Shutdown { reply: reply_tx });
                        *state = ShutdownProgress::Draining { reply_rx };
                    }
                    Err(_) => {
                        *state = ShutdownProgress::Joining {
                            join_task: None,
                            writer_result: Some(Ok(())),
                        };
                    }
                },
                ShutdownProgress::Draining { reply_rx } => {
                    let writer_result = match reply_rx.await {
                        Ok(result) => result,
                        Err(_) => Err(StoreError::WriterClosed),
                    };
                    *state = ShutdownProgress::Joining {
                        join_task: None,
                        writer_result: Some(writer_result),
                    };
                }
                ShutdownProgress::Joining {
                    join_task,
                    writer_result,
                } => {
                    self.inner.reader_pool.close();

                    if join_task.is_none() {
                        let handle = {
                            let mut lock = self
                                .inner
                                .writer_handle
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            lock.take()
                        };
                        if let Some(handle) = handle {
                            *join_task = Some(tokio::task::spawn_blocking(move || {
                                handle
                                    .join()
                                    .map_err(|_| "writer thread panicked".to_owned())
                            }));
                        }
                    }

                    if let Some(task) = join_task.as_mut() {
                        let join_res = task.await;
                        *join_task = None;
                        match join_res {
                            Ok(Ok(())) => {}
                            Ok(Err(msg)) => {
                                *state = ShutdownProgress::Done;
                                return Err(StoreError::TaskJoin(msg));
                            }
                            Err(err) => {
                                *state = ShutdownProgress::Done;
                                return Err(StoreError::TaskJoin(err.to_string()));
                            }
                        }
                    }

                    let final_result = writer_result.take().unwrap_or(Ok(()));
                    *state = ShutdownProgress::Done;
                    return final_result;
                }
                ShutdownProgress::Done => return Ok(()),
            }
        }
    }
}

fn validate_path_and_config(path: &Path, config: &StoreConfig) -> StoreResult<()> {
    let path_str = path.to_string_lossy();
    if path_str.is_empty() || path_str == ":memory:" || path_str.starts_with("file::memory:") {
        return Err(StoreError::InvalidValue {
            field: "path",
            detail: "foreman-store requires a file-backed database path for WAL mode and concurrent readers".to_owned(),
        });
    }
    if config.reader_pool_size == 0 {
        return Err(StoreError::InvalidValue {
            field: "reader_pool_size",
            detail: "reader_pool_size must be at least 1".to_owned(),
        });
    }
    if config.writer_queue_capacity == 0 {
        return Err(StoreError::InvalidValue {
            field: "writer_queue_capacity",
            detail: "writer_queue_capacity must be at least 1".to_owned(),
        });
    }
    if config.event_retention_secs < 0 {
        return Err(StoreError::InvalidValue {
            field: "event_retention_secs",
            detail: "event_retention_secs must be non-negative".to_owned(),
        });
    }
    Ok(())
}

fn spawn_writer_thread(
    mut conn: Connection,
    mut rx: mpsc::Receiver<WriterCommand>,
    writer_slots: Arc<Semaphore>,
    unsettled_deliveries: Arc<UnsettledDeliveries>,
) -> StoreResult<JoinHandle<()>> {
    struct CloseOnDrop(Arc<Semaphore>);
    impl Drop for CloseOnDrop {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    std::thread::Builder::new()
        .name("foreman-store-writer".to_owned())
        .spawn(move || {
            let admission = CloseOnDrop(writer_slots);
            let mut shutdown_reply = None;
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    WriterCommand::Exec(op) => {
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&mut conn)))
                        {
                            // Existing permits can still enqueue after close. Drop their
                            // replies without running more writes on this connection.
                            admission.0.close();
                            rx.close();
                            drop(shutdown_reply.take());
                            while let Some(cmd) = rx.blocking_recv() {
                                drop(cmd);
                            }
                            drop(conn);
                            std::panic::resume_unwind(payload);
                        }
                    }
                    WriterCommand::Shutdown { reply } => {
                        // A write that reserved queue capacity before shutdown can push
                        // behind this command; after close(), recv drains it and returns
                        // None only once every outstanding permit is used or dropped.
                        rx.close();
                        shutdown_reply = Some(reply);
                    }
                }
            }
            if let Some(reply) = shutdown_reply {
                let release_res = unsettled_deliveries.release_abandoned(&conn);
                let checkpoint_res = conn
                    .execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
                    .map_err(StoreError::from);
                drop(conn);
                let _ = reply.send(release_res.and(checkpoint_res));
            }
        })
        .map_err(StoreError::Io)
}

#[cfg(unix)]
fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(unix)]
fn ensure_parent_dir_private(parent: &Path) -> StoreResult<PathBuf> {
    foreman_ipc::ensure_private_dir_tree(parent).map_err(|err| match err {
        foreman_ipc::IpcError::IoPath { source, .. } => StoreError::Io(source),
        other => StoreError::InvalidValue {
            field: "path",
            detail: other.to_string(),
        },
    })
}

#[cfg(unix)]
fn ensure_not_symlink_regular_file(file_path: &Path) -> StoreResult<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(file_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StoreError::InvalidValue {
                    field: "path",
                    detail: format!(
                        "refusing to open symlinked SQLite file: {}",
                        file_path.display()
                    ),
                });
            }
            if !meta.is_file() {
                return Err(StoreError::InvalidValue {
                    field: "path",
                    detail: format!("SQLite path is not a regular file: {}", file_path.display()),
                });
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StoreError::Io(err)),
    }
}

#[cfg(unix)]
fn harden_existing_file_in_place(file_path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    // Use lstat + chmod only (never open()/close() an fd) so any in-process
    // SQLite POSIX fcntl locks already held on the DB or -shm inode are preserved.
    if let Some(meta) = ensure_not_symlink_regular_file(file_path)? {
        let euid = foreman_ipc::current_euid();
        if meta.uid() != euid {
            return Err(StoreError::InvalidValue {
                field: "path",
                detail: format!(
                    "SQLite file {} is owned by uid {}, expected {euid}",
                    file_path.display(),
                    meta.uid()
                ),
            });
        }
        if (meta.permissions().mode() & 0o077) != 0 {
            std::fs::set_permissions(file_path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn prepare_private_sqlite_file(path: &Path) -> StoreResult<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let _ = ensure_not_symlink_regular_file(path)?;

    // Only open a descriptor when atomically creating a brand-new DB file
    // (where no SQLite POSIX lock can exist yet). On AlreadyExists, harden
    // via lstat/chmod without opening/closing any descriptor.
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            harden_existing_file_in_place(path)?;
        }
        Err(err) => return Err(StoreError::Io(err)),
    }

    harden_sqlite_sidecars(path)?;

    Ok(())
}

#[cfg(unix)]
fn harden_sqlite_sidecars(path: &Path) -> StoreResult<()> {
    for suffix in ["-wal", "-shm"] {
        let sidecar = sqlite_sidecar_path(path, suffix);
        harden_existing_file_in_place(&sidecar)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_parent_dir_private(parent: &Path) -> StoreResult<PathBuf> {
    std::fs::create_dir_all(parent)?;
    Ok(std::fs::canonicalize(parent)?)
}

#[cfg(not(unix))]
fn prepare_private_sqlite_file(_path: &Path) -> StoreResult<()> {
    Ok(())
}

#[cfg(not(unix))]
fn harden_sqlite_sidecars(_path: &Path) -> StoreResult<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use foreman_ipc::is_trusted_ancestor_meta;

    #[test]
    fn ancestor_trust_requires_root_or_euid_ownership_unconditionally() {
        const EUID: u32 = 1000;
        let cases = [
            (0, 0, 0o755, true, "root-owned 0755"),
            (EUID, 20, 0o755, true, "euid-owned 0755"),
            (EUID, 20, 0o700, true, "euid-owned 0700"),
            (0, 0, 0o1777, true, "root-owned sticky /tmp"),
            (EUID, 20, 0o1770, true, "euid-owned sticky group-writable"),
            (
                0,
                1,
                0o775,
                cfg!(target_os = "macos"),
                "root:daemon 0775 (/private/var/run on macOS)",
            ),
            (0, 20, 0o775, false, "root:staff 0775 untrusted group"),
            (2000, 20, 0o755, false, "unrelated-uid 0755"),
            (2000, 20, 0o700, false, "unrelated-uid 0700"),
            (2000, 20, 0o1777, false, "unrelated-uid sticky"),
            (0, 0, 0o777, false, "root-owned non-sticky world-writable"),
            (
                EUID,
                20,
                0o770,
                false,
                "euid-owned non-sticky group-writable",
            ),
        ];
        for (uid, gid, mode, expected, label) in cases {
            assert_eq!(
                is_trusted_ancestor_meta(uid, gid, mode, Some(EUID)),
                expected,
                "case: {label}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn schema_profiles_apply_scoped_migrations_and_configure_wal_limit() {
        use super::{Duration, Migration, SchemaProfile, Store, StoreConfig, watch};
        use tempfile::TempDir;

        let tmp = TempDir::new().unwrap();
        async fn has_table(store: &Store, name: &str) -> bool {
            let table = name.to_owned();
            store
                .read(move |conn| {
                    let count: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                        [&table],
                        |row| row.get(0),
                    )?;
                    Ok(count == 1)
                })
                .await
                .unwrap()
        }

        let foremand_store = Store::open_with_config(
            tmp.path().join("foremand.db"),
            StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
        )
        .unwrap();
        assert!(has_table(&foremand_store, "lanes").await);
        assert!(has_table(&foremand_store, "events").await);
        assert!(has_table(&foremand_store, "pr_files").await);
        assert!(has_table(&foremand_store, "pr_attention_timestamps").await);
        assert!(has_table(&foremand_store, "main_health_commits").await);
        assert!(has_table(&foremand_store, "pending_revocations").await);
        assert!(has_table(&foremand_store, "build_slots").await);
        assert!(has_table(&foremand_store, "port_leases").await);
        assert!(has_table(&foremand_store, "host_pressure_samples").await);
        assert!(has_table(&foremand_store, "repo_quotas").await);
        assert!(has_table(&foremand_store, "authority_state").await);
        assert!(has_table(&foremand_store, "authority_roles").await);
        assert!(has_table(&foremand_store, "findings").await);
        assert!(has_table(&foremand_store, "measure_tickets").await);
        assert!(has_table(&foremand_store, "measure_pr_decisions").await);
        assert!(!has_table(&foremand_store, "qa_runs").await);
        assert!(!has_table(&foremand_store, "pr_checks").await);
        let limit: i64 = foremand_store
            .write_conn(|conn| {
                conn.query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
                    .map_err(Into::into)
            })
            .await
            .unwrap();
        assert_eq!(limit, 67_108_864);
        foremand_store.wal_checkpoint_passive().await.unwrap();
        let (stop, listen) = watch::channel(false);
        let checkpoint = foremand_store.spawn_wal_checkpoint_task(Duration::from_secs(60), listen);
        stop.send(true).unwrap();
        checkpoint.await.unwrap();
        foremand_store.shutdown().await.unwrap();
        let (_stop, listen) = watch::channel(false);
        let checkpoint = foremand_store.spawn_wal_checkpoint_task(Duration::from_secs(1), listen);
        let result = tokio::time::timeout(Duration::from_secs(2), checkpoint).await;
        result.unwrap().unwrap();

        let qad_store = Store::open_with_config(
            tmp.path().join("qad.db"),
            StoreConfig::default().with_schema_profile(SchemaProfile::Qad),
        )
        .unwrap();
        assert!(has_table(&qad_store, "qa_runs").await);
        assert!(has_table(&qad_store, "pr_checks").await);
        assert!(!has_table(&qad_store, "lanes").await);
        assert!(!has_table(&qad_store, "issues").await);
        assert!(!has_table(&qad_store, "pr_files").await);
        assert!(!has_table(&qad_store, "pending_revocations").await);
        assert!(!has_table(&qad_store, "authority_state").await);
        assert!(!has_table(&qad_store, "findings").await);
        assert!(!has_table(&qad_store, "measure_pr_decisions").await);
        qad_store.shutdown().await.unwrap();

        let rev_store = Store::open_with_config(
            tmp.path().join("reviewerd.db"),
            StoreConfig {
                extra_migrations: vec![Migration::from_static(
                    100,
                    "reviewer_only",
                    "CREATE TABLE reviewer_only (id INTEGER PRIMARY KEY);",
                )],
                ..StoreConfig::default().with_schema_profile(SchemaProfile::Reviewerd)
            },
        )
        .unwrap();
        assert!(has_table(&rev_store, "reviewer_only").await);
        assert!(!has_table(&rev_store, "lanes").await);
        assert!(!has_table(&rev_store, "qa_runs").await);
        assert!(!has_table(&rev_store, "authority_state").await);
        assert!(!has_table(&rev_store, "findings").await);
        assert!(!has_table(&rev_store, "measure_pr_decisions").await);
        rev_store.shutdown().await.unwrap();

        let legacy_path = tmp.path().join("legacy.db");
        let legacy = Store::open(&legacy_path).unwrap();
        legacy.shutdown().await.unwrap();
        let upgraded = Store::open_with_config(
            &legacy_path,
            StoreConfig::default().with_schema_profile(SchemaProfile::Foremand),
        )
        .unwrap();
        assert!(has_table(&upgraded, "lanes").await);
        upgraded.shutdown().await.unwrap();

        let promoted_foremand = Store::open(tmp.path().join("foremand.db")).unwrap();
        assert!(has_table(&promoted_foremand, "qa_runs").await);
        assert!(has_table(&promoted_foremand, "pending_revocations").await);
        promoted_foremand.shutdown().await.unwrap();

        let promoted_qad = Store::open(tmp.path().join("qad.db")).unwrap();
        assert!(has_table(&promoted_qad, "qa_runs").await);
        assert!(has_table(&promoted_qad, "pending_revocations").await);
        promoted_qad.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn writer_panic_closes_admission_even_with_an_unpolled_waiter() {
        use super::{Store, StoreConfig, StoreError, oneshot};
        use std::pin::{Pin, pin};
        use std::task::{Context, Poll, Waker};

        fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
            future.poll(&mut Context::from_waker(Waker::noop()))
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_with_config(
            tmp.path().join("panic.db"),
            StoreConfig {
                writer_queue_capacity: 1,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        let (entered, ready) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        let mut blocker = pin!(store.write_conn(move |_| {
            entered.send(()).unwrap();
            gate.blocking_recv().unwrap();
            Ok(())
        }));
        assert!(poll_once(blocker.as_mut()).is_pending());
        ready.await.unwrap();

        // Dequeuing the panicking write assigns the only permit to the parked
        // waiter. Keep it unpolled until the next write has been refused.
        let mut panicking = pin!(store.write_conn::<(), _>(|_| panic!("injected writer panic")));
        assert!(poll_once(panicking.as_mut()).is_pending());
        let mut parked = Box::pin(store.write_conn(|_| Ok(())));
        assert!(poll_once(parked.as_mut()).is_pending());
        release.send(()).unwrap();
        blocker.await.unwrap();
        store.inner.writer_tx.closed().await;
        assert!(matches!(panicking.await, Err(StoreError::WriterClosed)));

        let result = poll_once(pin!(store.write_conn(|_| Ok(()))));
        assert!(
            matches!(result, Poll::Ready(Err(StoreError::WriterClosed))),
            "write after writer panic returned {result:?}"
        );
        drop(parked);
        assert!(matches!(
            store.shutdown().await,
            Err(StoreError::TaskJoin(_))
        ));
    }

    #[tokio::test]
    async fn writer_panic_discards_reserved_writes_and_shutdown_replies() {
        use super::{
            Arc, Connection, Semaphore, WriterCommand, mpsc, oneshot, spawn_writer_thread,
        };

        for shutdown_first in [false, true] {
            let (tx, rx) = mpsc::channel(4);
            let slots = Arc::new(Semaphore::new(tx.max_capacity()));
            let writer = spawn_writer_thread(
                Connection::open_in_memory().unwrap(),
                rx,
                Arc::clone(&slots),
                Arc::default(),
            )
            .unwrap();
            let late = tx.clone().reserve_owned().await.unwrap();
            let late_write = tx.clone().reserve_owned().await.unwrap();
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let shutdown = WriterCommand::Shutdown { reply: shutdown_tx };
            let panic = WriterCommand::Exec(Box::new(|_| panic!("injected writer panic")));
            let (first, second) = if shutdown_first {
                (shutdown, panic)
            } else {
                (panic, shutdown)
            };
            assert!(tx.send(first).await.is_ok());
            tx.closed().await;
            if !shutdown_first {
                assert!(slots.is_closed());
            }
            drop(late.send(second));
            let (write_tx, write_rx) = oneshot::channel();
            drop(late_write.send(WriterCommand::Exec(Box::new(move |_| {
                let _ = write_tx.send(());
            }))));
            assert!(writer.join().is_err());
            // Keep the store sender alive. Detect stranded commands before
            // awaiting their replies so a regression fails without a timeout.
            assert_eq!(
                tx.capacity(),
                tx.max_capacity(),
                "commands left after panic"
            );
            assert!(shutdown_rx.await.is_err());
            assert!(write_rx.await.is_err());
            drop(tx);
        }
    }

    #[tokio::test]
    async fn shutdown_drains_a_write_that_reserved_capacity_before_the_shutdown_command() {
        use super::{
            Arc, Connection, Semaphore, WriterCommand, mpsc, oneshot, spawn_writer_thread,
        };

        let (tx, rx) = mpsc::channel::<WriterCommand>(4);
        let slots = Arc::new(Semaphore::new(tx.max_capacity()));
        let writer = spawn_writer_thread(
            Connection::open_in_memory().unwrap(),
            rx,
            slots,
            Arc::default(),
        )
        .unwrap();

        let reserved = tx.clone().reserve_owned().await.unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        assert!(
            tx.send(WriterCommand::Shutdown { reply: shutdown_tx })
                .await
                .is_ok()
        );
        tx.closed().await;

        let (write_tx, write_rx) = oneshot::channel();
        drop(reserved.send(WriterCommand::Exec(Box::new(move |conn| {
            let _ = write_tx.send(conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0)));
        }))));
        // Without the last sender gone, a writer that already exited would leave the
        // write in the channel and this test would hang instead of failing.
        drop(tx);

        let written = write_rx
            .await
            .expect("a write holding a queue permit must run before shutdown completes");
        assert_eq!(written.unwrap(), 1);
        assert!(shutdown_rx.await.unwrap().is_ok());
        writer.join().unwrap();
    }
}
