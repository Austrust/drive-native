use crate::background::{BackgroundFailure, BackgroundSource};
use crate::{rpc::Rpc, wire::*};
use drive_core::download_jobs::DownloadFailureKind;
use drive_core::{Change, CommitCategory, DownloadTicket, Node, ReadHandle, Store};
use std::{
    collections::HashMap,
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command as Process, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
pub struct WorkerProcess {
    pub rpc: Arc<Rpc>,
    child: Child,
}
impl WorkerProcess {
    pub fn start(executable: &Path) -> io::Result<Self> {
        let (a, b) = UnixStream::pair()?;
        let fd: OwnedFd = b.into();
        let mut child = Process::new(executable)
            .arg("--ipc-stdin")
            .stdin(Stdio::from(fd))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        match Rpc::new(a) {
            Ok(rpc) => Ok(Self {
                rpc: Arc::new(rpc),
                child,
            }),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }
    pub(crate) fn before_cleanup(&mut self) -> crate::connection_diagnostics::ProcessState {
        use crate::connection_diagnostics::ProcessState;
        use std::os::unix::process::ExitStatusExt;
        match self.child.try_wait() {
            Ok(None) => ProcessState::Running,
            Ok(Some(status)) => ProcessState::Exited {
                code: status.code(),
                signal: status.signal(),
            },
            Err(_) => ProcessState::QueryFailed,
        }
    }
    pub fn stop(&mut self) {
        self.rpc.close();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}
impl Drop for WorkerProcess {
    fn drop(&mut self) {
        self.stop();
    }
}
#[derive(Clone, Debug)]
enum Invalidation {
    Inode(u64),
    Entry(u64, String),
    /// The whole committed namespace changed (a snapshot generation): one
    /// message replaces a per-node invalidation list that cannot fit the queue.
    All,
}

/// Non-blocking health of the runtime -> mount notification path (issue #27
/// residual). Deliberately not an IPC/D-Bus/JSON contract yet; the daemon health
/// surface and `crates/drive-runtime` consumers can use it without a schema
/// change. `notification_overflows()` remains the compatibility accessor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotificationHealth {
    /// Committed invalidations rejected by the bounded queue (dropped).
    pub overflows: u64,
    /// Snapshot commits published as one whole-namespace generation message.
    pub generation_invalidations: u64,
}

#[cfg(test)]
thread_local! {
    /// Test seam standing in for the daemon's stderr consumer (journald).
    static CAPTURED_EVENTS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Emit one structured `key=value` lifecycle line. The daemon writes it to
/// stderr, which systemd forwards to the journal; unit tests capture the same
/// line on the emitting thread instead of parsing process stderr.
fn emit_event(line: String) {
    #[cfg(test)]
    CAPTURED_EVENTS.with(|events| events.borrow_mut().push(line.clone()));
    eprintln!("{line}");
}

#[cfg(test)]
pub(crate) fn drain_captured_events() -> Vec<String> {
    CAPTURED_EVENTS.with(|events| std::mem::take(&mut *events.borrow_mut()))
}

#[derive(Default)]
struct Demand {
    readers: Vec<drive_fs::ReadCancellation>,
    keep: bool,
    foreground: bool,
    closed: bool,
}
struct Flight {
    demand: Mutex<Demand>,
    done: Mutex<Option<Result<(), i32>>>,
    changed: Condvar,
}
/// Outcome of one upload pass. `Gated` means the pass returned before it
/// inspected the queue, so it is not evidence that the queue recovered.
enum UploadPass {
    Gated,
    Ran(usize),
}
/// Result of one upload cycle: `ran` is false when every pass was gated and
/// `confirmed` counts the operations the server confirmed in this cycle.
struct CycleOutcome {
    ran: bool,
    confirmed: usize,
}
/// A new remote event can insert an id behind the cursor. Coalesce all wakes
/// during a pass into one follow-up pass without starving the tail of the tree.
#[derive(Default)]
struct DownloadScan {
    after: Option<String>,
    rescan: bool,
}
/// Idle poll interval of the upload worker. Signals and due retry deadlines
/// wake the worker earlier.
const UPLOAD_WAIT_INTERVAL: Duration = Duration::from_secs(1);
/// Upper bound on how long a hydration refresh may be deferred while uploads
/// keep progressing. Refresh enumerates durable download intent (pinned,
/// stale, retryable or a full-sync page), so running it after
/// every confirmed upload made each write pay that scan. Deferring it keeps
/// the intent durable and bounds its worst-case latency.
const UPLOAD_REFRESH_MAX_INTERVAL: Duration = Duration::from_secs(5);
/// How often the idle upload tick prunes durable bookkeeping (superseded
/// operations, terminal namespace history, applied inbox receipts). Startup and
/// operation commits already bound the steady state; this only ages out rows a
/// long-running mount would otherwise keep until the next restart. Pruning
/// never publishes a semantic journal change, so it cannot wake the UI.
const STORAGE_PRUNE_INTERVAL: Duration = Duration::from_secs(300);

/// Events applied per Store write-lease acquisition (issue #67 W2). Every chunk
/// is its own committed transaction, so this trades the longest single write
/// lease hold against WAL write amplification: 64-event chunks kept the lease
/// near 20 ms but multiplied physical writes on 1000-event catch-up batches
/// (~5x base, measured on the #67 harness), while 256-event chunks keep the
/// longest lease p95 ~76 ms and the extra write amplification close to the
/// per-event history maintenance itself. Receipts smaller than this stay one
/// transaction, exactly like `apply_next`.
const APPLY_CHUNK_EVENTS: usize = 256;

/// Invalidations are cheap point lookups but run under the same Store write
/// lease; slicing them keeps one large Pull from holding the lease for the scan
/// alone. This does not affect write amplification.
const INVALIDATION_SLICE_EVENTS: usize = 64;

/// Invalidations that describe the *pre-apply* namespace (old names and old
/// parents), collected in bounded slices.
fn collect_prior_invalidations(
    store: &drive_core::Store,
    events: &[drive_core::Event],
    invalidated_inodes: &mut Vec<u64>,
    invalidations: &mut Vec<(u64, String)>,
) {
    for event in events {
        let id = match &event.change {
            Change::Upsert(n) => &n.id,
            Change::Delete { id } => id,
        };
        if let Ok(old) = store.local_identity(id).and_then(|id| store.record(&id)) {
            // The old name, the changed object's attributes and the old parent
            // directory's attributes are all possibly cached.
            invalidated_inodes.push(old.ino);
            if let Some(p) = old.node.parent.as_deref() {
                if let Ok(p) = store.local_identity(p).and_then(|p| store.record(&p)) {
                    invalidated_inodes.push(p.ino);
                    invalidations.push((p.ino, old.node.name));
                }
            }
        }
    }
}

/// Invalidations that describe the *post-apply* namespace, collected in bounded
/// slices.
fn collect_applied_invalidations(
    store: &drive_core::Store,
    events: &[drive_core::Event],
    invalidated_inodes: &mut Vec<u64>,
    invalidations: &mut Vec<(u64, String)>,
) {
    for event in events {
        match &event.change {
            Change::Upsert(n) => {
                if let Ok(record) = store.record(&n.id) {
                    invalidated_inodes.push(record.ino);
                }
                if let Some(p) = n.parent.as_deref() {
                    if let Ok(p) = store.local_identity(p).and_then(|p| store.record(&p)) {
                        invalidated_inodes.push(p.ino);
                        invalidations.push((p.ino, n.name.clone()));
                    }
                }
            }
            Change::Delete { id } => {
                if let Ok(record) = store.record(id) {
                    invalidated_inodes.push(record.ino);
                }
            }
        }
    }
}
/// #59: maximum number of concurrent hydration worker RPCs. The worker can run
/// several jobs at once; bounding the mount side keeps a burst of cache misses
/// from creating unbounded "reply already claimed but RPC still running" work.
const MAX_CONCURRENT_HYDRATIONS: usize = 8;
/// #59: upper bound on admission queueing. A request whose reply is already
/// gone abandons earlier via its [`drive_fs::ReadCancellation`] token; this is
/// the last-resort bound for unbounded tokens (background hydration).
const HYDRATION_QUEUE_BUDGET: Duration = Duration::from_secs(30);

/// #59: pull-based hydration isolation counters. Pure atomic/mutex reads, safe
/// from a status or test path; no per-request logging is emitted here, so a
/// sustained storm cannot flood stderr/journald.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HydrateMetrics {
    /// Worker RPCs admitted and possibly still running.
    pub inflight: usize,
    /// Requests waiting for an admission slot (bounded, cancel-aware).
    pub waiting: usize,
    /// High-water mark of `inflight` since the bridge was created.
    pub peak: usize,
    /// Configured concurrency bound.
    pub max: usize,
    /// Total admissions granted.
    pub admitted: u64,
    /// Requests that abandoned while waiting for a slot (reply already gone).
    pub abandoned_waiting: u64,
    /// Requests whose reply was claimed / token cancelled while the RPC ran.
    pub abandoned_inflight: u64,
    /// Requests rejected before any expensive work because the reply deadline
    /// had already passed (queue/deadline check at the hydration entry point).
    pub expired_skips: u64,
    /// Cumulative admission wait (microseconds) and its maximum.
    pub queue_wait_us: u64,
    pub queue_wait_max_us: u64,
}

#[derive(Default)]
struct HydrationGateState {
    active: usize,
    waiting: usize,
    peak: usize,
}

/// #59: bounded, cancel-aware admission gate around hydration worker RPCs.
struct HydrationGate {
    state: Mutex<HydrationGateState>,
    changed: Condvar,
    max: AtomicUsize,
    admitted: AtomicU64,
    abandoned_waiting: AtomicU64,
    abandoned_inflight: AtomicU64,
    expired_skips: AtomicU64,
    queue_wait_us: AtomicU64,
    queue_wait_max_us: AtomicU64,
}
impl HydrationGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(HydrationGateState::default()),
            changed: Condvar::new(),
            max: AtomicUsize::new(MAX_CONCURRENT_HYDRATIONS),
            admitted: AtomicU64::new(0),
            abandoned_waiting: AtomicU64::new(0),
            abandoned_inflight: AtomicU64::new(0),
            expired_skips: AtomicU64::new(0),
            queue_wait_us: AtomicU64::new(0),
            queue_wait_max_us: AtomicU64::new(0),
        }
    }
    fn bound(&self) -> usize {
        self.max.load(Ordering::Relaxed)
    }
    fn set_bound(&self, max: usize) {
        let max = max.clamp(1, 64);
        self.max.store(max, Ordering::Relaxed);
        self.changed.notify_all();
    }
    fn note_expired_skip(&self) {
        self.expired_skips.fetch_add(1, Ordering::Relaxed);
    }
    fn note_abandoned_waiting(&self) {
        self.abandoned_waiting.fetch_add(1, Ordering::Relaxed);
    }
    fn note_abandoned_inflight(&self) {
        self.abandoned_inflight.fetch_add(1, Ordering::Relaxed);
    }
    fn note_admitted(&self, waited: Duration) {
        self.admitted.fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(waited.as_micros()).unwrap_or(u64::MAX);
        self.queue_wait_us.fetch_add(micros, Ordering::Relaxed);
        self.queue_wait_max_us
            .fetch_max(micros, Ordering::Relaxed);
    }
    fn try_acquire(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.active >= self.bound() {
            return false;
        }
        state.active += 1;
        state.peak = state.peak.max(state.active);
        true
    }
    fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.active = state.active.saturating_sub(1);
        drop(state);
        self.changed.notify_one();
    }
    fn wait_slice(&self) {
        let mut state = self.state.lock().unwrap();
        state.waiting += 1;
        let (state, _) = self
            .changed
            .wait_timeout(state, Duration::from_millis(25))
            .unwrap();
        let mut state = state;
        state.waiting = state.waiting.saturating_sub(1);
    }
    fn metrics(&self) -> HydrateMetrics {
        let state = self.state.lock().unwrap();
        HydrateMetrics {
            inflight: state.active,
            waiting: state.waiting,
            peak: state.peak,
            max: self.bound(),
            admitted: self.admitted.load(Ordering::Relaxed),
            abandoned_waiting: self.abandoned_waiting.load(Ordering::Relaxed),
            abandoned_inflight: self.abandoned_inflight.load(Ordering::Relaxed),
            expired_skips: self.expired_skips.load(Ordering::Relaxed),
            queue_wait_us: self.queue_wait_us.load(Ordering::Relaxed),
            queue_wait_max_us: self.queue_wait_max_us.load(Ordering::Relaxed),
        }
    }
}
/// #59: RAII admission slot released when the worker RPC returns (including
/// on cancellation), so an abandoned request can never pin a slot.
struct HydrationPermit<'a> {
    gate: &'a HydrationGate,
}
impl Drop for HydrationPermit<'_> {
    fn drop(&mut self) {
        self.gate.release();
    }
}

pub struct Bridge {
    pub store: Arc<drive_core::SharedStore>,
    recovery_gate: std::sync::RwLock<()>,
    event_gate: Mutex<()>,
    connection: Mutex<Arc<Rpc>>,
    initialization_task: Mutex<Option<String>>,
    initialization_session: Mutex<Option<initialization_owner::Session>>,
    session_pending: AtomicBool,
    flights: Mutex<HashMap<(String, String), Arc<Flight>>>,
    download_retry_clock: Mutex<crate::download_retry_clock::RetryClock>,
    /// Wakes flights waiting for a retry deadline when another flight
    /// publishes or clears a retry gate (#31).
    retry_wake: (Mutex<()>, Condvar),
    notify_hub: Arc<Mutex<Option<drive_fs::NotifyHub>>>,
    notifications: std::sync::mpsc::SyncSender<Invalidation>,
    /// Test-only capture of invalidations handed to the notification path, so a
    /// regression that stops publishing them cannot hide behind other green
    /// tests.
    #[cfg(test)]
    test_invalidations: Mutex<Vec<Invalidation>>,
    /// Committed invalidations rejected by the bounded notification queue.
    /// Non-zero means the mount suspended cacheable publication for one quiet
    /// lease window and then resumed; it never needs a restart (#27).
    notification_overflows: AtomicU64,
    /// Snapshot commits published as one whole-namespace generation message
    /// (per-node message sets above `SNAPSHOT_GENERATION_THRESHOLD`). Exposed
    /// through [`Bridge::notification_health`].
    generation_invalidations: AtomicU64,
    /// Bumped whenever the automatic recovery journal changes (#10); the
    /// desktop status sample includes it so recovery progress refreshes the
    /// overview without a control-plane revision.
    recovery_revision: AtomicU64,
    pub downloads: AtomicUsize,
    pub download_failures_seen: AtomicUsize,
    pub last_download_failure: Mutex<Option<(DownloadFailureKind, Option<u32>)>>,
    upload_signal: (Mutex<bool>, Condvar),
    recheck_requested: AtomicBool,
    /// Issue #58: latched by the attempt watchdog when a business-progress
    /// stall forced the connection closed. The supervisor converts it into an
    /// `attempt_stalled` diagnostic plus a bounded rebuild.
    attempt_stalled: AtomicBool,
    /// #57-B: bounded execution budget for one read-only reconcile RPC attempt.
    /// A timed-out reconcile releases the single serial lane while the durable
    /// `uncertain` intent and its unknown outcome are retained, never replayed.
    namespace_reconcile_budget_ms: AtomicU64,
    namespace_reconcile_attempts: AtomicU64,
    namespace_reconcile_timeouts: AtomicU64,
    /// #59: bounded and accounted hydration worker admission (read/RPC lane).
    hydration_gate: HydrationGate,
    /// Test-only observation of how many hydration refreshes ran.
    #[cfg(test)]
    refresh_runs: AtomicUsize,
    failure: Mutex<Option<BackgroundFailure>>,
    /// Last concrete reason a pending upload could not start. Unlike
    /// `failure` this is resolved state, cleared as soon as the queue is
    /// startable again, so it can name the blocking path/operation.
    pub upload_block: Mutex<Option<String>>,
    pub cache_error: Mutex<Option<String>>,
    pub initialization: Arc<crate::initialization::Tracker>,
    /// Issue #50: task-scoped exclusion rules plus the derived namespace
    /// index. The index is rebuilt after every namespace swap (initialization
    /// install, recovery snapshot, applied pull). Empty rules keep every check
    /// a constant-time no-op.
    exclusion: std::sync::RwLock<Arc<drive_core::exclude::ExclusionState>>,
    /// Issue #90-A: restartable, bounded cache-maintenance state for the cache
    /// loop. The Store/flights locks are released between windows, so a large
    /// blob/draft directory is re-verified in batches and the round resumes on
    /// the next wakeup instead of running one long scan under the locks.
    maintenance: Mutex<CacheMaintenance>,
}

/// Issue #90-A: phases of one bounded cache-maintenance round. The candidate
/// inventory is discovered without the Store lock; every other phase is a
/// short, independently measured lock window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MaintenancePhase {
    #[default]
    Retire,
    Reclaim,
    PruneDrafts,
    SweepDraftFiles,
    Quarantine,
    Usage,
}

/// Issue #90-A: restartable progress for the cache loop. `maintain_cache`
/// performs at most `GC_MAX_WINDOWS_PER_CALL` windows per call; when the budget
/// is exhausted this cursor keeps the remaining work for the next call.
#[derive(Default)]
struct MaintenanceCursor {
    phase: MaintenancePhase,
    /// Lock-free blob inventory: candidate identities, sizes and logical total.
    blobs: Vec<drive_core::cache_policy::BlobEntry>,
    blob_sizes: std::collections::HashMap<String, u64>,
    blob_total_bytes: u64,
    blob_pos: usize,
    blob_removed_bytes: u64,
    removed_bytes: u64,
    released: Vec<String>,
    /// Inodes for cache bodies released by this round, mapped while the Store
    /// lock is held; the caller queues one Inode invalidation per entry after
    /// every lock is released (legacy `maintain_cache` behaviour, #90-A fix).
    pending_inodes: Vec<u64>,
    clean_draft_rows: u64,
    clean_draft_commits: u64,
    draft_files_removed: u64,
    /// This round performs the periodic full calibration (usage is measured
    /// with a locked walk instead of the lock-free inventory).
    calibrate_round: bool,
    orphan_due: bool,
}

/// Issue #90-A: completed-round memo used for the no-progress pressure backoff.
struct MaintenanceMemo {
    revision: u64,
    at: std::time::Instant,
    progress: u64,
    trim: drive_core::cache_policy::CacheTrim,
}

#[derive(Default)]
struct CacheMaintenance {
    cursor: Option<MaintenanceCursor>,
    memo: Option<MaintenanceMemo>,
    /// Rounds since the last locked calibration/`quarantine` pass. Both are
    /// periodic: the orphan pass is a full draft-directory walk and calibration
    /// re-measures usage through the locked path.
    rounds_since_calibration: u32,
}

/// Issue #90-A: a full recalibration round every N maintenance rounds. Policy,
/// limit and revision changes re-scan sooner because a new round always
/// re-discovers the inventory.
const MAINTENANCE_CALIBRATION_ROUNDS: u32 = 8;

/// #90-A: record one measured Store-lock hold.
fn record_store_lock_hold(
    stats: &mut drive_core::cache_policy::CacheMaintenanceStats,
    hold: std::time::Instant,
) {
    let elapsed = hold.elapsed().as_nanos() as u64;
    stats.max_store_lock_hold_ns = stats.max_store_lock_hold_ns.max(elapsed);
    stats.total_store_lock_hold_ns = stats.total_store_lock_hold_ns.saturating_add(elapsed);
}

fn store_window_wait(wait: std::time::Instant) -> u64 {
    wait.elapsed().as_nanos() as u64
}

impl Bridge {
    pub fn transfer_entries(&self) -> Vec<crate::transfers::TransferEntry> {
        self.connection().transfers.entries()
    }
    /// Test-only: invalidations handed to the notification path so far.
    #[cfg(test)]
    pub(crate) fn test_invalidations(&self) -> Vec<Invalidation> {
        self.test_invalidations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
    /// Keep the returned peer alive while rendering synthetic transfers. The
    /// offline RPC's reader clears its own registry asynchronously on EOF.
    #[cfg(test)]
    pub(crate) fn test_transfer_registry(
        &self,
    ) -> (Arc<crate::transfers::TransferRegistry>, UnixStream) {
        let (socket, peer) = UnixStream::pair().unwrap();
        let rpc = Arc::new(Rpc::new(socket).unwrap());
        let registry = rpc.transfers.clone();
        *self.connection.lock().unwrap() = rpc;
        (registry, peer)
    }
    pub fn transfer_revision(&self) -> u64 {
        self.connection().transfers.revision()
    }

    fn connection(&self) -> Arc<Rpc> {
        self.connection.lock().unwrap().clone()
    }
    /// Stop/join the prior event loop before attaching. The mount, handles and
    /// SQLite writer survive. A changed restore requires verified initialization;
    /// a different selected scope is rejected.
    pub fn reconnect(&self, rpc: Arc<Rpc>, login: Login) -> io::Result<()> {
        let scope = serde_json::to_string(&login.scope)?;
        let restore = Self::authenticate(&rpc, login)?;
        self.attach(rpc, &restore, &scope)
    }
    /// Attach under the recovery gate, outside the supervisor control lock so
    /// pause/stop can interrupt network work. The supervisor rechecks generation.
    pub fn attach(&self, rpc: Arc<Rpc>, restore: &str, scope: &str) -> io::Result<()> {
        if self.initialization_task.lock().unwrap().is_some() {
            return self.attach_initialization_session(rpc, restore, scope);
        }
        // Initialization owners must take the write side before beginning or
        // completing a durable candidate. Keep the same gate -> Store ordering
        // as mutation dispatch, including while publishing the new connection.
        let _mutation = self.recovery_gate.read().unwrap();
        let blocked = {
            let mut store = self.store.lock().unwrap();
            store
                .bind_native_scope(restore, scope)
                .map_err(io::Error::other)?;
            drive_core::write_permissions::reset_session(&store).map_err(io::Error::other)?;
            store
                .initialization_writeback_blocked()
                .map_err(io::Error::other)?
        };
        let old = std::mem::replace(&mut *self.connection.lock().unwrap(), rpc);
        old.close();
        self.clear_all_failures();
        if !blocked {
            self.signal_upload();
        }
        Ok(())
    }

    pub fn connect(
        store: Arc<drive_core::SharedStore>,
        rpc: Arc<Rpc>,
        login: Login,
    ) -> io::Result<Self> {
        let scope = serde_json::to_string(&login.scope)?;
        let restore = Self::authenticate(&rpc, login)?;
        store
            .lock()
            .unwrap()
            .bind_native_scope(&restore, &scope)
            .map_err(io::Error::other)?;
        Self::from_connection(store, rpc)
    }
    pub fn authenticate(rpc: &Rpc, login: Login) -> io::Result<String> {
        let result = rpc.call(Command::Connect(login), Duration::from_secs(60))?;
        match result.body {
            Response::Connected { restore } => Ok(restore),
            Response::Failed { category } => Err(io::Error::new(
                match category.as_str() {
                    "transport" => io::ErrorKind::NotConnected,
                    "tls_or_configuration" => io::ErrorKind::InvalidInput,
                    _ => io::ErrorKind::PermissionDenied,
                },
                "native login was not accepted",
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid login response",
            )),
        }
    }
    /// Cached files remain mountable before credentials or a network exist.
    pub fn offline(store: Arc<drive_core::SharedStore>) -> io::Result<Self> {
        let (a, b) = UnixStream::pair()?;
        let rpc = Arc::new(Rpc::new(a)?);
        rpc.close();
        drop(b);
        Self::from_connection(store, rpc)
    }
    pub fn disconnect(&self) {
        self.connection().close();
    }
    pub fn active_downloads(&self) -> Vec<String> {
        self.flights
            .lock()
            .unwrap()
            .keys()
            .map(|(id, _)| id.clone())
            .collect()
    }
    pub fn cache_usage(&self) -> io::Result<drive_core::cache_policy::CacheUsage> {
        let active = self.active_downloads().into_iter().collect();
        self.store
            .lock()
            .unwrap()
            .cache_usage(unix_seconds(), &active)
            .map_err(io::Error::other)
    }
    pub(crate) fn cache_maintenance_pending(&self) -> bool {
        self.maintenance
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .cursor
            .is_some()
    }

    /// Issue #90-A: bounded, restartable cache maintenance.
    ///
    /// The legacy path ran `collect_garbage` + `content_bytes` + an optional
    /// second GC + `cache_usage` in one uninterrupted flights+Store lock hold,
    /// so every blob/draft directory walk and every clean-draft autocommit
    /// shared the same critical section. This path:
    /// 1. discovers blob candidates with **no lock held** (`scan_blob_inventory`),
    /// 2. re-verifies and reclaims them in windows of `GC_BLOB_BATCH_SIZE`,
    ///    re-reading the current keep-set/handles/active flights under the lock
    ///    before each deletion,
    /// 3. deletes clean-draft rows in `GC_CLEAN_DRAFT_BATCH_SIZE` transactions,
    /// 4. reuses that inventory for the usage accounting instead of walking the
    ///    directories again, with a periodic locked calibration,
    /// 5. releases the locks between windows and resumes a partially finished
    ///    round from the persisted cursor on the next call.
    ///
    /// The returned `CacheTrim` keeps the historical contract (revision,
    /// usage, released ids, reclaimed bytes) and adds additive metrics.
    pub fn maintain_cache(&self) -> io::Result<drive_core::cache_policy::CacheTrim> {
        use drive_core::cache_policy::{
            CacheMaintenanceStats, GC_BLOB_BATCH_SIZE,
            GC_CLEAN_DRAFT_BATCH_SIZE, GC_MAX_WINDOWS_PER_CALL, GC_NO_PROGRESS_BACKOFF,
            GC_ROUND_TIME_BUDGET, scan_blob_inventory,
        };
        let call_started = std::time::Instant::now();
        let mut stats = CacheMaintenanceStats::default();
        let mut maintenance = self
            .maintenance
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if maintenance.cursor.is_none() {
            // Lock-free revision mirror: any Store commit (including policy
            // edits, which are metadata writes) invalidates the backoff.
            let revision = self.store.local_revision();
            if let Some(memo) = &maintenance.memo {
                if memo.progress == 0
                    && memo.revision == revision
                    && memo.at.elapsed() < GC_NO_PROGRESS_BACKOFF
                {
                    stats.deferred = true;
                    let mut trim = memo.trim.clone();
                    trim.maintenance = stats;
                    return Ok(trim);
                }
            }
            let wait = std::time::Instant::now();
            let store = self
                .store
                .lock()
                .map_err(|_| io::Error::other("store lock poisoned"))?;
            stats.store_lock_windows += 1;
            stats.max_store_lock_wait_ns = store_window_wait(wait);
            let limit = store.cache_limit().map_err(io::Error::other)?;
            let revision = store.local_revision();
            drop(store);
            if limit == 0 {
                // Explicit no-eviction opt-out: match the legacy trim and report
                // usage without touching any directory.
                let active = std::collections::HashSet::new();
                let usage = self
                    .store
                    .lock()
                    .map_err(|_| io::Error::other("store lock poisoned"))?
                    .cache_usage(unix_seconds(), &active)
                    .map_err(io::Error::other)?;
                stats.store_lock_windows += 1;
                return Ok(drive_core::cache_policy::CacheTrim {
                    revision,
                    usage,
                    released: Vec::new(),
                    reclaimed_bytes: 0,
                    maintenance: stats,
                });
            }
            // The expensive directory traversal runs with no lock held; the
            // locked windows below re-verify every candidate against the current
            // reference set before deleting it.
            let inventory = scan_blob_inventory(&self.store.root()).map_err(io::Error::other)?;
            stats.blobs_discovered = inventory.entries.len() as u64;
            stats.blob_bytes_discovered = inventory.total_bytes;
            let calibrate_round = maintenance.memo.as_ref().is_none_or(|memo| memo.revision != revision)
                || maintenance.rounds_since_calibration >= MAINTENANCE_CALIBRATION_ROUNDS;
            let orphan_due = maintenance.rounds_since_calibration >= MAINTENANCE_CALIBRATION_ROUNDS;
            maintenance.cursor = Some(MaintenanceCursor {
                blobs: inventory.entries,
                blob_sizes: inventory.sizes,
                blob_total_bytes: inventory.total_bytes,
                calibrate_round,
                orphan_due,
                ..MaintenanceCursor::default()
            });
            stats.rounds = 1;
        } else {
            stats.resumed = true;
            stats.rounds = 1;
            if let Some(cursor) = &maintenance.cursor {
                stats.blobs_discovered = cursor.blobs.len() as u64;
                stats.blob_bytes_discovered = cursor.blob_total_bytes;
            }
        }
        let mut windows = 0u32;
        let mut produced: Option<drive_core::cache_policy::CacheTrim> = None;
        /// Inodes released during this call, queued only once no lock is held.
        let mut released_inodes: Vec<u64> = Vec::new();
        while windows < GC_MAX_WINDOWS_PER_CALL as u32
            && call_started.elapsed() < GC_ROUND_TIME_BUDGET
        {
            let cursor = maintenance.cursor.as_mut().expect("maintenance cursor");
            match cursor.phase {
                MaintenancePhase::Retire => {
                    let wait = std::time::Instant::now();
                    let mut store = self
                        .store
                        .lock()
                        .map_err(|_| io::Error::other("store lock poisoned"))?;
                    stats.store_lock_windows += 1;
                    stats.max_store_lock_wait_ns =
                        stats.max_store_lock_wait_ns.max(store_window_wait(wait));
                    windows += 1;
                    let hold = std::time::Instant::now();
                    store
                        .gc_retire_retired_pointers()
                        .map_err(io::Error::other)?;
                    drop(store);
                    record_store_lock_hold(&mut stats, hold);
                    cursor.phase = MaintenancePhase::Reclaim;
                }
                MaintenancePhase::Reclaim => {
                    if cursor.blob_pos >= cursor.blobs.len() {
                        cursor.phase = MaintenancePhase::PruneDrafts;
                        continue;
                    }
                    let end = (cursor.blob_pos + GC_BLOB_BATCH_SIZE).min(cursor.blobs.len());
                    let batch = cursor.blobs[cursor.blob_pos..end].to_vec();
                    // Snapshot the active download flights inside the same window
                    // as the deletion, then hold Store while re-verifying.
                    let flights = self
                        .flights
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    stats.flights_lock_windows += 1;
                    let active: std::collections::HashSet<String> =
                        flights.keys().map(|(id, _)| id.clone()).collect();
                    let wait = std::time::Instant::now();
                    let mut store = self
                        .store
                        .lock()
                        .map_err(|_| io::Error::other("store lock poisoned"))?;
                    stats.store_lock_windows += 1;
                    stats.max_store_lock_wait_ns =
                        stats.max_store_lock_wait_ns.max(store_window_wait(wait));
                    windows += 1;
                    let hold = std::time::Instant::now();
                    let reclaim = store
                        .gc_reclaim_blobs(&batch, &active)
                        .map_err(io::Error::other)?;
                    drop(store);
                    drop(flights);
                    record_store_lock_hold(&mut stats, hold);
                    stats.blobs_examined = stats.blobs_examined.saturating_add(reclaim.examined);
                    stats.blobs_removed = stats.blobs_removed.saturating_add(reclaim.removed);
                    stats.max_blobs_per_window = stats.max_blobs_per_window.max(reclaim.examined);
                    stats.removed_bytes = stats.removed_bytes.saturating_add(reclaim.removed_bytes);
                    cursor.blob_removed_bytes =
                        cursor.blob_removed_bytes.saturating_add(reclaim.removed_bytes);
                    cursor.removed_bytes = cursor.removed_bytes.saturating_add(reclaim.removed_bytes);
                    cursor.blob_pos = end;
                }
                MaintenancePhase::PruneDrafts => {
                    let wait = std::time::Instant::now();
                    let mut store = self
                        .store
                        .lock()
                        .map_err(|_| io::Error::other("store lock poisoned"))?;
                    stats.store_lock_windows += 1;
                    stats.max_store_lock_wait_ns =
                        stats.max_store_lock_wait_ns.max(store_window_wait(wait));
                    windows += 1;
                    let hold = std::time::Instant::now();
                    let pruned = store
                        .prune_clean_drafts(GC_CLEAN_DRAFT_BATCH_SIZE)
                        .map_err(io::Error::other)?;
                    drop(store);
                    record_store_lock_hold(&mut stats, hold);
                    stats.clean_draft_rows = stats.clean_draft_rows.saturating_add(pruned.rows);
                    stats.clean_draft_commits =
                        stats.clean_draft_commits.saturating_add(pruned.commits);
                    stats.removed_bytes = stats.removed_bytes.saturating_add(pruned.file_bytes);
                    cursor.clean_draft_rows = cursor.clean_draft_rows.saturating_add(pruned.rows);
                    cursor.clean_draft_commits =
                        cursor.clean_draft_commits.saturating_add(pruned.commits);
                    cursor.removed_bytes = cursor.removed_bytes.saturating_add(pruned.file_bytes);
                    // A short batch means the clean-row set is exhausted; a full
                    // batch may have more on the next window.
                    if pruned.rows < GC_CLEAN_DRAFT_BATCH_SIZE as u64 {
                        cursor.phase = MaintenancePhase::SweepDraftFiles;
                    }
                }
                MaintenancePhase::SweepDraftFiles => {
                    let wait = std::time::Instant::now();
                    let mut store = self
                        .store
                        .lock()
                        .map_err(|_| io::Error::other("store lock poisoned"))?;
                    stats.store_lock_windows += 1;
                    stats.max_store_lock_wait_ns =
                        stats.max_store_lock_wait_ns.max(store_window_wait(wait));
                    windows += 1;
                    let hold = std::time::Instant::now();
                    let pruned = store
                        .prune_unreferenced_draft_files(GC_BLOB_BATCH_SIZE)
                        .map_err(io::Error::other)?;
                    drop(store);
                    record_store_lock_hold(&mut stats, hold);
                    stats.draft_files_removed =
                        stats.draft_files_removed.saturating_add(pruned.files);
                    stats.removed_bytes = stats.removed_bytes.saturating_add(pruned.bytes);
                    cursor.draft_files_removed =
                        cursor.draft_files_removed.saturating_add(pruned.files);
                    cursor.removed_bytes = cursor.removed_bytes.saturating_add(pruned.bytes);
                    if pruned.exhausted {
                        cursor.phase = MaintenancePhase::Quarantine;
                    }
                }
                MaintenancePhase::Quarantine => {
                    if cursor.orphan_due {
                        // Issue #60 recovery path: bounded-frequency full draft
                        // pass, kept as a periodic calibration rather than a
                        // per-round cost.
                        let wait = std::time::Instant::now();
                        let mut store = self
                            .store
                            .lock()
                            .map_err(|_| io::Error::other("store lock poisoned"))?;
                        stats.store_lock_windows += 1;
                        stats.max_store_lock_wait_ns =
                            stats.max_store_lock_wait_ns.max(store_window_wait(wait));
                        windows += 1;
                        let hold = std::time::Instant::now();
                        store
                            .collect_orphan_drafts(unix_seconds())
                            .map_err(io::Error::other)?;
                        drop(store);
                        record_store_lock_hold(&mut stats, hold);
                    }
                    cursor.phase = MaintenancePhase::Usage;
                }
                MaintenancePhase::Usage => {
                    let calibrate = cursor.calibrate_round;
                    let result =
                        self.maintenance_usage_snapshot(cursor, &mut stats, calibrate, true)?;
                    // Progress is read after the release step: a round that only
                    // evicted cache bodies did make progress and must not enter
                    // the no-progress backoff.
                    let progress = cursor.removed_bytes
                        + cursor.clean_draft_rows
                        + cursor.draft_files_removed
                        + cursor.released.len() as u64;
                    released_inodes.append(&mut cursor.pending_inodes);
                    maintenance.memo = Some(MaintenanceMemo {
                        revision: result.revision,
                        at: std::time::Instant::now(),
                        progress,
                        trim: result.clone(),
                    });
                    maintenance.rounds_since_calibration = if calibrate {
                        0
                    } else {
                        maintenance.rounds_since_calibration.saturating_add(1)
                    };
                    maintenance.cursor = None;
                    produced = Some(result);
                    break;
                }
            }
        }
        if let Some(mut result) = produced {
            for ino in released_inodes.drain(..) {
                self.enqueue_invalidation(Invalidation::Inode(ino));
                result.maintenance.released_inode_invalidations =
                    result.maintenance.released_inode_invalidations.saturating_add(1);
            }
            return Ok(result);
        }
        // The call budget was exhausted mid-round: keep the cursor, but still
        // return a consistent accounting snapshot so the cache loop can update
        // its pressure/debounce state. The next call resumes the round.
        let cursor = maintenance.cursor.as_mut().expect("maintenance cursor");
        released_inodes.append(&mut cursor.pending_inodes);
        let mut result =
            self.maintenance_usage_snapshot(cursor, &mut stats, false, false)?;
        for ino in released_inodes.drain(..) {
            self.enqueue_invalidation(Invalidation::Inode(ino));
            result.maintenance.released_inode_invalidations =
                result.maintenance.released_inode_invalidations.saturating_add(1);
        }
        Ok(result)
    }

    /// #90-A: one accounting window. Reuses the lock-free inventory (candidate
    /// sizes + logical blob bytes already tracked through the reclaim windows)
    /// instead of walking `blobs/` again. `calibrate` performs the periodic full
    /// locked measurement, which is the only remaining full-traversal window and
    /// runs once every `MAINTENANCE_CALIBRATION_ROUNDS` rounds.
    fn maintenance_usage_snapshot(
        &self,
        cursor: &mut MaintenanceCursor,
        stats: &mut drive_core::cache_policy::CacheMaintenanceStats,
        calibrate: bool,
        release: bool,
    ) -> io::Result<drive_core::cache_policy::CacheTrim> {
        use drive_core::cache_policy::CacheUsageInputs;
        let flights = self
            .flights
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        stats.flights_lock_windows += 1;
        let active: std::collections::HashSet<String> =
            flights.keys().map(|(id, _)| id.clone()).collect();
        let wait = std::time::Instant::now();
        let mut store = self
            .store
            .lock()
            .map_err(|_| io::Error::other("store lock poisoned"))?;
        stats.store_lock_windows += 1;
        stats.max_store_lock_wait_ns =
            stats.max_store_lock_wait_ns.max(store_window_wait(wait));
        drop(flights);
        let hold = std::time::Instant::now();
        let now = unix_seconds();
        let drafts = store.draft_usage(now).map_err(io::Error::other)?;
        let backups = store.backup_inventory().map_err(io::Error::other)?;
        let usage = if calibrate {
            stats.calibrated = true;
            store
                .cache_usage(now, &active)
                .map_err(io::Error::other)?
        } else {
            let blobs_bytes = cursor
                .blob_total_bytes
                .saturating_sub(cursor.blob_removed_bytes);
            store
                .cache_usage_with(
                    now,
                    &active,
                    CacheUsageInputs {
                        blobs_bytes: Some(blobs_bytes),
                        blob_sizes: Some(&cursor.blob_sizes),
                        drafts: Some(&drafts),
                        backups: Some(&backups),
                    },
                )
                .map_err(io::Error::other)?
        };
        let limit = store.cache_limit().map_err(io::Error::other)?;
        let mut released = cursor.released.clone();
        // #90-A: eviction is only allowed once the GC round completed (the
        // Usage phase), matching the legacy trim which released only after a
        // full collection pass. A budget-exhausted mid-round snapshot must stay
        // accounting-only: a body released there can still be selected as an
        // orphan by the remaining candidates of the *same* round, which makes
        // the round's output depend on the lock-free scan order.
        if release && limit != 0 && usage.over_target_bytes > 0 {
            // Issue #56B: local-only matches keep their cached bodies.
            let protected = {
                let state = self.exclusion_state();
                if state.is_active() {
                    state.current().excluded_node_ids().into_iter().collect()
                } else {
                    std::collections::HashSet::new()
                }
            };
            let (new_released, _projected) = store
                .release_over_limit(now, &active, &protected, usage.content_bytes, 256)
                .map_err(io::Error::other)?;
            // Map every newly released id to its inode inside the Store lock
            // (exactly the legacy trim step). The caller queues the
            // invalidations only after dropping Store/flights.
            for id in &new_released {
                if let Ok(record) = store.record(id) {
                    if !cursor.pending_inodes.contains(&record.ino) {
                        cursor.pending_inodes.push(record.ino);
                    }
                }
            }
            stats.released = stats.released.saturating_add(new_released.len() as u64);
            released.extend(new_released);
        }
        let revision = store.local_revision();
        let result = drive_core::cache_policy::CacheTrim {
            revision,
            usage,
            released: released.clone(),
            reclaimed_bytes: cursor.removed_bytes,
            maintenance: *stats,
        };
        cursor.released = released;
        drop(store);
        record_store_lock_hold(stats, hold);
        Ok(result)
    }
    pub fn release_content(&self, id: &str) -> io::Result<drive_core::ReleaseOutcome> {
        let flights = self.flights.lock().unwrap();
        if flights.keys().any(|(active, _)| active == id) {
            return Err(io::Error::other("file is being downloaded"));
        }
        let mut store = self.store.lock().unwrap();
        let ino = store.record(id).map_err(io::Error::other)?.ino;
        let outcome = store.release(id).map_err(io::Error::other)?;
        drop(store);
        drop(flights);
        self.enqueue_invalidation(Invalidation::Inode(ino));
        Ok(outcome)
    }
    fn from_connection(store: Arc<drive_core::SharedStore>, rpc: Arc<Rpc>) -> io::Result<Self> {
        let notify_hub: Arc<Mutex<Option<drive_fs::NotifyHub>>> = Arc::new(Mutex::new(None));
        let target = notify_hub.clone();
        let (notifications, rx) = std::sync::mpsc::sync_channel(1024);
        std::thread::spawn(move || {
            for message in rx {
                // The hub owns the publication gate, the kernel notifier and the
                // degraded/recovery fallback; delivery order is decided there.
                let Some(hub) = target.lock().unwrap().clone() else {
                    continue;
                };
                match message {
                    Invalidation::Inode(ino) => hub.invalidate_inode(ino),
                    Invalidation::Entry(parent, name) => hub.invalidate_entry(parent, &name),
                    Invalidation::All => hub.invalidate_all(),
                }
            }
        });
        Ok(Self {
            store,
            recovery_gate: std::sync::RwLock::new(()),
            event_gate: Mutex::new(()),
            initialization_task: Mutex::new(None),
            initialization_session: Mutex::new(None),
            session_pending: AtomicBool::new(false),
            connection: Mutex::new(rpc),
            flights: Mutex::new(HashMap::new()),
            download_retry_clock: Mutex::new(crate::download_retry_clock::RetryClock::default()),
            retry_wake: (Mutex::new(()), Condvar::new()),
            notify_hub,
            notifications,
            #[cfg(test)]
            test_invalidations: Mutex::new(Vec::new()),
            notification_overflows: AtomicU64::new(0),
            generation_invalidations: AtomicU64::new(0),
            recovery_revision: AtomicU64::new(0),
            downloads: AtomicUsize::new(0),
            download_failures_seen: AtomicUsize::new(0),
            last_download_failure: Mutex::new(None),
            upload_signal: (Mutex::new(false), Condvar::new()),
            recheck_requested: AtomicBool::new(false),
            attempt_stalled: AtomicBool::new(false),
            namespace_reconcile_budget_ms: AtomicU64::new(15_000),
            namespace_reconcile_attempts: AtomicU64::new(0),
            namespace_reconcile_timeouts: AtomicU64::new(0),
            hydration_gate: HydrationGate::new(),
            #[cfg(test)]
            refresh_runs: AtomicUsize::new(0),
            failure: Mutex::new(None),
            upload_block: Mutex::new(None),
            cache_error: Mutex::new(None),
            initialization: Arc::new(crate::initialization::Tracker::default()),
            exclusion: std::sync::RwLock::new(Arc::new(
                drive_core::exclude::ExclusionState::new(
                    drive_core::exclude::ExcludeRules::default(),
                ),
            )),
            maintenance: Mutex::new(CacheMaintenance::default()),
        })
    }
    /// Every upstream queue failure must suspend cacheable publication, not
    /// silently lose a committed mutation before it reaches the mount's hub.
    fn enqueue_invalidation(&self, invalidation: Invalidation) {
        #[cfg(test)]
        self.test_invalidations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(invalidation.clone());
        if !enqueue_invalidation(&self.notifications, &self.notify_hub, invalidation) {
            let overflows = self
                .notification_overflows
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            // Sample an overflow storm: log the first drop and then each power
            // of two, so journald gets bounded lines instead of one per drop.
            if overflows == 1 || overflows.is_power_of_two() {
                emit_event(format!(
                    "drive-native-bridge: event=notification_overflow overflows={} dropped={}",
                    overflows, overflows,
                ));
            }
        }
    }
    /// Committed invalidations dropped by the bounded notification queue.
    /// Observable for root diagnostics; the mount recovers without a restart.
    pub fn notification_overflows(&self) -> u64 {
        self.notification_overflows.load(Ordering::Relaxed)
    }
    /// #57-B: declared execution budget for a single read-only reconcile RPC.
    ///
    /// Pending-first already decides who starts; this budget bounds the damage
    /// an already-started reconcile can do to the single serial lane. The
    /// default (15 s) is far below the mutation RPC timeout so a stalled check
    /// cannot own the lane for the whole 120 s window.
    pub fn namespace_reconcile_budget(&self) -> Duration {
        Duration::from_millis(self.namespace_reconcile_budget_ms.load(Ordering::Relaxed))
    }
    /// #57-B: override the reconcile execution budget (tests inject a short
    /// budget so a stalled read-only reconcile releases the lane
    /// deterministically without sleeping for the production budget).
    pub fn set_namespace_reconcile_budget(&self, budget: Duration) {
        let millis = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        self.namespace_reconcile_budget_ms
            .store(millis.clamp(50, 600_000), Ordering::Relaxed);
    }
    /// #57-B/C: `(attempts, budget_timeouts, budget_ms)` of the read-only
    /// reconcile lane. A timeout increments the counter, keeps the durable
    /// `uncertain` intent and never replays the unknown remote operation.
    pub fn namespace_reconcile_metrics(&self) -> (u64, u64, u64) {
        (
            self.namespace_reconcile_attempts.load(Ordering::Relaxed),
            self.namespace_reconcile_timeouts.load(Ordering::Relaxed),
            self.namespace_reconcile_budget_ms.load(Ordering::Relaxed),
        )
    }
    /// #59: bounded hydration isolation snapshot (in-flight / waiting / peak /
    /// abandoned / expired skips / admission wait).
    pub fn hydrate_metrics(&self) -> HydrateMetrics {
        self.hydration_gate.metrics()
    }
    /// #59: override the hydration RPC concurrency bound (tests inject a small
    /// bound so the admission queue and abandonment paths are exercisable
    /// deterministically).
    pub fn set_hydration_concurrency(&self, max: usize) {
        self.hydration_gate.set_bound(max);
    }
    /// #59: cancel/deadline-aware admission for one hydration worker RPC.
    ///
    /// The request must have live demand (`download_abandoned` false). A waiter
    /// re-checks abandonment every 25 ms, so a read whose reply was already
    /// claimed by the drive-fs deadline watchdog never starts expensive work.
    fn acquire_hydration_slot(
        &self,
        node: &Node,
        flight: &Flight,
    ) -> Result<HydrationPermit<'_>, (i32, DownloadFailureKind, Option<u32>)> {
        let started = Instant::now();
        loop {
            if self.download_abandoned(node, flight) {
                self.hydration_gate.note_abandoned_waiting();
                return Err((libc::EINTR, DownloadFailureKind::Transport, None));
            }
            if started.elapsed() >= HYDRATION_QUEUE_BUDGET {
                // Last-resort bound for an unbounded (background) token: report
                // a retryable failure instead of queueing without bound.
                return Err((libc::EAGAIN, DownloadFailureKind::Transport, None));
            }
            if self.hydration_gate.try_acquire() {
                self.hydration_gate.note_admitted(started.elapsed());
                return Ok(HydrationPermit {
                    gate: &self.hydration_gate,
                });
            }
            self.hydration_gate.wait_slice();
        }
    }
    pub(crate) fn note_namespace_reconcile_attempt(&self) {
        self.namespace_reconcile_attempts
            .fetch_add(1, Ordering::Relaxed);
    }
    /// Rate-limited (first observation then powers of two) so a persistently
    /// stalled endpoint cannot flood stderr/journald; the counter stays exact.
    pub(crate) fn note_namespace_reconcile_timeout(&self, operation: &str, kind: &str) {
        let timeouts = self
            .namespace_reconcile_timeouts
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if timeouts == 1 || timeouts.is_power_of_two() {
            eprintln!(
                "drive-native namespace.reconcile_timeout op={operation} kind={kind} budget_ms={} outcome=unknown replay=false",
                self.namespace_reconcile_budget_ms.load(Ordering::Relaxed)
            );
        }
    }
    /// One non-blocking health snapshot of the notification path (#27 residual).
    /// Pure counter loads: safe from a diagnostic/status path and from tests.
    pub fn notification_health(&self) -> NotificationHealth {
        NotificationHealth {
            overflows: self.notification_overflows.load(Ordering::Relaxed),
            generation_invalidations: self.generation_invalidations.load(Ordering::Relaxed),
        }
    }
    /// Install the profile's exclusion rules. Must be called before
    /// initialization enumerates the namespace (see `Service::new`, #50).
    pub(crate) fn set_exclude_rules(&self, rules: drive_core::exclude::ExcludeRules) {
        self.set_exclusion_state(Arc::new(drive_core::exclude::ExclusionState::new(rules)));
    }
    /// Share the exclusion state built by `Service` with the mount and the
    /// namespace refresh points. The state keeps rules and index together, so a
    /// rebuild never races a reader between two locks.
    pub(crate) fn set_exclusion_state(
        &self,
        state: Arc<drive_core::exclude::ExclusionState>,
    ) {
        *self.exclusion.write().unwrap() = state;
    }
    /// Current exclusion state (rules plus index snapshot).
    pub(crate) fn exclusion_state(&self) -> Arc<drive_core::exclude::ExclusionState> {
        self.exclusion.read().unwrap().clone()
    }
    /// Snapshot the current rules so a worker can match without holding a lock.
    pub(crate) fn exclude_rules(&self) -> drive_core::exclude::ExcludeRules {
        self.exclusion_state().rules().clone()
    }
    /// True when the scheduler must keep `node_id` out of upload, download and
    /// cache passes. The FUSE read/write paths already answer ENOENT; this is
    /// the defense in depth for work that was queued before the rules applied.
    fn node_excluded(&self, node_id: &str) -> bool {
        let state = self.exclusion_state();
        if !state.is_active() {
            return false;
        }
        // #56B: `local_only` nodes are quiesced at the write path; the marked
        // set closes the window until the next index rebuild adds them.
        state.is_local_only_node(node_id) || state.current().node_excluded(node_id)
    }
    /// Rebuild the exclusion index after the committed namespace changed.
    ///
    /// Called after every namespace swap (owner initialization, recovery
    /// snapshot install, applied pull). Empty rules return before touching the
    /// store; a missing binding is a normal pre-attach state.
    fn refresh_exclusion(&self) {
        let state = self.exclusion_state();
        if !state.is_active() {
            return;
        }
        let root = match self.store.lock() {
            Ok(store) => match store.native_scope_root() {
                Ok(root) => root,
                Err(error) => {
                    eprintln!("drive-native exclude: cannot read scope root: {error}");
                    return;
                }
            },
            Err(_) => return,
        };
        let Some(root) = root else {
            return;
        };
        if let Err(error) = state.refresh_shared(&self.store, &root) {
            // Keep the previous index: an unavailable namespace is retried on
            // the next namespace swap rather than hiding every path.
            eprintln!("drive-native exclude: index refresh failed: {error}");
        }
    }
    /// Issue #50 (phase 4): hide the indexed excluded subtrees from the local
    /// view before the mount becomes visible. Purging only touches local rows;
    /// it never creates a remote delete journal entry. The caller has already
    /// built the index from the committed namespace.
    pub(crate) fn purge_excluded_from_store(&self) -> io::Result<()> {
        let state = self.exclusion_state();
        if !state.is_active() {
            return Ok(());
        }
        let ids = state.current().excluded_node_ids();
        if ids.is_empty() {
            return Ok(());
        }
        let _mutation = self.recovery_gate.write().unwrap();
        let mut store = self.store.lock().unwrap();
        let purged = store
            .purge_excluded_nodes(&ids)
            .map_err(io::Error::other)?;
        if purged > 0 {
            store.collect_garbage().map_err(io::Error::other)?;
            drive_core::exclude::trace_hit("mount-cleanup");
        }
        Ok(())
    }

    /// Issue #50 (phase 4), fixed for #56: unhide the rows a previous purge hid
    /// that the *current* rules no longer match.
    ///
    /// This used to run only when every rule had been removed, so deleting one
    /// of two rules left its paths hidden until the whole list was cleared and
    /// the mount restarted twice. The restore is now driven by the current match
    /// result: rows still matched by a remaining rule stay hidden and keep their
    /// `excluded_purged` marker for a later rule change. The predicate is the
    /// current hidden-mode policy, so #56B can pass the local-only predicate
    /// without changing the store.
    pub(crate) fn restore_excluded_from_store(&self) -> io::Result<()> {
        let rules = self.exclusion_state().rules().clone();
        let _mutation = self.recovery_gate.write().unwrap();
        let mut store = self.store.lock().unwrap();
        if store
            .restore_unexcluded_nodes(|path, is_dir| rules.matches(path, is_dir))
            .map_err(io::Error::other)?
            > 0
        {
            drive_core::exclude::trace_hit("mount-restore");
        }
        Ok(())
    }
    /// Issue #56B: drop queued sync work for `local_only` matches at mount time
    /// while keeping the nodes, inodes, drafts and cached bodies usable. Rebuilds
    /// the index against the committed namespace first so a rule change is
    /// reflected without waiting for the next namespace swap.
    pub(crate) fn quiesce_local_only_from_store(&self, root: &str) -> io::Result<()> {
        let state = self.exclusion_state();
        if !state.is_active() || state.hides() {
            return Ok(());
        }
        let _mutation = self.recovery_gate.write().unwrap();
        let mut store = self.store.lock().unwrap();
        state.refresh(&store, root).map_err(io::Error::other)?;
        let ids = state.current().excluded_node_ids();
        let quiesced = store
            .quiesce_local_only_nodes(&ids)
            .map_err(io::Error::other)?;
        if quiesced > 0 {
            drive_core::exclude::trace_hit(&format!(
                "local-only quiesce ({quiesced} nodes)"
            ));
        }
        Ok(())
    }
    /// Above this many per-node invalidations one generation message is cheaper
    /// and bounded: a snapshot commit touches every node, and one message per
    /// inode/entry cannot fit the bounded delivery queue (210k nodes ≈ 420k
    /// messages).
    const SNAPSHOT_GENERATION_THRESHOLD: usize = 64;
    /// Publish the invalidation set of a whole-snapshot commit (first install or
    /// recovery rebuild). Small sets keep precise per-node messages; a large
    /// set collapses into one generation invalidation so the bounded channel
    /// cannot lose any part of a commit that already replaced the namespace.
    fn enqueue_snapshot_invalidations(
        &self,
        invalidations: Vec<(Option<u64>, Option<u64>, String)>,
    ) {
        let messages = invalidations
            .iter()
            .map(|(inode, parent, _)| usize::from(inode.is_some()) + usize::from(parent.is_some()))
            .sum::<usize>();
        if messages > Self::SNAPSHOT_GENERATION_THRESHOLD {
            let generation_invalidations = self
                .generation_invalidations
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            emit_event(format!(
                "drive-native-bridge: event=generation_invalidation generation_invalidations={} per_node_messages={} entries={}",
                generation_invalidations,
                messages,
                invalidations.len(),
            ));
            self.enqueue_invalidation(Invalidation::All);
            return;
        }
        for (inode, parent, name) in invalidations {
            if let Some(inode) = inode {
                self.enqueue_invalidation(Invalidation::Inode(inode));
            }
            if let Some(parent) = parent {
                self.enqueue_invalidation(Invalidation::Entry(parent, name));
            }
        }
    }
    /// Stop publishing cacheable metadata once background producers stop.
    pub fn clear_notifier(&self) {
        if let Some(hub) = self.notify_hub.lock().unwrap().take() {
            hub.deactivate();
        }
    }
    /// Compatibility for mounts that do not share the FUSE filesystem's hub:
    /// caching stays disabled because the filesystem hub is never installed.
    pub fn set_notifier(&self, notifier: fuser::Notifier) {
        let hub = drive_fs::NotifyHub::from_env();
        hub.install(notifier);
        *self.notify_hub.lock().unwrap() = Some(hub);
    }
    /// Share the mount's hub so invalidation delivery is ordered against the
    /// FUSE replies that publish cached metadata.
    pub fn set_notify_hub(&self, hub: drive_fs::NotifyHub) {
        *self.notify_hub.lock().unwrap() = Some(hub);
    }
    /// Resume persistent candidates before ordinary events. Recheck quarantined
    /// permissions at explicit session boundaries; transport retries otherwise
    /// continue from the committed cursor.
    pub fn initial_pull(&self) -> io::Result<bool> {
        if self.initialization_task.lock().unwrap().is_some() {
            return self.owner_initial_pull();
        }
        let denied = self
            .store
            .lock()
            .unwrap()
            .inaccessible_count()
            .map_err(io::Error::other)?;
        if denied > 0 {
            let _event = self.event_gate.lock().unwrap();
            self.rebuild_snapshot(crate::initialization::RecoveryReason::PermissionRecheck)
        } else {
            self.pull()
        }
    }
    pub fn pull(&self) -> io::Result<bool> {
        self.pull_after_notification(false)
    }
    fn pull_after_notification(&self, changed_notification: bool) -> io::Result<bool> {
        // Issue #58: an exhausted catch-up budget keeps this pull incremental
        // but the runtime stops claiming `catching_up`; cached reads and
        // incremental catch-up stay available instead of silently looping.
        self.initialization.begin_catch_up();
        let _event = self.event_gate.lock().unwrap();
        if self.owner_candidate_pending()? {
            let result = self
                .run_initialization_owner(crate::initialization::RecoveryReason::InitialIndex);
            if result.is_ok() {
                self.refresh_exclusion();
            }
            return result;
        }
        let cursor = self
            .store
            .lock()
            .unwrap()
            .cursor()
            .map_err(io::Error::other)?;
        if cursor.is_empty() {
            return self.rebuild_snapshot(crate::initialization::RecoveryReason::InitialIndex);
        }
        let rpc = self.connection();
        let response = rpc.call(Command::Pull { cursor }, Duration::from_secs(60))?;
        // Attach takes the writer. Only the current session may commit this
        // reply; never hold this guard while waiting for the network.
        let receipt = self.recovery_gate.read().unwrap();
        if self.initialization_task.lock().unwrap().is_some() {
            self.current(&rpc)?;
        }
        let batch = match response.body {
            Response::Events(batch) => batch,
            Response::Failed { category }
                if category.starts_with(drive_core::recovery_runs::TOKEN_PREFIX) =>
            {
                drop(receipt);
                let cause = drive_core::recovery_runs::reason_cause(
                    category
                        .strip_prefix(drive_core::recovery_runs::TOKEN_PREFIX)
                        .unwrap_or_default(),
                )
                .unwrap_or(drive_core::recovery_runs::CAUSE_RESCAN_LATER);
                return self.recover(recovery_reason(cause), cause);
            }
            Response::Failed { category }
                if matches!(
                    category.as_str(),
                    "native_cursor_reset" | "native_filtered_type_changed"
                ) =>
            {
                drop(receipt);
                return self.rebuild_snapshot(if category == "native_cursor_reset" {
                    crate::initialization::RecoveryReason::CursorInvalidated
                } else {
                    crate::initialization::RecoveryReason::FilteredTypeChanged
                });
            }
            body => return Err(operation_error(body)),
        };
        let Some(batch) = batch else {
            self.initialization.pulled(false, 0, changed_notification);
            drop(receipt);
            self.finish_session_catchup(&rpc)?;
            return Ok(false);
        };
        let mut batch = batch;
        let event_count = batch.events.len();
        let rules = self.exclude_rules();
        let exclusion_state = self.exclusion_state();
        let mut invalidations = Vec::new();
        let mut invalidated_inodes = Vec::new();
        // A catch-up Pull can carry ~1000 events. Receive, apply and the
        // before/after invalidation lookups all need the single Store write
        // lease, so run them in bounded slices instead of holding it for the
        // whole batch (issue #67 W2); chunked apply only advances the inbox
        // receipt and `committed_cursor` on the receipt's final transaction.
        let mut slice = 0usize;
        loop {
            let mut store = self.store.lock().unwrap();
            // Drop events that belong to excluded subtrees before they reach the
            // committed namespace. Parent/child consistency is resolved from the
            // same batch first (see drive_core::exclude), so a batch that creates
            // an excluded directory and its children cannot leak the children.
            if slice == 0 && !rules.is_empty() {
                match store.native_scope_root() {
                    Ok(Some(root)) => {
                        let dropped = drive_core::exclude::retain_unexcluded_events(
                            &store,
                            &root,
                            &rules,
                            &mut batch.events,
                        );
                        if dropped > 0 {
                            drive_core::exclude::trace_hit(&format!(
                                "pull batch ({dropped} events)"
                            ));
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("drive-native exclude: cannot filter pull events: {error}");
                    }
                }
            }
            let end = (slice + INVALIDATION_SLICE_EVENTS).min(batch.events.len());
            collect_prior_invalidations(
                &store,
                &batch.events[slice..end],
                &mut invalidated_inodes,
                &mut invalidations,
            );
            slice = end;
            drop(store);
            if slice >= batch.events.len() {
                break;
            }
        }
        match {
            let mut store = self.store.lock().unwrap();
            store.receive(&batch)
        } {
            Ok(()) => {}
            Err(error) if error.is_cursor_gap() => {
                // A gap means the durable snapshot no longer matches the event
                // journal. Recovery must not publish a partially applied batch:
                // drop every lock and rebuild from a fresh snapshot (#10).
                drop(receipt);
                return self.recover(
                    crate::initialization::RecoveryReason::CursorInvalidated,
                    drive_core::recovery_runs::CAUSE_CURSOR_INVALIDATED,
                );
            }
            Err(error) => return Err(io::Error::other(error)),
        }
        // Apply the receipt in bounded chunks. `apply_chunk` commits between
        // slices; a crash replays the receipt and `seen` skips the slices that
        // already committed, so no event can be applied twice.
        loop {
            let mut store = self.store.lock().unwrap();
            let chunk = store
                .apply_chunk(APPLY_CHUNK_EVENTS)
                .map_err(io::Error::other)?;
            drop(store);
            if matches!(chunk, drive_core::ApplyChunk::Idle) {
                break;
            }
        }
        let mut slice = 0usize;
        while slice < batch.events.len() {
            let end = (slice + INVALIDATION_SLICE_EVENTS).min(batch.events.len());
            let store = self.store.lock().unwrap();
            collect_applied_invalidations(
                &store,
                &batch.events[slice..end],
                &mut invalidated_inodes,
                &mut invalidations,
            );
            drop(store);
            slice = end;
        }
        let affects_index = if rules.is_empty() {
            false
        } else {
            let store = self.store.lock().unwrap();
            match store.native_scope_root() {
                Ok(Some(root)) => drive_core::exclude::events_may_affect_index(
                    &store,
                    &root,
                    &rules,
                    &exclusion_state.current(),
                    &batch.events,
                ),
                _ => true,
            }
        };
        drop(receipt);
        // The committed namespace may have gained or lost excluded paths;
        // rebuild before publishing invalidations so the mount sees ENOENT for
        // the same snapshot the invalidations describe. Skipped when the batch
        // cannot change exclusion visibility: on a 210k-node namespace one
        // projection costs ~550 ms (see exclude_index_build_bench).
        if affects_index {
            self.refresh_exclusion();
        }
        self.initialization
            .pulled(true, event_count, changed_notification);
        for ino in invalidated_inodes {
            self.enqueue_invalidation(Invalidation::Inode(ino));
        }
        for (p, name) in invalidations {
            self.enqueue_invalidation(Invalidation::Entry(p, name));
        }
        self.signal_upload();
        self.finish_session_catchup(&rpc)?;
        Ok(true)
    }
    /// Recovery entry point (#10): recoverable causes run the bounded automatic
    /// loop; the historical one-shot rebuilds stay single-attempt so existing
    /// error contracts (integrity failures, owner rechecks) are unchanged.
    fn rebuild_snapshot(&self, reason: crate::initialization::RecoveryReason) -> io::Result<bool> {
        match reason {
            crate::initialization::RecoveryReason::CursorInvalidated
            | crate::initialization::RecoveryReason::SnapshotChanged
            | crate::initialization::RecoveryReason::RescanLater
            | crate::initialization::RecoveryReason::MergeMode => {
                self.recover(reason, recovery_cause_for_reason(reason))
            }
            _ => self.rebuild_snapshot_once(reason),
        }
    }
    fn rebuild_snapshot_once(
        &self,
        reason: crate::initialization::RecoveryReason,
    ) -> io::Result<bool> {
        if self.initialization_task.lock().unwrap().is_some() {
            let result = self.run_initialization_owner(reason);
            if result.is_ok() {
                self.refresh_exclusion();
            }
            return result;
        }
        use std::io::Read;
        self.initialization.recovery(reason);
        let _mutations = self.recovery_gate.write().unwrap();
        let cursor = self
            .store
            .lock()
            .unwrap()
            .cursor()
            .map_err(io::Error::other)?;
        let rpc = self.connection();
        let progress = self.initialization.clone();
        let response = rpc.call_index(
            Duration::from_secs(3600),
            Arc::new(move |p| progress.index(p)),
        )?;
        let (size, hash) = match response.body {
            Response::RecoverySnapshot { size, sha256 } if size <= 512 * 1024 * 1024 => {
                (size, sha256)
            }
            body => return Err(operation_error(body)),
        };
        self.initialization
            .phase(crate::initialization::Phase::Importing);
        let descriptor = response
            .descriptor
            .ok_or_else(|| io::Error::other("snapshot descriptor absent"))?;
        let file = std::fs::File::from(descriptor);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != size {
            return Err(io::Error::other("invalid snapshot file"));
        }
        let mut bytes = Vec::new();
        file.take(size + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != size || drive_core::sha256(&bytes) != hash {
            return Err(io::Error::other("snapshot integrity mismatch"));
        }
        let snapshot: drive_core::native::RemoteSnapshot = serde_json::from_slice(&bytes)?;
        let mut snapshot = snapshot;
        let rules = self.exclude_rules();
        if !rules.is_empty() {
            let dropped = drive_core::exclude::retain_unexcluded_snapshot_nodes(
                &snapshot.scope.file_id,
                &rules,
                &mut snapshot.nodes,
            );
            if dropped > 0 {
                drive_core::exclude::trace_hit(&format!("recovery snapshot ({dropped} nodes)"));
            }
        }
        if !rpc.is_connected() || !Arc::ptr_eq(&rpc, &self.connection()) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let invalidations = {
            let mut store = self.store.lock().unwrap();
            // Issue #50 phase 4 (R2): nodes hidden by the rules must not become
            // recovery tombstones. The snapshot below deliberately omits them,
            // and the install sweeps every committed id that is not in the
            // snapshot into `deleted=1` (dirty content would flip to
            // `conflict=1`). Purge them first so that sweep only re-confirms the
            // local hide: no conflict is raised, no upload stays eligible and no
            // remote delete is queued.
            if !rules.is_empty() {
                match store.native_scope_root() {
                    Ok(Some(root)) => {
                        match drive_core::exclude::ExclusionIndex::build(&store, &root, &rules) {
                            Ok(index) => {
                                let ids = index.excluded_node_ids();
                                if !ids.is_empty() {
                                    // #56B: hidden mode purges; local_only drops
                                    // sync intents but keeps the local view.
                                    let outcome = if self.exclusion_state().hides() {
                                        store.purge_excluded_nodes(&ids).map(|purged| {
                                            if purged > 0 {
                                                let _ = store.collect_garbage();
                                            }
                                            purged
                                        })
                                    } else {
                                        store.quiesce_local_only_nodes(&ids)
                                    };
                                    match outcome {
                                        Ok(purged) if purged > 0 => {
                                            drive_core::exclude::trace_hit(&format!(
                                                "recovery snapshot cleanup ({purged} nodes)"
                                            ));
                                        }
                                        Ok(_) => {}
                                        Err(error) => eprintln!(
                                            "drive-native exclude: recovery cleanup failed: {error}"
                                        ),
                                    }
                                }
                            }
                            Err(error) => eprintln!(
                                "drive-native exclude: recovery index build failed: {error}"
                            ),
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("drive-native exclude: cannot read scope root for recovery: {error}");
                    }
                }
            }
            let mut invalidations = store.snapshot_invalidations().map_err(io::Error::other)?;
            store
                .install_native_snapshot(&snapshot, &cursor)
                .map_err(io::Error::other)?;
            invalidations.extend(store.snapshot_invalidations().map_err(io::Error::other)?);
            invalidations
        };
        self.enqueue_snapshot_invalidations(invalidations);
        // The snapshot install replaced the whole namespace: rebuild the
        // exclusion index before any reader observes the new generation.
        self.refresh_exclusion();
        self.signal_upload();
        self.initialization.activity();
        Ok(true)
    }

    /// Monotonic revision of the automatic recovery journal (#10).
    pub fn recovery_revision(&self) -> u64 {
        self.recovery_revision.load(Ordering::Relaxed)
    }

    /// Additive desktop projection of the recovery journal.
    ///
    /// Reads only committed state, never blocks on the writer mutex, and keeps
    /// the `sync_state` value set unchanged; recovery exhaustion is the only
    /// recovery state that still requires human action.
    pub fn recovery_status(&self) -> serde_json::Value {
        use crate::initialization::Phase;
        let revision = self.recovery_revision();
        let snapshot = self.initialization.snapshot();
        let (open, latest) = {
            let store = match self.store.try_lock() {
                Ok(store) => store,
                Err(_) => {
                    return serde_json::json!({
                        "state": "recovering",
                        "cause": serde_json::Value::Null,
                        "attempts": 0,
                        "max_attempts": drive_core::recovery_runs::MAX_RECOVERY_ATTEMPTS,
                        "started_at_ms": 0,
                        "updated_at_ms": 0,
                        "next_retry_at_ms": 0,
                        "last_error": serde_json::Value::Null,
                        "recovery_exhausted": false,
                        "revision": revision,
                    });
                }
            };
            let open = store.open_recovery_runs().unwrap_or_default();
            let latest = store.latest_recovery_run().ok().flatten();
            (open, latest)
        };
        let open = open.into_iter().max_by_key(|run| run.id);
        let exhausted = open.is_none()
            && latest.as_ref().is_some_and(|run| {
                run.status == drive_core::recovery_runs::STATUS_NEEDS_ATTENTION
            });
        let initialization_recovering = snapshot.active
            && snapshot.phase != Phase::Waiting
            && snapshot.recovery_reason.is_some();
        let state = if exhausted {
            "needs_attention"
        } else if open
            .as_ref()
            .is_some_and(|run| run.status == drive_core::recovery_runs::STATUS_RETRYING)
        {
            "retrying"
        } else if open.as_ref().is_some_and(|run| {
            run.status == drive_core::recovery_runs::STATUS_RECOVERING
        }) || initialization_recovering
        {
            "recovering"
        } else {
            "idle"
        };
        let run = open.as_ref().or(latest.as_ref());
        serde_json::json!({
            "state": state,
            "cause": run.map(|run| run.cause.clone()),
            "attempts": run.map_or(0, |run| run.attempts),
            "max_attempts": drive_core::recovery_runs::MAX_RECOVERY_ATTEMPTS,
            "started_at_ms": run.map_or(0, |run| run.started_at),
            "updated_at_ms": run.map_or(0, |run| run.updated_at),
            "next_retry_at_ms": run.map_or(0, |run| run.next_retry_at),
            "last_error": run.and_then(|run| run.last_error.clone()),
            "recovery_exhausted": exhausted,
            // Compatibility alias for the task contract: exhaustion is the only
            // recovery state that needs a human.
            "attention": exhausted,
            "revision": revision,
        })
    }

    fn begin_recovery(
        &self,
        cause: &'static str,
    ) -> io::Result<drive_core::recovery_runs::RecoveryRun> {
        let run = self
            .store
            .lock()
            .unwrap()
            .begin_recovery_run(cause)
            .map_err(io::Error::other)?;
        self.recovery_revision.fetch_add(1, Ordering::Relaxed);
        Ok(run)
    }

    fn record_recovery_failure(
        &self,
        id: i64,
        attempts: u32,
        reason: &'static str,
        delay: Duration,
    ) -> io::Result<()> {
        let next_retry_at = unix_millis() + delay.as_millis() as i64;
        self.store
            .lock()
            .unwrap()
            .update_recovery_run(
                id,
                drive_core::recovery_runs::STATUS_RETRYING,
                attempts,
                Some(reason),
                next_retry_at,
            )
            .map_err(io::Error::other)?;
        self.recovery_revision.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn finish_recovery(&self, id: i64, status: &'static str) -> io::Result<()> {
        self.store
            .lock()
            .unwrap()
            .finish_recovery_run(id, status)
            .map_err(io::Error::other)?;
        self.recovery_revision.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Bounded automatic recovery: rebuild from a fresh snapshot, persisting
    /// every attempt in the v29 `recovery_runs` journal. Success keeps the
    /// session online; exhaustion becomes a human-visible attention error.
    fn recover(
        &self,
        reason: crate::initialization::RecoveryReason,
        cause: &'static str,
    ) -> io::Result<bool> {
        let run = self.begin_recovery(cause)?;
        for attempt in 1..=drive_core::recovery_runs::MAX_RECOVERY_ATTEMPTS {
            match self.rebuild_snapshot_once(reason) {
                Ok(installed) => {
                    self.finish_recovery(run.id, drive_core::recovery_runs::STATUS_RECOVERED)?;
                    return Ok(installed);
                }
                Err(error) => {
                    let delay = recovery_delay(cause, attempt);
                    self.record_recovery_failure(
                        run.id,
                        attempt,
                        recovery_failure_reason(&error),
                        delay,
                    )?;
                    if attempt < drive_core::recovery_runs::MAX_RECOVERY_ATTEMPTS {
                        self.recovery_wait(delay)?;
                    }
                }
            }
        }
        self.finish_recovery(run.id, drive_core::recovery_runs::STATUS_NEEDS_ATTENTION)?;
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native_state_recovery_required:{cause}"),
        ))
    }

    /// Wait between attempts in small slices so a disconnect stops recovery
    /// promptly instead of sleeping through the whole backoff.
    fn recovery_wait(&self, delay: Duration) -> io::Result<()> {
        let rpc = self.connection();
        let mut remaining = delay;
        while !remaining.is_zero() {
            if !rpc.is_connected() {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "connection closed during recovery backoff",
                ));
            }
            let slice = remaining.min(RETRY_WAIT_SLICE);
            std::thread::sleep(slice);
            remaining -= slice;
        }
        Ok(())
    }

    pub fn refresh_cached(&self) {
        let mut scan = DownloadScan::default();
        loop {
            self.refresh_page(&mut scan);
            if scan.after.is_none() || !self.connection().is_connected() {
                break;
            }
        }
    }

    // A saved policy survives reconnects and binary changes. Wait for this
    // session's restore binding before issuing a task-wide download request.
    fn full_sync_deferred(&self, store: &Store) -> bool {
        (!cfg!(feature = "native-research") || self.session_pending.load(Ordering::Acquire))
            && !matches!(store.sync_mode(), Ok(drive_core::task_control::SyncMode::OnDemand))
    }

    fn refresh_page(&self, scan: &mut DownloadScan) {
        #[cfg(test)]
        self.refresh_runs.fetch_add(1, Ordering::Relaxed);
        let page = {
            let store = self.store.lock().unwrap();
            if self.full_sync_deferred(&store) {
                *scan = DownloadScan::default();
                return;
            }
            store.downloads_needed_page(scan.after.as_deref())
        };
        let Ok((tickets, next)) = page else {
            *scan = DownloadScan::default();
            return;
        };
        scan.after = next.or_else(|| std::mem::take(&mut scan.rescan).then(String::new));
        for ticket in tickets {
            // Issue #50: an excluded path never becomes a cache download, even
            // when a stale transfer intent survived the rule change.
            if self.node_excluded(&ticket.id) {
                continue;
            }
            let now = unix_seconds();
            let node = {
                let store = self.store.lock().unwrap();
                if !self.download_ready(&store, &ticket, now).unwrap_or(false) {
                    continue;
                }
                store.node(&ticket.id)
            };
            if let Ok(node) = node {
                let _ = self.ensure_mode(&node, false);
            }
        }
    }
    /// Issue #58 supervision limits (production: `initialization::Limits::from_env`).
    pub fn configure_initialization_limits(&self, limits: crate::initialization::Limits) {
        self.initialization.configure_limits(limits);
    }
    /// True while the attempt still owes business progress: an unsettled
    /// catch-up or an initialization session that has not committed. Transport
    /// keep-alives cannot make this true.
    fn pending_business(&self) -> bool {
        self.session_pending.load(Ordering::Acquire) || self.initialization.catch_up_pending()
    }
    fn attempt_stall_check(&self) -> Option<crate::initialization::StallReason> {
        self.initialization.attempt_stall(self.pending_business())
    }
    /// Supervisor-facing latch: whether the watchdog detected a stall.
    pub(crate) fn take_attempt_stall(&self) -> bool {
        self.attempt_stalled.swap(false, Ordering::AcqRel)
    }
    /// Issue #58 attempt heartbeat. Runs beside `event_loop_observed` so a
    /// notification wait that keep-alives renew cannot hide an attempt that is
    /// alive but making no business progress; a stall closes the RPC to trigger
    /// one bounded rebuild in the supervisor. Also spends an expired catch-up
    /// budget and emits the no-progress event while the loop is blocked.
    pub(crate) fn attempt_watchdog_loop(
        &self,
        stop: &AtomicBool,
    ) -> Option<crate::initialization::StallReason> {
        let limits = self.initialization.limits();
        let tick = (limits.attempt_no_progress_timeout / 20)
            .clamp(Duration::from_millis(20), Duration::from_secs(1));
        loop {
            // Sleep in small slices so a finished attempt never waits a tick.
            let mut slept = Duration::ZERO;
            while slept < tick {
                if stop.load(Ordering::Acquire) {
                    return None;
                }
                let slice = (tick - slept).min(Duration::from_millis(20));
                std::thread::sleep(slice);
                slept += slice;
            }
            if stop.load(Ordering::Acquire) {
                return None;
            }
            self.initialization.no_progress_check();
            self.initialization.enforce_catch_up_budget();
            if let Some(reason) = self.attempt_stall_check() {
                self.attempt_stalled.store(true, Ordering::Release);
                self.disconnect();
                return Some(reason);
            }
        }
    }
    pub fn event_loop(&self) -> io::Result<()> {
        self.event_loop_observed(|_| {})
    }
    pub(crate) fn event_loop_observed(
        &self,
        mut stage: impl FnMut(crate::connection_diagnostics::Stage),
    ) -> io::Result<()> {
        use crate::connection_diagnostics::Stage;
        let mut digest = String::new();
        let mut changed_notification = false;
        loop {
            // Issue #58: consume the "no business progress" observations the
            // tracker already counts. Keep-alive reads and
            // `changed_without_advance` never refresh the business heartbeat.
            self.initialization.no_progress_check();
            if let Some(reason) = self.attempt_stall_check() {
                self.attempt_stalled.store(true, Ordering::Release);
                return Err(attempt_stalled_error(reason));
            }
            stage(Stage::PullEvents);
            self.pull_after_notification(changed_notification)?;
            // The persistent transfer scheduler owns hydration. Waiting for a
            // body here stalls the native event cursor while a large/limited
            // download is running. A wake only inspects local queued work.
            self.signal_upload();
            let cursor = self
                .store
                .lock()
                .unwrap()
                .cursor()
                .map_err(io::Error::other)?;
            stage(Stage::WaitNotification);
            self.initialization
                .phase(crate::initialization::Phase::Waiting);
            let response = self.connection().call(
                Command::Wait { cursor, digest },
                crate::wire::NOTIFICATION_IDLE,
            )?;
            digest = match response.body {
                Response::Notification { digest, changed, profile_changed } => {
                    if profile_changed {
                        // Profile/ACL changes need not produce a file event.
                        // Discard stale evidence, never the user's read-only
                        // choice or an unresolved mutation's durable intent.
                        let store = self.store.lock().unwrap();
                        if let Some(root) = drive_core::write_permissions::filesystem_root(&store)
                            .map_err(io::Error::other)?
                        {
                            drive_core::write_permissions::invalidate_remote_permissions(&store, &root)
                                .map_err(io::Error::other)?;
                        }
                    }
                    changed_notification = changed;
                    digest
                }
                body => return Err(operation_error(body)),
            };
        }
    }
    fn transfer(&self, node: &Node, flight: &Flight) -> Result<(), i32> {
        let ticket = DownloadTicket {
            id: node.id.clone(),
            version: node.version.clone(),
        };
        let permission_revision = {
            let mut store = self.store.lock().unwrap();
            Self::check_download_permission(&store, &node.id)?;
            store.begin_download(&ticket).map_err(|_| libc::EIO)?;
            drive_core::write_permissions::session_revision(&store).map_err(|_| libc::EIO)?
        };
        match self.transfer_once(node, flight) {
            Ok(()) => {
                let mut store = self.store.lock().unwrap();
                if drive_core::write_permissions::session_revision(&store).map_err(|_|libc::EIO)? == permission_revision {
                    drive_core::write_permissions::observe_targets(&store,&[(node.id.clone(),drive_core::write_permissions::Action::Read)],true).map_err(|_|libc::EIO)?;
                }
                store.finish_download(&ticket).map_err(|_|libc::EIO)?;
                self.download_retry_clock.lock().unwrap().clear(&ticket);
                self.retry_wake.1.notify_all();
                Ok(())
            }
            Err((errno, _, _)) if errno == libc::EINTR => {
                // Cancellation is not a failed download or a persistent retry
                // request. A later pin/update remains independently scheduled.
                self.store
                    .lock()
                    .unwrap()
                    .finish_download(&ticket)
                    .map_err(|_| libc::EIO)?;
                Ok(())
            }
            Err((errno, kind, code)) => {
                self.download_failures_seen.fetch_add(1, Ordering::Relaxed);
                *self.last_download_failure.lock().unwrap() = Some((kind.clone(), code));
                let persisted = {
                    let mut store = self.store.lock().unwrap();
                    let failed_at = unix_seconds();
                    let failed_instant = std::time::Instant::now();
                    // Publish the learned refusal and its retry gate under one
                    // Store guard. A profile notification cannot clear the ACL
                    // between them and leave a stale terminal download behind.
                    let result = if errno == libc::EACCES && kind == DownloadFailureKind::ServerRejected && code.is_none() {
                        if drive_core::write_permissions::session_revision(&store).map_err(|_|libc::EIO)? != permission_revision {
                            drive_core::write_permissions::defer_stale_read_refusal(&store, &ticket)
                        } else {
                            drive_core::write_permissions::observe_targets(&store,
                                &[(node.id.clone(), drive_core::write_permissions::Action::Read)], false)
                                .and_then(|_| store.refuse_download(&ticket, failed_at))
                        }
                    } else { store.fail_download(&ticket, kind, code, failed_at) };
                    result.and_then(|_| self.publish_download_retry(&store, &ticket, failed_at, failed_instant))
                };
                if persisted.is_err() {
                    self.note_failure(BackgroundSource::DownloadPublication);
                }
                Err(errno)
            }
        }
    }
    fn transfer_once(
        &self,
        node: &Node,
        flight: &Flight,
    ) -> Result<(), (i32, DownloadFailureKind, Option<u32>)> {
        use DownloadFailureKind::*;
        // #59: worker-start checks. The reply may already be claimed by the fs
        // deadline watchdog or the reader may be gone; do not start an RPC.
        if self.download_abandoned(node, flight) {
            self.hydration_gate.note_abandoned_inflight();
            return Err((libc::EINTR, Transport, None));
        }
        let _permit = self.acquire_hydration_slot(node, flight)?;
        // Re-check after admission: waiting for a slot may itself have outlived
        // the request's reply deadline.
        if self.download_abandoned(node, flight) {
            self.hydration_gate.note_abandoned_inflight();
            return Err((libc::EINTR, Transport, None));
        }
        self.downloads.fetch_add(1, Ordering::Relaxed);
        let rpc = self.connection();
        let response = rpc
            .call_cancellable(
                Command::Download { node: node.clone() },
                Duration::from_secs(300),
                &|| self.download_abandoned(node, flight),
            )
            .map_err(|e| {
                (
                    if e.kind() == io::ErrorKind::Interrupted {
                        libc::EINTR
                    } else {
                        libc::ENETDOWN
                    },
                    Transport,
                    None,
                )
            })?;
        // #59: the fs watchdog may have answered while the RPC ran; the late
        // result is discarded here and counted, never published as a second
        // reply (drive-fs owns the single-reply claim).
        if self.download_abandoned(node, flight) {
            self.hydration_gate.note_abandoned_inflight();
            return Err((libc::EINTR, Transport, None));
        }
        if let Response::PermissionDenied{node:refused,action:drive_core::write_permissions::Action::Read}=&response.body {
            if refused!=&node.id || response.descriptor.is_some(){return Err((libc::EIO,InvalidContent,None));}
            return Err((libc::EACCES,ServerRejected,None));
        }
        if let Response::Failed { category } = &response.body {
            let (kind, code) = download_failure_category(category);
            if kind == SessionExpired {
                rpc.close();
            }
            return Err((libc::EIO, kind, code));
        }
        let Response::Content {
            identity,
            version,
            size,
            sha256,
        } = response.body
        else {
            return Err((libc::EIO, InvalidContent, None));
        };
        if identity != node.id || version != node.version {
            return Err((libc::ESTALE, InvalidContent, None));
        }
        let fd = response
            .descriptor
            .ok_or((libc::EIO, InvalidContent, None))?;
        let mut file = std::fs::File::from(fd);
        self.publish_content(node, flight, &rpc, &mut file, size, &sha256)
    }
    fn publish_content<R: io::Read>(
        &self,
        node: &Node,
        flight: &Flight,
        rpc: &Arc<Rpc>,
        file: &mut R,
        size: u64,
        sha256: &str,
    ) -> Result<(), (i32, DownloadFailureKind, Option<u32>)> {
        use DownloadFailureKind::*;
        let ticket = DownloadTicket {
            id: node.id.clone(),
            version: node.version.clone(),
        };
        let preparation = self
            .store
            .lock()
            .unwrap()
            .prepare_download(&ticket)
            .map_err(download_publication_error)?;
        // Body copying, hash validation and all body/directory fsyncs happen
        // without Store. The preparation's reservation protects it from GC.
        let prepared = preparation
            .prepare(file, size, sha256, || {
                !Arc::ptr_eq(rpc, &self.connection()) || self.download_abandoned(node, flight)
            })
            .map_err(|error| match error {
                drive_core::Error::Io(ref e) if e.kind() == io::ErrorKind::Interrupted => {
                    (libc::EINTR, Transport, None)
                }
                drive_core::Error::Io(_) | drive_core::Error::Db(_) => {
                    (libc::EIO, LocalStorage, None)
                }
                _ => (libc::EIO, InvalidContent, None),
            })?;
        // Demand inspection takes Store itself; keep it outside the commit
        // guard. Old-session responses cannot publish through a new RPC.
        if self.download_abandoned(node, flight) {
            return Err((libc::EINTR, Transport, None));
        }
        let mut store = self.store.lock().unwrap();
        if !Arc::ptr_eq(rpc, &self.connection()) {
            return Err((libc::ENETDOWN, Transport, None));
        }
        store
            .publish_prepared_download(prepared)
            .map_err(download_publication_error)?;
        let ino = store
            .record(&node.id)
            .map_err(|_| (libc::EIO, LocalStorage, None))?
            .ino;
        drop(store);
        self.enqueue_invalidation(Invalidation::Inode(ino));
        Ok(())
    }
    pub fn ensure(&self, node: &Node) -> Result<(), i32> {
        self.ensure_cancellable(node, None)
    }
    fn check_download_permission(store: &drive_core::Store, id: &str) -> Result<(), i32> {
        if store.download_permission_denied(id).map_err(|_| libc::EIO)? {
            Err(libc::EACCES)
        } else {
            Ok(())
        }
    }
    fn reject_download_flight(&self, node: &Node, flight: &Flight, ticket: &DownloadTicket, error: i32) -> Result<(), i32> {
        // Cancellation can race with the Store permission check. Re-evaluate
        // demand after that guard is released, including pins/cache/other users,
        // before leaving a refusal with this flight's durable retry intent.
        if self.download_abandoned(node, flight) {
            self.store.lock().unwrap().finish_download(ticket).map_err(|_| libc::EIO)?;
            Ok(())
        } else {
            Err(error)
        }
    }
    fn retry_ticket_current(store: &drive_core::Store, ticket: &DownloadTicket) -> drive_core::Result<bool> {
        match store.node(&ticket.id) {
            Ok(node) => Ok(node.version == ticket.version),
            Err(error) if error.is_not_found() => Ok(false),
            Err(error) => Err(error),
        }
    }
    fn publish_download_retry(&self, store: &drive_core::Store, ticket: &DownloadTicket, wall: u64, now: std::time::Instant) -> drive_core::Result<()> {
        // fail_download deliberately no-ops for an obsolete ticket. Never
        // mislabel the current version's failure as that old request's result.
        if !Self::retry_ticket_current(store, ticket)? {
            return Ok(());
        }
        let failure = store.download_failure(&ticket.id)?;
        self.download_retry_clock.lock().unwrap().publish(ticket, failure.as_ref(), wall, now);
        self.retry_wake.1.notify_all();
        Ok(())
    }
    fn retry_clock_ready(&self, store: &drive_core::Store, ticket: &DownloadTicket, now: u64) -> drive_core::Result<bool> {
        if !Self::retry_ticket_current(store, ticket)? {
            return Ok(false);
        }
        let failure = store.download_failure(&ticket.id)?;
        Ok(self.download_retry_clock.lock().unwrap().ready(
            ticket, failure.as_ref(), now, std::time::Instant::now()))
    }
    fn download_ready(&self, store: &drive_core::Store, ticket: &DownloadTicket, now: u64) -> drive_core::Result<bool> {
        // Seed even before the wall deadline is due, so a subsequent clock
        // correction cannot bypass the same gate on another flight or worker.
        let retry_ready = self.retry_clock_ready(store, ticket, now)?;
        Ok(store.download_ready(ticket, now)? && retry_ready)
    }
    fn ensure_cancellable(
        &self,
        node: &Node,
        cancel: Option<&drive_fs::ReadCancellation>,
    ) -> Result<(), i32> {
        self.ensure_mode_controlled(node, true, cancel)
    }

    /// Evaluate actual users of a flight, not the durable retry row created by
    /// that very flight. Hold the demand lock through the decision so a reader
    /// cannot join a transfer once its cancellation has been decided.
    fn download_abandoned(&self, node: &Node, flight: &Flight) -> bool {
        let mut demand = flight.demand.lock().unwrap();
        // #59: a reader whose reply deadline passed is no longer demand even
        // though its token was not explicitly cancelled; the fs watchdog has
        // already answered it and would discard a late result.
        if demand.keep || demand.readers.iter().any(|r| !r.should_abandon()) {
            return false;
        }
        let store = self.store.lock().unwrap();
        if (!self.full_sync_deferred(&store)
            && matches!(store.sync_mode(), Ok(drive_core::task_control::SyncMode::Full)))
            || store.is_pinned(&node.id).unwrap_or(true)
            || store.open_cached(&node.id).is_ok()
        {
            return false;
        }
        demand.closed = true;
        true
    }

    /// One shared flight owns the complete foreground retry interval. Keeping
    /// the same demand set through backoff prevents the scheduler (or the next
    /// attempt) from promoting its own retry record into independent demand.
    fn run_download_flight(&self, node: &Node, flight: &Flight) -> Result<(), i32> {
        let ticket = DownloadTicket {
            id: node.id.clone(),
            version: node.version.clone(),
        };
        let retry_deadline = std::time::Instant::now() + Duration::from_secs(35);
        loop {
            if self.download_abandoned(node, flight) {
                self.store
                    .lock()
                    .unwrap()
                    .finish_download(&ticket)
                    .map_err(|_| libc::EIO)?;
                return Ok(());
            }
            let permission = Self::check_download_permission(&self.store.lock().unwrap(), &node.id);
            if let Err(error) = permission {
                return self.reject_download_flight(node, flight, &ticket, error);
            }
            let result = if self
                .store
                .lock()
                .unwrap()
                .open_cached(&node.id)
                .is_ok_and(|h| h.version() == node.version)
            {
                Ok(())
            } else if !self.connection().is_connected() {
                Err(libc::ENETDOWN)
            } else {
                let ready = self.download_ready(&self.store.lock().unwrap(), &ticket, unix_seconds());
                match ready {
                    Ok(true) => self.transfer(node, flight),
                    Ok(false) => Err(libc::EAGAIN),
                    Err(_) => Err(libc::EIO),
                }
            };
            let error = match result {
                Ok(()) => return Ok(()),
                Err(error) => error,
            };
            // Cancellation can arrive alongside a failed response. Persisted
            // failure history is not itself a reason to keep fetching a body.
            if self.download_abandoned(node, flight) {
                self.store
                    .lock()
                    .unwrap()
                    .finish_download(&ticket)
                    .map_err(|_| libc::EIO)?;
                return Ok(());
            }
            {
                let mut demand = flight.demand.lock().unwrap();
                if !demand.foreground {
                    // Seal a background-only terminal attempt atomically with
                    // checking its readers. A late foreground join starts a
                    // fresh flight which observes the same durable backoff.
                    demand.closed = true;
                    return Err(error);
                }
            }
            if !self.connection().is_connected() {
                return Err(error);
            }
            let retry_at = {
                let store = self.store.lock().unwrap();
                let same_version = store
                    .node(&node.id)
                    .is_ok_and(|n| n.version == node.version);
                if !same_version || store.dirty_draft(&node.id).unwrap_or(true) {
                    return Err(error);
                }
                store
                    .download_failure(&node.id)
                    .ok()
                    .flatten()
                    .and_then(|failure| {
                        if failure.kind == DownloadFailureKind::Transport
                            || (failure.kind == DownloadFailureKind::ServerRejected
                                && failure.server_code == Some(32772))
                        {
                            failure.retry_at
                        } else {
                            None
                        }
                    })
            };
            let Some(_retry_at) = retry_at else {
                return Err(error);
            };
            while !self.retry_clock_ready(&self.store.lock().unwrap(), &ticket, unix_seconds()).map_err(|_|libc::EIO)? {
                if !Self::retry_ticket_current(&self.store.lock().unwrap(), &ticket).map_err(|_|libc::EIO)? {
                    return Err(libc::EAGAIN);
                }
                if self.download_abandoned(node, flight) {
                    self.store
                        .lock()
                        .unwrap()
                        .finish_download(&ticket)
                        .map_err(|_| libc::EIO)?;
                    return Ok(());
                }
                let permission = Self::check_download_permission(&self.store.lock().unwrap(), &node.id);
                if let Err(error) = permission {
                    return self.reject_download_flight(node, flight, &ticket, error);
                }
                let remaining =
                    retry_deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(libc::EAGAIN);
                }
                if !self.connection().is_connected() {
                    return Err(libc::ENETDOWN);
                }
                // No flight-map/database locks while waiting. A bounded slice
                // (≤250 ms) keeps cancellation observable, and another flight
                // publishing or clearing this ticket wakes us early, instead of
                // taking three Store locks and several SQL reads every 25 ms.
                let wait = retry_wait_slice(remaining);
                if let Ok(guard) = self.retry_wake.0.lock() {
                    let _ = self.retry_wake.1.wait_timeout(guard, wait);
                }
            }
            if std::time::Instant::now() >= retry_deadline {
                return Err(libc::EAGAIN);
            }
        }
    }
    fn ensure_mode(&self, node: &Node, foreground: bool) -> Result<(), i32> {
        self.ensure_mode_controlled(node, foreground, None)
    }
    fn ensure_mode_controlled(
        &self,
        node: &Node,
        foreground: bool,
        cancel: Option<&drive_fs::ReadCancellation>,
    ) -> Result<(), i32> {
        if let Some(cancel) = cancel.filter(|c| c.should_abandon()) {
            self.hydration_gate.note_expired_skip();
            return Err(cancel.abandoned_error().unwrap_or(libc::EINTR));
        }
        {
            let store = self.store.lock().unwrap();
            Self::check_download_permission(&store, &node.id)?;
            if store.open_cached(&node.id).is_ok_and(|h| h.version() == node.version) {
                return Ok(());
            }
        }
        let ticket = DownloadTicket {
            id: node.id.clone(),
            version: node.version.clone(),
        };
        let key = (node.id.clone(), node.version.clone());
        let (flight, owner) = loop {
            let mut flights = self.flights.lock().unwrap();
            // The scheduler observing a foreground transfer's durable inflight
            // row does not create new demand for that body. Pins and existing
            // cache are checked independently before cancellation.
            if !foreground && flights.contains_key(&key) {
                return Ok(());
            }
            let (flight, owner) = match flights.get(&key) {
                Some(f) => (f.clone(), false),
                None => {
                    let f = Arc::new(Flight {
                        demand: Mutex::new(Demand::default()),
                        done: Mutex::new(None),
                        changed: Condvar::new(),
                    });
                    flights.insert(key.clone(), f.clone());
                    (f, true)
                }
            };
            let mut demand = flight.demand.lock().unwrap();
            if !demand.closed {
                demand.foreground |= foreground;
                demand.readers.retain(|reader| !reader.should_abandon());
                if let Some(cancel) = cancel {
                    demand.readers.push(cancel.clone());
                } else {
                    demand.keep = true;
                }
                drop(demand);
                break (flight, owner);
            }
            drop(demand);
            drop(flights);
            // A new reader must not join an already cancelled or completing
            // flight. Wait for removal before inspecting its durable state.
            let done = flight.done.lock().unwrap();
            let _ = flight
                .changed
                .wait_timeout(done, Duration::from_millis(25))
                .unwrap();
            if let Some(cancel) = cancel.filter(|c| c.should_abandon()) {
                self.hydration_gate.note_expired_skip();
                return Err(cancel.abandoned_error().unwrap_or(libc::EINTR));
            }
        };
        if owner {
            // The flight lock now protects release. Recheck user intent after
            // acquiring it, so an earlier queued pin cannot undo a later release.
            let background = {
                let store = self.store.lock().unwrap();
                !self.full_sync_deferred(&store)
                    && store.wants_background_download(&ticket).unwrap_or(false)
            };
            if background {
                flight.demand.lock().unwrap().keep = true;
            }
            let wanted = foreground || background;
            let result = if wanted {
                self.run_download_flight(node, &flight)
            } else {
                Ok(())
            };
            *flight.done.lock().unwrap() = Some(result);
            flight.changed.notify_all();
            self.flights.lock().unwrap().remove(&key);
            if result == Err(libc::EACCES)
                && self.store.lock().unwrap().download_ready(&ticket, unix_seconds()).unwrap_or(false)
            {
                // A late refusal invalidated by a profile change stays queued.
                // Wake only after releasing the old flight's deduplication key.
                self.signal_upload();
            }
            if let Some(cancel) = cancel.filter(|c| c.should_abandon()) {
                self.hydration_gate.note_abandoned_inflight();
                Err(cancel.abandoned_error().unwrap_or(libc::EINTR))
            } else {
                result
            }
        } else {
            let mut done = flight.done.lock().unwrap();
            while done.is_none() {
                if let Some(cancel) = cancel.filter(|c| c.should_abandon()) {
                    self.hydration_gate.note_abandoned_waiting();
                    return Err(cancel.abandoned_error().unwrap_or(libc::EINTR));
                }
                done = flight
                    .changed
                    .wait_timeout(done, Duration::from_millis(25))
                    .unwrap()
                    .0
            }
            if let Some(cancel) = cancel.filter(|c| c.should_abandon()) {
                Err(cancel.abandoned_error().unwrap_or(libc::EINTR))
            } else {
                done.unwrap()
            }
        }
    }
}
fn download_publication_error(error: drive_core::Error) -> (i32, DownloadFailureKind, Option<u32>) {
    match error {
        drive_core::Error::Db(_) if error.is_not_found() => {
            (libc::ESTALE, DownloadFailureKind::InvalidContent, None)
        }
        drive_core::Error::Io(_) | drive_core::Error::Db(_) => {
            (libc::EIO, DownloadFailureKind::LocalStorage, None)
        }
        _ => (libc::ESTALE, DownloadFailureKind::InvalidContent, None),
    }
}
impl drive_fs::Hydrator for Bridge {
    fn local_saved(&self) {
        self.signal_upload();
    }
    fn hydrate_cancellable(
        &self,
        node: &Node,
        cancel: &drive_fs::ReadCancellation,
    ) -> Result<Arc<ReadHandle>, i32> {
        // #59: if the drive-fs reply deadline already claimed the one reply (or
        // the reader was cancelled), do not start expensive hydration work for
        // a result nobody can receive.
        if cancel.should_abandon() {
            self.hydration_gate.note_expired_skip();
            return Err(cancel.abandoned_error().unwrap_or(libc::EINTR));
        }
        self.hydrate_cancellable_admitted(node, cancel)
    }
    fn hydrate(&self, node: &Node) -> Result<Arc<ReadHandle>, i32> {
        if self.node_excluded(&node.id) {
            drive_core::exclude::trace_hit("download");
            return Err(libc::ENOENT);
        }
        self.ensure(node)?;
        let h = self
            .store
            .lock()
            .unwrap()
            .open_cached(&node.id)
            .map_err(|_| libc::EIO)?;
        if h.version() != node.version {
            return Err(libc::ESTALE);
        }
        Ok(Arc::new(h))
    }
}

impl Bridge {
    fn hydrate_cancellable_admitted(
        &self,
        node: &Node,
        cancel: &drive_fs::ReadCancellation,
    ) -> Result<Arc<ReadHandle>, i32> {
        // Issue #50: a defense-in-depth check; the FUSE open path already hides
        // excluded inodes, but a stale handle must not start a download.
        if self.node_excluded(&node.id) {
            drive_core::exclude::trace_hit("download");
            return Err(libc::ENOENT);
        }
        self.ensure_cancellable(node, Some(cancel))?;
        let h = self
            .store
            .lock()
            .unwrap()
            .open_cached(&node.id)
            .map_err(|_| libc::EIO)?;
        if h.version() != node.version {
            return Err(libc::ESTALE);
        }
        Ok(Arc::new(h))
    }
}

impl Bridge {
    pub fn keep_directory_conflict_both(
        &self,
        root: &str,
        id: &str,
        token: &str,
        name: &str,
    ) -> io::Result<drive_core::directory_conflicts::KeptDirectory> {
        let mut store = self.store.lock().unwrap();
        let result = store
            .keep_directory_both(root, id, token, name)
            .map_err(io::Error::other)?;
        if let Ok(record) = store.record(id) {
            self.enqueue_invalidation(Invalidation::Inode(record.ino));
        }
        if let Some(parent) = result.node.parent.as_deref() {
            if let Ok(record) = store.record(parent) {
                self.enqueue_invalidation(Invalidation::Inode(record.ino));
                self.enqueue_invalidation(Invalidation::Entry(record.ino, result.old_name.clone()));
                self.enqueue_invalidation(Invalidation::Entry(record.ino, result.node.name.clone()));
            }
        }
        drop(store);
        self.signal_upload();
        Ok(result)
    }
    pub fn keep_conflict_both(
        &self,
        root: &str,
        id: &str,
        token: &str,
        name: &str,
    ) -> io::Result<drive_core::conflicts::KeptBoth> {
        let mut store = self.store.lock().unwrap();
        let result = store
            .keep_both(root, id, token, name)
            .map_err(io::Error::other)?;
        if let Ok(record) = store.record_for_handle(id) {
            self.enqueue_invalidation(Invalidation::Inode(record.ino));
            if let Some(parent) = record.node.parent.as_deref() {
                if let Ok(parent) = store.record(parent) {
                    // Resolving an unbound creation exposes a different object
                    // at the old name. Invalidate that dentry as well as the copy.
                    self.enqueue_invalidation(Invalidation::Entry(parent.ino, record.node.name.clone()));
                }
            }
        }
        if let Some(parent) = result.copy.parent.as_deref() {
            if let Ok(record) = store.record(parent) {
                self.enqueue_invalidation(Invalidation::Inode(record.ino));
                self.enqueue_invalidation(Invalidation::Entry(record.ino, result.copy.name.clone()));
            }
        }
        drop(store);
        self.signal_upload();
        Ok(result)
    }
    /// Recover a bound directory whose remote identity disappeared: the local
    /// tree is preserved and requeued as a local creation (issue #54). The
    /// token is the same CAS token returned by GetIssues.
    pub fn keep_directory_local(
        &self,
        root: &str,
        id: &str,
        token: &str,
    ) -> io::Result<(drive_core::Node, String)> {
        let mut store = self.store.lock().unwrap();
        let issue = store
            .sync_issue(root, id)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("recovery unavailable; issue list is stale"))?;
        if issue.token != token || !issue.can_keep_local {
            return Err(io::Error::other(
                "recovery unavailable; reload the issue center",
            ));
        }
        let path = issue.path;
        let node = store
            .keep_directory_local(root, id, token)
            .map_err(io::Error::other)?;
        // The directory was a tombstone before this call, so ordinary lookups
        // have no record for it; the parent entry is what readers must refresh.
        if let Some(parent_id) = node.parent.as_deref() {
            if let Ok(parent) = store.record(parent_id) {
                self.enqueue_invalidation(Invalidation::Entry(parent.ino, node.name.clone()));
                self.enqueue_invalidation(Invalidation::Inode(parent.ino));
            }
        }
        drop(store);
        self.signal_upload();
        Ok((node, path))
    }

    /// Accept the server deletion of a bound directory without resurrecting any
    /// local content. Refused when surviving local-only content would be lost.
    pub fn keep_directory_remote(
        &self,
        root: &str,
        id: &str,
        token: &str,
    ) -> io::Result<String> {
        let mut store = self.store.lock().unwrap();
        let issue = store
            .sync_issue(root, id)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("recovery unavailable; issue list is stale"))?;
        if issue.token != token || !issue.can_keep_remote {
            return Err(io::Error::other(
                "recovery unavailable; reload the issue center",
            ));
        }
        let path = issue.path;
        store
            .keep_directory_remote(root, id, token)
            .map_err(io::Error::other)?;
        drop(store);
        self.signal_upload();
        Ok(path)
    }

    /// Issue #6 residual ②: abandon the local delete intent of a native remove
    /// that ended in `conflict` and keep the remote content. This is a
    /// local-only recovery: no delete/modify RPC is ever sent. A repeated call
    /// after a successful abandonment is an idempotent no-op.
    pub fn abandon_remove_conflict(
        &self,
        root: &str,
        id: &str,
        token: &str,
    ) -> io::Result<(drive_core::Node, String)> {
        let mut store = self.store.lock().unwrap();
        if let Some(issue) = store.sync_issue(root, id).map_err(io::Error::other)? {
            if issue.token != token || !issue.can_abandon_remove {
                return Err(io::Error::other(
                    "recovery unavailable; reload the issue center",
                ));
            }
        }
        let (node, path) = store
            .abandon_remove_conflict(root, id, token)
            .map_err(io::Error::other)?;
        // The node was a tombstone; after restoration readers must refresh both
        // the node inode and the parent entry.
        if let Ok(record) = store.record(id) {
            self.enqueue_invalidation(Invalidation::Inode(record.ino));
            if let Some(parent) = record.node.parent.as_deref() {
                if let Ok(parent) = store.record(parent) {
                    self.enqueue_invalidation(Invalidation::Entry(
                        parent.ino,
                        record.node.name.clone(),
                    ));
                    self.enqueue_invalidation(Invalidation::Inode(parent.ino));
                }
            }
        }
        drop(store);
        self.signal_upload();
        Ok((node, path))
    }
    /// Abandon one unconfirmed local creation (user action from the issue
    /// center). The token is the same CAS token returned by GetIssues, so a
    /// stale dialog can never retire a newer issue. Only the local-only file is
    /// removed; no delete operation is sent to the server.
    pub fn abandon_unconfirmed_upload(
        &self,
        root: &str,
        id: &str,
        token: &str,
    ) -> io::Result<String> {
        let mut store = self.store.lock().unwrap();
        let issue = store
            .sync_issue(root, id)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("abandon unavailable; issue list is stale"))?;
        if issue.token != token || !issue.can_abandon_upload {
            return Err(io::Error::other(
                "abandon unavailable; reload the issue center",
            ));
        }
        let path = issue.path;
        // Capture the inode and parent dentry before retirement hides the node
        // from lookups (retirement marks it deleted).
        if let Ok(record) = store.record_for_handle(id) {
            self.enqueue_invalidation(Invalidation::Inode(record.ino));
            if let Some(parent) = record.node.parent.as_deref() {
                if let Ok(parent) = store.record(parent) {
                    self.enqueue_invalidation(Invalidation::Entry(parent.ino, record.node.name));
                }
            }
        }
        if !store
            .abandon_unconfirmed_creation(id)
            .map_err(io::Error::other)?
        {
            return Err(io::Error::other("abandon unavailable; state changed"));
        }
        drop(store);
        self.signal_upload();
        Ok(path)
    }
    pub fn signal_upload(&self) {
        *self.upload_signal.0.lock().unwrap() = true;
        self.upload_signal.1.notify_all();
    }
    /// Enqueue a bounded local wake; no Store or network wait on the UI path.
    pub fn request_issue_recheck(&self) -> bool {
        let fresh = !self.recheck_requested.swap(true, Ordering::AcqRel);
        self.signal_upload();
        fresh
    }
    /// Last background failure message, for callers that only render text.
    pub fn last_error(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap()
            .as_ref()
            .map(|failure| failure.message.to_string())
    }
    pub fn background_failure(&self) -> Option<BackgroundFailure> {
        self.failure.lock().unwrap().clone()
    }
    fn note_failure(&self, source: BackgroundSource) {
        let mut failure = self.failure.lock().unwrap();
        let since_ms = failure
            .as_ref()
            .filter(|current| current.source == source)
            .map(|current| current.since_ms)
            .unwrap_or_else(crate::background::now_ms);
        *failure = Some(BackgroundFailure {
            source,
            message: source.message(),
            since_ms,
        });
    }
    fn clear_failure(&self, source: BackgroundSource) {
        let mut failure = self.failure.lock().unwrap();
        if failure
            .as_ref()
            .is_some_and(|current| current.source == source)
        {
            *failure = None;
        }
    }
    pub fn clear_all_failures(&self) {
        *self.failure.lock().unwrap() = None;
    }
    /// Consume a user-requested recheck while the caller holds the Store.
    fn handle_recheck_request(&self, store: &mut drive_core::Store) {
        store.request_namespace_recheck();
        if drive_core::write_permissions::reset_session(store).is_err() {
            self.note_failure(BackgroundSource::PermissionRecheck);
        } else {
            // Re-arm the bounded read-only reconciliation for uncertain
            // uploads; operation states are untouched.
            let _ = store.reset_upload_reconcile_budget();
            self.clear_failure(BackgroundSource::PermissionRecheck);
        }
    }
    /// Run one cycle and record/clear only the transient failures it observed.
    fn run_upload_cycle(&self) -> CycleOutcome {
        match self.upload_cycle() {
            Ok(outcome) => {
                if outcome.ran {
                    self.clear_failure(BackgroundSource::UploadQueueStopped);
                }
                outcome
            }
            Err(error) if error.kind() != io::ErrorKind::NotConnected => {
                self.note_failure(BackgroundSource::UploadQueueStopped);
                CycleOutcome {
                    ran: false,
                    confirmed: 0,
                }
            }
            Err(_) => CycleOutcome {
                ran: false,
                confirmed: 0,
            },
        }
    }
    pub fn upload_loop(&self, stop: &std::sync::atomic::AtomicBool) {
        self.upload_loop_with(stop, UPLOAD_WAIT_INTERVAL, UPLOAD_REFRESH_MAX_INTERVAL);
    }
    /// Upload worker loop.
    ///
    /// A signal (pin/retry/recheck, remote event batch, snapshot install) or a
    /// due retry deadline wakes the loop immediately instead of waiting for the
    /// idle poll, and a cycle that confirmed uploads runs the next cycle
    /// back-to-back: operations appended by the previous cycle are drained
    /// instead of sitting until the next 1s poll.
    ///
    /// Hydration refreshes are charged against upload progress, because
    /// `refresh_page()` enumerates durable download intent. A wake that
    /// produced no upload work refreshes immediately (pins, retries, events and
    /// startup must never wait for the poll), while a productive cycle only
    /// marks the refresh pending and runs it on the next idle tick or after
    /// `refresh_max_interval`. Deferral therefore never drops pinned, stale or
    /// retryable download intent; it only avoids paying the enumeration once per
    /// uploaded operation.
    fn upload_loop_with(
        &self,
        stop: &std::sync::atomic::AtomicBool,
        wait_interval: Duration,
        refresh_max_interval: Duration,
    ) {
        self.signal_upload();
        let mut refresh_pending = false;
        let mut scan = DownloadScan::default();
        let mut last_retry_poll = Instant::now();
        let mut pending_since = Instant::now();
        // Set once a cycle confirmed an upload: the next iteration runs it
        // back-to-back without waiting for a wake or the poll timeout.
        let mut drain = false;
        let mut last_storage_prune = Instant::now();
        while !stop.load(Ordering::Acquire) {
            let mut wake = self.upload_signal.0.lock().unwrap();
            if !*wake && !drain && scan.after.is_none() && !stop.load(Ordering::Acquire) {
                wake = self
                    .upload_signal
                    .1
                    .wait_timeout(wake, wait_interval)
                    .unwrap()
                    .0;
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            let signaled = *wake;
            *wake = false;
            drop(wake);
            // A back-to-back cycle is not a fresh signal: it may only refresh
            // when a retry deadline is due or the deferred interval elapsed.
            let auto = drain;
            drain = false;
            if scan.after.is_some() {
                if !self.connection().is_connected() {
                    scan = DownloadScan::default();
                    continue;
                }
                // Continuations yield to real signals and timed maintenance,
                // without enumerating retry records once per metadata page.
                if !signaled && !auto && last_retry_poll.elapsed() < wait_interval {
                    self.refresh_page(&mut scan);
                    continue;
                }
                scan.rescan |= signaled;
            }
            last_retry_poll = Instant::now();
            // Download deadlines, bounded namespace observation deadlines and
            // the uncertain-upload reconciliation budget. Namespace intent
            // remains durable; its backoff is local to this process. This check
            // does not enumerate the NAS.
            let retry_due = {
                let mut store = self.store.lock().unwrap();
                if self.recheck_requested.swap(false, Ordering::AcqRel) {
                    self.handle_recheck_request(&mut store);
                }
                store
                    .next_download_retry()
                    .ok()
                    .flatten()
                    .is_some_and(|at| at <= unix_seconds())
                    || store.namespace_recovery_due().unwrap_or(false)
                    || store
                        .upload_reconcile_due(unix_seconds() as i64)
                        .unwrap_or(false)
            };
            if !signaled && !retry_due && !auto {
                // Idle poll: settle a deferred hydration refresh now that the
                // queue is quiet, without competing with upload progress.
                if last_storage_prune.elapsed() >= STORAGE_PRUNE_INTERVAL {
                    last_storage_prune = Instant::now();
                    // Bounded bookkeeping cleanup; failures keep the old rows
                    // and are retried on the next interval.
                    let mut store = self.store.lock().unwrap();
                    let _ = store.prune_storage();
                }
                if (refresh_pending || scan.after.is_some()) && self.connection().is_connected() {
                    refresh_pending = false;
                    self.refresh_page(&mut scan);
                }
                continue;
            }
            if !self.connection().is_connected() {
                continue;
            }
            // A gated cycle observed nothing; it must not clear a failure that
            // this cycle never re-verified.
            let outcome = self.run_upload_cycle();
            if outcome.confirmed > 0 {
                if !refresh_pending {
                    refresh_pending = true;
                    pending_since = Instant::now();
                }
                drain = true;
                // Retry deadlines and the deferred-hydration cap still refresh
                // while uploads drain.
                if !retry_due && pending_since.elapsed() < refresh_max_interval {
                    continue;
                }
            } else if auto && !retry_due {
                // The back-to-back cycle found no more upload work. Leave the
                // deferred refresh to the idle tick instead of paying it here.
                continue;
            }
            refresh_pending = false;
            // Pin actions must not wait for a remote event to wake hydration.
            // A wake that produced no upload work is evidence the queue is
            // idle, so refresh without waiting for the poll timeout.
            if self.connection().is_connected() {
                self.refresh_page(&mut scan);
            }
        }
    }
    /// Reconciliation sends only read queries. Unknown outcomes never re-upload.
    pub fn upload_pending(&self, reconcile: bool) -> io::Result<usize> {
        match self.upload_pending_pass(reconcile)? {
            UploadPass::Gated => Ok(0),
            UploadPass::Ran(confirmed) => Ok(confirmed),
        }
    }
    /// One queue cycle: reconcile uncertain commits, drain namespace intents,
    /// then submit pending uploads. `ran` is false when every pass was gated.
    fn upload_cycle(&self) -> io::Result<CycleOutcome> {
        let mut ran = false;
        let mut confirmed = 0;
        if let UploadPass::Ran(count) = self.upload_pending_pass(true)? {
            ran = true;
            confirmed += count;
        }
        self.namespace_pending()?;
        if let UploadPass::Ran(count) = self.upload_pending_pass(false)? {
            ran = true;
            confirmed += count;
        }
        Ok(CycleOutcome { ran, confirmed })
    }
    /// Pass body shared by `upload_pending` and one `upload_cycle` step.
    fn upload_pending_pass(&self, reconcile: bool) -> io::Result<UploadPass> {
        let _mutation = self.recovery_gate.read().unwrap();
        if self.session_pending.load(Ordering::Acquire) {
            return Ok(UploadPass::Gated);
        }
        // A restored process has a fresh in-memory lock. Only the durable gate
        // prevents it from reconciling or submitting against an incomplete tree.
        // Reconciliation is read-only remotely but changes local operation state.
        if self
            .store
            .lock()
            .unwrap()
            .initialization_writeback_blocked()
            .map_err(io::Error::other)?
        {
            return Ok(UploadPass::Gated);
        }
        use sha2::Digest;
        use std::io::{Read, Seek, SeekFrom};
        let rpc = self.connection();
        if !rpc.is_connected() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "worker offline; queue retained",
            ));
        }
        let operations = {
            let store = self.store.lock().unwrap();
            if reconcile {
                store
                    .upload_reconcile_operations(unix_seconds() as i64)
                    .map_err(io::Error::other)?
            } else {
                store
                    .upload_operations("pending")
                    .map_err(io::Error::other)?
            }
        };
        let mut confirmed = 0;
        let mut blocked: Option<String> = None;
        for op in operations {
            let (mut job, scope) = {
                let mut s = self.store.lock().unwrap();
                let job = match s.upload_job(&op) {
                    Ok(job) => job,
                    Err(error) => {
                        if !reconcile {
                            s.record_upload_preparation_failure(&op, "local_storage").map_err(io::Error::other)?;
                        }
                        return Err(io::Error::other(error));
                    }
                };
                (
                    job,
                    s.scope_path().map_err(io::Error::other)?,
                )
            };
            let permission_targets=drive_core::write_permissions::upload_targets(&job.node);
            // Issue #50: an excluded path must never be uploaded. A stale
            // pending operation is removed by the restart cleanup; skipping it
            // here is the defense-in-depth guard for work queued before the
            // rules applied.
            if self.node_excluded(&job.node.id) {
                continue;
            }
            if !reconcile && drive_core::write_permissions::targets_denied(&self.store.lock().unwrap(),&permission_targets).map_err(io::Error::other)? {
                blocked=Some("permission_denied".into());continue;
            }
            // Preparation is read-only remotely. A failed attempt is history,
            // not an uncertain mutation, and its raw error is never persisted.
            let record_preparation_failure = |kind: &str| -> io::Result<()> {
                if !reconcile {
                    self.store.lock().unwrap().record_upload_preparation_failure(&op, kind)
                        .map_err(io::Error::other)?;
                }
                Ok(())
            };
            let mut h = sha2::Sha256::new();
            let mut buf = [0; 65536];
            loop {
                let n = match job.file.read(&mut buf) {
                    Ok(n) => n,
                    Err(error) => { record_preparation_failure("local_storage")?; return Err(error); }
                };
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            if let Err(error) = job.file.seek(SeekFrom::Start(0)) {
                record_preparation_failure("local_storage")?;
                return Err(error);
            }
            let sha256 = format!("{:x}", h.finalize());
            if !reconcile && job.node.version == drive_core::creations::CREATE_VERSION {
                let (parent, cursor) = {
                    let s = self.store.lock().unwrap();
                    (
                        s.node(
                            job.node
                                .parent
                                .as_deref()
                                .ok_or_else(|| io::Error::other("creation parent absent"))?,
                        )
                        .map_err(io::Error::other)?,
                        s.cursor().map_err(io::Error::other)?,
                    )
                };
                if parent.version == drive_core::creations::CREATE_VERSION {
                    continue;
                }
                let path = format!("{}/{}", scope.trim_end_matches('/'), job.relative_path);
                let prepared = match rpc.call(
                    Command::PrepareUpload {
                        node: job.node.clone(),
                        parent,
                        path,
                        sha256: sha256.clone(),
                        cursor,
                    },
                    Duration::from_secs(120),
                ) {
                    Ok(reply) => reply,
                    Err(error) => {
                        record_preparation_failure(if error.kind() == io::ErrorKind::InvalidData { "protocol" } else { "network" })?;
                        return Err(error);
                    }
                };
                match prepared.body {
                    Response::UploadPrepared { origin } => {
                        // The operation is still pending: a lost preparation reply
                        // is safe to repeat because no mutation was sent.
                        let saved_origin = self
                            .store
                            .lock()
                            .unwrap()
                            .prepare_upload_origin(&op, &origin, &sha256);
                        if saved_origin.is_err() {
                            record_preparation_failure("protocol")?;
                            continue;
                        }
                    }
                    Response::Conflict => {
                        let mut s = self.store.lock().unwrap();
                        if s.mark_upload_started(&op).is_ok() {
                            s.conflict_upload(&op).map_err(io::Error::other)?;
                        }
                        continue;
                    }
                    Response::Failed { .. } => {
                        record_preparation_failure("server_rejected")?;
                        continue;
                    }
                    _ => {
                        record_preparation_failure("protocol")?;
                        continue;
                    }
                }
            }
            let (node, path, origin, mtime) = {
                let mut s = self.store.lock().unwrap();
                let fresh = s.upload_job(&op).map_err(io::Error::other)?;
                if !reconcile {
                    if let Err(error) = s.mark_upload_started(&op) {
                        // Surface the concrete dependency; a silent continue made
                        // the whole queue look idle in the transfer list.
                        blocked = Some(error.to_string());
                        continue;
                    }
                }
                (
                    fresh.node,
                    format!("{}/{}", scope.trim_end_matches('/'), fresh.relative_path),
                    s.upload_origin(&op).map_err(io::Error::other)?,
                    fresh.mtime,
                )
            };
            let node_id = node.id.clone();
            let outcome = rpc.call_with_descriptor(
                Command::Upload {
                    origin,
                    node,
                    path,
                    sha256,
                    reconcile,
                    mtime,
                },
                Duration::from_secs(1800),
                Some(job.file.into()),
            );
            let mut s = self.store.lock().unwrap();
            match outcome {
                Ok(reply) => match reply.body {
                    Response::Created { node, remote } => {
                        if let Err(e) = s.validate_upload_mtime(&op, &node) {
                            if !reconcile {
                                s.mark_upload_uncertain_diagnosed(
                                    &op,
                                    CommitCategory::Protocol,
                                    Some("server confirmation failed local mtime validation"),
                                )
                                .map_err(io::Error::other)?;
                            } else {
                                s.note_upload_reconcile_attempt_diagnosed(
                                    &op,
                                    unix_seconds() as i64,
                                    CommitCategory::Protocol,
                                    Some("reconcile confirmation failed local mtime validation"),
                                )
                                .map_err(io::Error::other)?;
                            }
                            return Err(io::Error::other(e));
                        }
                        s.confirm_upload_identity(&op, &node.version, Some(&remote))
                            .map_err(io::Error::other)?;
                        drive_core::write_permissions::observe_targets(&s,&permission_targets,true).map_err(io::Error::other)?;
                        confirmed += 1;
                    }
                    Response::Committed { node } => {
                        if let Err(e) = s.validate_upload_mtime(&op, &node) {
                            if !reconcile {
                                s.mark_upload_uncertain_diagnosed(
                                    &op,
                                    CommitCategory::Protocol,
                                    Some("server confirmation failed local mtime validation"),
                                )
                                .map_err(io::Error::other)?;
                            } else {
                                s.note_upload_reconcile_attempt_diagnosed(
                                    &op,
                                    unix_seconds() as i64,
                                    CommitCategory::Protocol,
                                    Some("reconcile confirmation failed local mtime validation"),
                                )
                                .map_err(io::Error::other)?;
                            }
                            return Err(io::Error::other(e));
                        }
                        s.confirm_upload(&op, &node.version)
                            .map_err(io::Error::other)?;
                        drive_core::write_permissions::observe_targets(&s,&permission_targets,true).map_err(io::Error::other)?;
                        confirmed += 1;
                    }
                    Response::PermissionDenied{node,action} => {
                        if !reconcile {
                            drive_core::write_permissions::refuse_operation(&s,&op,false,&permission_targets,&node,action).map_err(io::Error::other)?;
                            blocked=Some("permission_denied".into());
                        } else {
                            // The server still has not acted. A read-only
                            // reconciliation spends one bounded attempt and
                            // writes no denial or ACL evidence.
                            s.note_upload_reconcile_attempt_diagnosed(
                                &op,
                                unix_seconds() as i64,
                                CommitCategory::PermissionUncertain,
                                Some("server denied the mutation while reconciling; commit not observed"),
                            )
                            .map_err(io::Error::other)?;
                            if s.is_locally_deleted(&node).map_err(io::Error::other)? {
                                s.retire_unconfirmed_creation(&op).map_err(io::Error::other)?;
                            }
                        }
                    }
                    Response::MutationPermissionUncertain { code } => {
                        if !reconcile {
                            drive_core::write_permissions::mutation_permission_uncertain(&s,&op,false,code).map_err(io::Error::other)?;
                            blocked=Some("permission_commit_uncertain".into());
                        } else {
                            s.note_upload_reconcile_attempt_diagnosed(
                                &op,
                                unix_seconds() as i64,
                                CommitCategory::PermissionUncertain,
                                Some("permission response during reconcile; commit unconfirmed"),
                            )
                            .map_err(io::Error::other)?;
                            if s.is_locally_deleted(&node_id).map_err(io::Error::other)? {
                                s.retire_unconfirmed_creation(&op).map_err(io::Error::other)?;
                            }
                        }
                    }
                    Response::Conflict => {
                        if !reconcile {
                            s.conflict_upload(&op).map_err(io::Error::other)?;
                        } else if s
                            .is_locally_deleted(&node_id)
                            .map_err(io::Error::other)?
                        {
                            // The local creation is gone. Spend one bounded
                            // attempt and retire the intent instead of
                            // parking the operation behind a conflict that
                            // can never be resolved.
                            s.note_upload_reconcile_attempt_diagnosed(
                                &op,
                                unix_seconds() as i64,
                                CommitCategory::ServerRejected,
                                Some("conflict during reconcile; local creation already deleted"),
                            )
                            .map_err(io::Error::other)?;
                            s.retire_unconfirmed_creation(&op).map_err(io::Error::other)?;
                        } else {
                            s.conflict_upload(&op).map_err(io::Error::other)?;
                        }
                    }
                    _ => {
                        if !reconcile {
                            s.mark_upload_uncertain_diagnosed(
                                &op,
                                CommitCategory::Protocol,
                                Some("server returned an unexpected reply; commit unconfirmed"),
                            )
                            .map_err(io::Error::other)?;
                        } else {
                            // The server replied, but not with a confirmation.
                            // This is still an unconfirmed observation, so it
                            // spends one bounded attempt and never fabricates
                            // a terminal state. A locally deleted creation is
                            // retired instead of waiting for more replies.
                            s.note_upload_reconcile_attempt_diagnosed(
                                &op,
                                unix_seconds() as i64,
                                CommitCategory::Protocol,
                                Some("server returned an unexpected reply during reconcile"),
                            )
                            .map_err(io::Error::other)?;
                            if s
                                .is_locally_deleted(&node_id)
                                .map_err(io::Error::other)?
                            {
                                s.retire_unconfirmed_creation(&op).map_err(io::Error::other)?;
                            }
                        }
                    }
                },
                Err(error) => {
                    let message = format!("upload commit unknown: {error}");
                    if !reconcile {
                        s.mark_upload_uncertain_diagnosed(
                            &op,
                            CommitCategory::Transport,
                            Some(&message),
                        )
                        .map_err(io::Error::other)?;
                    } else if !transient_reconcile_error(&error) {
                        // Transport loss does not spend the visible retry
                        // budget; reconnect recovery keeps the original
                        // bounded allowance intact. The reason is still
                        // persisted so the queue is never unexplained.
                        s.note_upload_reconcile_attempt_diagnosed(
                            &op,
                            unix_seconds() as i64,
                            CommitCategory::Transport,
                            Some(&message),
                        )
                        .map_err(io::Error::other)?;
                    } else {
                        s.record_upload_commit_diagnostic(
                            &op,
                            CommitCategory::Transport,
                            Some("transport lost during reconcile; waiting for reconnect"),
                            0,
                        )
                        .map_err(io::Error::other)?;
                    }
                    return Err(io::Error::other("commit unknown; reconciliation required"));
                }
            }
        }
        if !reconcile {
            *self.upload_block.lock().unwrap() = blocked;
        }
        Ok(UploadPass::Ran(confirmed))
    }
}

#[cfg(test)]
#[path = "upload_tests.rs"]
mod upload_tests;

#[cfg(test)]
#[path = "namespace_reconcile_tests.rs"]
mod namespace_reconcile_tests;

#[cfg(test)]
#[path = "background_error_tests.rs"]
mod background_error_tests;

#[cfg(test)]
#[path = "loop_tests.rs"]
mod loop_tests;

#[cfg(test)]
#[path = "download_publication_tests.rs"]
mod download_publication_tests;

#[path = "namespace.rs"]
mod namespace;

#[derive(Debug)]
struct RootUnavailable;
impl std::fmt::Display for RootUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("selected native root unavailable; local contents retained")
    }
}
impl std::error::Error for RootUnavailable {}
pub(crate) fn is_root_unavailable(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<RootUnavailable>())
}
pub(crate) fn capacity_error(error: &io::Error) -> Option<&'static str> {
    match error.to_string().as_str() {
        "native_index_capacity" => Some("native_index_capacity"),
        "native_response_capacity" => Some("native_response_capacity"),
        _ => None,
    }
}
/// Marks a recoverable upstream signal: the runtime rebuilds locally instead of
/// asking a human (#10). Kept as an `io::Error` payload so the existing channel
/// plumbing and content-free diagnostics stay unchanged.
#[derive(Debug)]
struct RecoveryRequired {
    cause: &'static str,
}
impl std::fmt::Display for RecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "native recovery required: {}", self.cause)
    }
}
impl std::error::Error for RecoveryRequired {}
fn recovery_required_error(cause: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, RecoveryRequired { cause })
}
pub(crate) fn recovery_cause(error: &io::Error) -> Option<&'static str> {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<RecoveryRequired>())
        .map(|marker| marker.cause)
}
#[cfg(test)]
pub(crate) fn recovery_test_error(cause: &'static str) -> io::Error {
    recovery_required_error(cause)
}
fn recovery_cause_for_reason(reason: crate::initialization::RecoveryReason) -> &'static str {
    use crate::initialization::RecoveryReason;
    use drive_core::recovery_runs as runs;
    match reason {
        RecoveryReason::InitialIndex => runs::CAUSE_INITIAL_INDEX,
        RecoveryReason::PermissionRecheck => runs::CAUSE_PERMISSION_RECHECK,
        RecoveryReason::CursorInvalidated => runs::CAUSE_CURSOR_INVALIDATED,
        RecoveryReason::FilteredTypeChanged => runs::CAUSE_FILTERED_TYPE_CHANGED,
        RecoveryReason::SnapshotChanged => runs::CAUSE_SNAPSHOT_CHANGED,
        RecoveryReason::RescanLater => runs::CAUSE_RESCAN_LATER,
        RecoveryReason::MergeMode => runs::CAUSE_MERGE_MODE,
        RecoveryReason::RootUnavailable => runs::CAUSE_ROOT_UNAVAILABLE,
    }
}
fn recovery_reason(cause: &'static str) -> crate::initialization::RecoveryReason {
    use crate::initialization::RecoveryReason;
    use drive_core::recovery_runs as runs;
    match cause {
        runs::CAUSE_RESCAN_LATER => RecoveryReason::RescanLater,
        runs::CAUSE_MERGE_MODE => RecoveryReason::MergeMode,
        runs::CAUSE_SNAPSHOT_CHANGED => RecoveryReason::SnapshotChanged,
        runs::CAUSE_CURSOR_INVALIDATED => RecoveryReason::CursorInvalidated,
        _ => RecoveryReason::InitialIndex,
    }
}
fn recovery_failure_reason(error: &io::Error) -> &'static str {
    if recovery_cause(error).is_some() {
        return "recovery_rebootstrap_requested";
    }
    match error.kind() {
        io::ErrorKind::NotConnected => "transport_unavailable",
        io::ErrorKind::TimedOut => "timeout",
        io::ErrorKind::InvalidData => "invalid_recovery_response",
        io::ErrorKind::Interrupted => "interrupted",
        _ => "recovery_failed",
    }
}
#[cfg(test)]
fn recovery_delay(_cause: &'static str, _attempt: u32) -> Duration {
    // Unit tests assert the bounded loop, not the wall-clock ladder.
    Duration::ZERO
}
#[cfg(not(test))]
fn recovery_delay(cause: &'static str, attempt: u32) -> Duration {
    use drive_core::recovery_runs as runs;
    let index = attempt.saturating_sub(1) as usize;
    let millis = if matches!(cause, runs::CAUSE_RESCAN_LATER | runs::CAUSE_MERGE_MODE) {
        [0u64, 5_000, 15_000][index.min(2)]
    } else {
        [2_000u64, 5_000, 10_000][index.min(2)]
    };
    Duration::from_millis(millis)
}
fn unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
fn operation_error(body: Response) -> io::Error {
    use crate::connection_diagnostics::Cause;
    if let Response::Failed { category } = &body {
        if matches!(
            category.as_str(),
            "native_index_capacity" | "native_response_capacity"
        ) {
            return io::Error::new(io::ErrorKind::InvalidData, category.clone());
        }
    }
    if matches!(&body, Response::Failed { category } if category == "native_root_unavailable") {
        return io::Error::new(io::ErrorKind::InvalidData, RootUnavailable);
    }
    if matches!(&body, Response::Failed { category } if category == crate::worker::WORKER_OVERLOADED_CATEGORY) {
        // The bounded worker queue refused this command. It is retryable and
        // session-preserving; it must not masquerade as a transport loss.
        return io::Error::new(io::ErrorKind::TimedOut, Cause::WorkerOverloaded);
    }
    if let Response::Failed { category } = &body {
        let timeout = match category.as_str() {
            "native_receive_idle" => Some(Cause::NativeReceiveIdle),
            "native_notification_setup_timeout" => Some(Cause::NativeSetupTimeout),
            "native_send_timeout" => Some(Cause::NativeSendTimeout),
            "native_response_timeout" => Some(Cause::NativeResponseTimeout),
            _ => None,
        };
        if let Some(cause) = timeout {
            return io::Error::new(io::ErrorKind::TimedOut, cause);
        }
        if let Some(code) = category
            .strip_prefix("native_server_code:")
            .and_then(|code| code.parse::<u32>().ok())
        {
            return io::Error::new(
                io::ErrorKind::InvalidData,
                Cause::NativeServerRejected(code),
            );
        }
        if category == "session_expired" {
            return io::Error::new(io::ErrorKind::NotConnected, Cause::SessionExpired);
        }
        if category == "native_cursor_reset" {
            return io::Error::new(io::ErrorKind::InvalidData, Cause::NativeCursorReset);
        }
        if let Some(cause) = category
            .strip_prefix(drive_core::recovery_runs::TOKEN_PREFIX)
            .and_then(drive_core::recovery_runs::reason_cause)
        {
            return recovery_required_error(cause);
        }
    }
    let kind = match body {
        Response::Failed { category }
            if matches!(category.as_str(), "transport" | "session_expired") =>
        {
            io::ErrorKind::NotConnected
        }
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(
        kind,
        "native event stream unavailable; recovery may be required",
    )
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
#[path = "overload_mapping_tests.rs"]
mod overload_mapping_tests;

/// A waiting reader re-checks the retry gate at most this often, so a
/// cancellation or a republished retry deadline is observed without a busy
/// 25 ms loop. The 35 s foreground window therefore needs ≤ 140 checks.
const RETRY_WAIT_SLICE: Duration = Duration::from_millis(250);

fn retry_wait_slice(remaining: Duration) -> Duration {
    remaining.min(RETRY_WAIT_SLICE)
}

/// Transport loss during a read-only reconciliation attempt is not evidence
/// that the server rejected the change. It must not spend the bounded retry
/// budget that the user can see.
fn transient_reconcile_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
            | io::ErrorKind::Interrupted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::UnexpectedEof
    )
}

#[cfg(test)]
mod connection_diagnostic_categories {
    use super::*;
    use crate::connection_diagnostics::{Cause, retryable};
    #[test]
    fn staged_timeouts_preserve_event_and_download_retry_semantics() {
        for (category, expected) in [
            ("native_receive_idle", Cause::NativeReceiveIdle),
            (
                "native_notification_setup_timeout",
                Cause::NativeSetupTimeout,
            ),
            ("native_send_timeout", Cause::NativeSendTimeout),
            ("native_response_timeout", Cause::NativeResponseTimeout),
        ] {
            let error = operation_error(Response::Failed {
                category: category.into(),
            });
            assert!(retryable(&error));
            assert_eq!(Cause::from_io(&error), expected);
            assert_eq!(
                download_failure_category(category),
                (DownloadFailureKind::Transport, None)
            );
        }
        let error = operation_error(Response::Failed {
            category: "native_server_code:32772".into(),
        });
        assert!(!retryable(&error));
        assert_eq!(Cause::from_io(&error), Cause::NativeServerRejected(32772));
        let error = operation_error(Response::Failed {
            category: "synthetic-private-input".into(),
        });
        assert!(!error.to_string().contains("synthetic-private-input"));
        assert_eq!(Cause::from_io(&error), Cause::ProtocolOrLocal);
    }
}
fn download_failure_category(category: &str) -> (DownloadFailureKind, Option<u32>) {
    use DownloadFailureKind::*;
    if let Some(code) = category
        .strip_prefix("native_server_code:")
        .and_then(|n| n.parse::<u32>().ok())
    {
        return (ServerRejected, Some(code));
    }
    (
        match category {
            "transport"
            | "native_receive_idle"
            | "native_notification_setup_timeout"
            | "native_send_timeout"
            | "native_response_timeout" => Transport,
            "session_expired" => SessionExpired,
            _ => InvalidContent,
        },
        None,
    )
}

#[cfg(test)]
mod download_scheduler_tests {
    use super::*;
    use crate::transport;
    use std::{
        io::{Seek, SeekFrom, Write},
        sync::atomic::AtomicBool,
        time::Instant,
    };
    #[test]
    fn obsolete_ticket_cannot_displace_current_version_retry_gate() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path()).unwrap();
        let root = Node { id: "root".into(), parent: None, name: "root".into(), version: "v1".into(), directory: true, metadata: None };
        let file = Node { id: "file".into(), parent: Some("root".into()), name: "file".into(), version: "v2".into(), directory: false, metadata: None };
        store.install_remote_snapshot(&[root, file], "1", "server").unwrap();
        store.ensure_fs_root("root").unwrap();
        let current = DownloadTicket { id: "file".into(), version: "v2".into() };
        let old = DownloadTicket { id: "file".into(), version: "v1".into() };
        store.begin_download(&current).unwrap();
        store.fail_download(&current, DownloadFailureKind::Transport, None, 100).unwrap();
        let failure = store.download_failure("file").unwrap().unwrap();
        let bridge = Bridge::offline(Arc::new(drive_core::SharedStore::new(store))).unwrap();
        let start = Instant::now();
        let mut store = bridge.store.lock().unwrap();
        bridge.publish_download_retry(&store, &current, 100, start).unwrap();
        assert!(!bridge.retry_clock_ready(&store, &old, 500).unwrap());
        // This no-op is the real late-result path: it must not publish v2's
        // failure under v1 and thereby evict v2's original monotonic deadline.
        store.fail_download(&old, DownloadFailureKind::Transport, None, 500).unwrap();
        bridge.publish_download_retry(&store, &old, 500, start).unwrap();
        assert_eq!(store.download_failure("file").unwrap(), Some(failure.clone()));
        assert!(!bridge.download_retry_clock.lock().unwrap().ready(
            &current, Some(&failure), 500, start + Duration::from_secs(1)));
        assert!(bridge.download_retry_clock.lock().unwrap().ready(
            &current, Some(&failure), 500, start + Duration::from_secs(2)));
    }
    #[test]
    fn durable_retry_wakes_without_remote_event_and_clears_failure() {
        retry_roundtrip(false, "native_server_code:32772");
    }
    #[test]
    fn concurrent_foreground_reads_wait_for_shared_retry_without_reopen() {
        retry_roundtrip(true, "native_server_code:32772");
    }
    #[test]
    fn foreground_reads_respect_terminal_failure_and_worker_disconnect() {
        for terminal in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut store = Store::open(directory.path()).unwrap();
            let root = Node {
                id: "root".into(),
                parent: None,
                name: "root".into(),
                version: "v1".into(),
                directory: true,
                metadata: None,
            };
            let file = Node {
                id: "file".into(),
                parent: Some("root".into()),
                name: "A.doc".into(),
                version: "v1".into(),
                directory: false,
                metadata: None,
            };
            store
                .install_remote_snapshot(&[root, file.clone()], "1", "server")
                .unwrap();
            store.ensure_fs_root("root").unwrap();
            let ticket = DownloadTicket {
                id: file.id.clone(),
                version: file.version.clone(),
            };
            for _ in 0..if terminal { 5 } else { 1 } {
                store.begin_download(&ticket).unwrap();
                store
                    .fail_download(
                        &ticket,
                        DownloadFailureKind::ServerRejected,
                        Some(32772),
                        unix_seconds() + 60,
                    )
                    .unwrap();
            }
            let store = Arc::new(drive_core::SharedStore::new(store));
            let (socket, peer) = UnixStream::pair().unwrap();
            let bridge =
                Bridge::from_connection(store.clone(), Arc::new(Rpc::new(socket).unwrap()))
                    .unwrap();
            let mut peer = Some(peer);
            if !terminal {
                drop(peer.take());
                let deadline = Instant::now() + Duration::from_secs(2);
                while bridge.connection().is_connected() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let started = Instant::now();
            assert_eq!(
                bridge.ensure(&file),
                Err(if terminal {
                    libc::EAGAIN
                } else {
                    libc::ENETDOWN
                })
            );
            assert!(started.elapsed() < Duration::from_secs(1));
            assert_eq!(bridge.downloads.load(Ordering::Relaxed), 0);
            let failure = store
                .lock()
                .unwrap()
                .download_failure("file")
                .unwrap()
                .unwrap();
            assert_eq!(failure.attempts, if terminal { 5 } else { 1 });
            drop(peer);
        }
    }
    #[test]
    fn concurrent_foreground_reads_wait_for_transport_backoff_after_reconnect() {
        retry_roundtrip(true, "transport");
    }
    #[test]
    fn concurrent_retry_observer_can_resume_after_request_is_queued() {
        retry_roundtrip_observed(true, "native_server_code:32772", true);
    }
    fn retry_roundtrip(foreground: bool, failure_category: &'static str) {
        retry_roundtrip_observed(foreground, failure_category, false);
    }
    fn retry_roundtrip_observed(
        foreground: bool,
        failure_category: &'static str,
        queued_observer: bool,
    ) {
        let d = tempfile::tempdir().unwrap();
        let mut store = Store::open(d.path()).unwrap();
        let root = Node {
            id: "root".into(),
            parent: None,
            name: "root".into(),
            version: "v1".into(),
            directory: true,
            metadata: None,
        };
        let file = Node {
            id: "file".into(),
            parent: Some("root".into()),
            name: "A.doc".into(),
            version: "v1".into(),
            directory: false,
            metadata: None,
        };
        store
            .install_remote_snapshot(&[root, file], "1", "server")
            .unwrap();
        store.ensure_fs_root("root").unwrap();
        if !foreground {
            store.pin("file", true).unwrap();
        }
        let store = Arc::new(drive_core::SharedStore::new(store));
        let (a, mut b) = UnixStream::pair().unwrap();
        b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let bridge = Arc::new(
            Bridge::from_connection(store.clone(), Arc::new(Rpc::new(a).unwrap())).unwrap(),
        );
        let peer_store = store.clone();
        let peer = std::thread::spawn(move || {
            let (request, _) = transport::receive::<Envelope<Command>>(&mut b).unwrap();
            assert!(matches!(request.body, Command::Download { .. }));
            // Start before sending: once Failed is sent, the client can already
            // persist the deadline and retry while this observer is descheduled.
            let first = Instant::now();
            let failed_at = unix_seconds();
            transport::send(
                &mut b,
                &Envelope {
                    version: VERSION,
                    id: request.id,
                    body: Response::Failed {
                        category: failure_category.into(),
                    },
                },
                None,
            )
            .unwrap();
            if queued_observer {
                // Deterministically cover an observer resuming only after the
                // retry is queued. No extra retry delay or product clock change.
                let mut poll = libc::pollfd {
                    fd: std::os::fd::AsRawFd::as_raw_fd(&b),
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(unsafe { libc::poll(&mut poll, 1, 5_000) }, 1);
                assert_ne!(poll.revents & libc::POLLIN, 0);
            }
            let (request, _) = transport::receive::<Envelope<Command>>(&mut b).unwrap();
            // Capture both clocks before taking the Store lock, so diagnostic
            // work cannot make an early request satisfy the original bound.
            let elapsed = first.elapsed();
            let received_at = unix_seconds();
            let failure_at_receive = peer_store.lock().unwrap().download_failure("file").unwrap();
            assert!(elapsed >= Duration::from_millis(900),
                "early retry: elapsed={elapsed:?}, failed_at={failed_at}, received_at={received_at}, download={}, failure={failure_at_receive:?}",
                matches!(&request.body, Command::Download { .. }));
            assert!(matches!(request.body, Command::Download { .. }));
            {
                let store = peer_store.lock().unwrap();
                let failure = store.download_failure("file").unwrap().unwrap();
                assert_eq!(failure.attempts, 1);
                let retry_at = failure.retry_at.unwrap();
                assert!(retry_at >= failed_at + 2);
                assert!(unix_seconds() >= retry_at);
                assert!(
                    !store
                        .download_ready(
                            &DownloadTicket {
                                id: "file".into(),
                                version: "v1".into(),
                            },
                            retry_at - 1
                        )
                        .unwrap()
                );
            }
            let mut content = tempfile::tempfile().unwrap();
            content.write_all(b"new").unwrap();
            content.seek(SeekFrom::Start(0)).unwrap();
            let fd: OwnedFd = content.into();
            transport::send(
                &mut b,
                &Envelope {
                    version: VERSION,
                    id: request.id,
                    body: Response::Content {
                        identity: "file".into(),
                        version: "v1".into(),
                        size: 3,
                        sha256: drive_core::sha256(b"new"),
                    },
                },
                Some(&fd),
            )
            .unwrap();
        });
        let stop = Arc::new(AtomicBool::new(false));
        let running = bridge.clone();
        let flag = stop.clone();
        let scheduler = std::thread::spawn(move || {
            if foreground {
                let barrier = Arc::new(std::sync::Barrier::new(8));
                let readers: Vec<_> = (0..8)
                    .map(|_| {
                        let bridge = running.clone();
                        let barrier = barrier.clone();
                        std::thread::spawn(move || {
                            let node = bridge.store.lock().unwrap().node("file").unwrap();
                            barrier.wait();
                            bridge.ensure(&node).unwrap();
                        })
                    })
                    .collect();
                for reader in readers {
                    reader.join().unwrap();
                }
            } else {
                running.upload_loop(&flag);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(9);
        while store.lock().unwrap().open_cached("file").is_err() {
            if Instant::now() > deadline {
                stop.store(true, Ordering::Release);
                bridge.signal_upload();
                scheduler.join().unwrap();
                panic!("durable retry did not hydrate");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Release);
        bridge.signal_upload();
        scheduler.join().unwrap();
        peer.join().unwrap();
        assert_eq!(bridge.downloads.load(Ordering::Relaxed), 2);
        assert!(
            store
                .lock()
                .unwrap()
                .download_failure("file")
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
#[path = "snapshot_bridge_tests.rs"]
mod snapshot_bridge_tests;

#[cfg(test)]
#[path = "initialization_gate_tests.rs"]
mod initialization_gate_tests;

#[path = "initialization_owner.rs"]
mod initialization_owner;

#[cfg(test)]
#[path = "event_transfer_tests.rs"]
mod event_transfer_tests;

#[cfg(test)]
#[path = "cancel_bridge_tests.rs"]
mod cancel_bridge_tests;

#[cfg(test)]
mod root_diagnostics_tests {
    use super::*;
    #[test]
    fn scoped_root_failure_has_a_typed_non_retryable_diagnostic() {
        let error = operation_error(Response::Failed {
            category: "native_root_unavailable".into(),
        });
        assert!(is_root_unavailable(&error));
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let ordinary = operation_error(Response::Failed {
            category: "native_server_code:12291".into(),
        });
        assert!(!is_root_unavailable(&ordinary));
        let network = operation_error(Response::Failed {
            category: "transport".into(),
        });
        assert!(!is_root_unavailable(&network));
        assert_eq!(network.kind(), io::ErrorKind::NotConnected);
    }
}

/// Issue #58: typed error the supervisor classifies as an attempt stall rather
/// than an ordinary transport failure, so it takes the bounded stall-rebuild
/// path and records `cause=attempt_stalled` instead of a silent reconnect.
fn attempt_stalled_error(_reason: crate::initialization::StallReason) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        crate::connection_diagnostics::Cause::AttemptStalled,
    )
}

/// Non-blocking on Store and kernel notification delivery; returns whether the
/// bounded queue accepted the message. A rejected committed invalidation
/// suspends the mount's cacheable publication for one quiet lease window (the
/// hub recovers by itself), never a permanent fail-closed (#27).
fn enqueue_invalidation(
    queue: &std::sync::mpsc::SyncSender<Invalidation>,
    hub: &Mutex<Option<drive_fs::NotifyHub>>,
    invalidation: Invalidation,
) -> bool {
    let accepted = queue.try_send(invalidation).is_ok();
    if !accepted {
        let hub = hub.lock().unwrap().clone();
        if let Some(hub) = hub {
            hub.invalidate_delivery_failed();
        }
    }
    accepted
}

#[cfg(test)]
#[path = "notification_queue_tests.rs"]
mod notification_queue_tests;

#[cfg(test)]
#[path = "catch_up_watchdog_tests.rs"]
mod catch_up_watchdog_tests;

#[cfg(test)]
#[path = "cache_invalidation_tests.rs"]
mod cache_invalidation_tests;
