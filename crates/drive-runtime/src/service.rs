//! Long-lived local state owner. Network authentication and event waiting run
//! outside the desktop bus; credentials stay in memory until a keyring unlock.
use crate::{
    bridge::{Bridge, WorkerProcess},
    rpc::Rpc,
    wire::Login,
};
use drive_core::{Store, native::Scope};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, AtomicUsize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub schema: u16,
    pub task_id: String,
    pub host: String,
    pub tls_name: String,
    #[serde(default)]
    pub trusted_ca_pem: Vec<String>,
    pub username: String,
    pub device_id: String,
    pub scope: Scope,
    pub mount: PathBuf,
    pub writable: bool,
    #[serde(default)]
    pub local_policy: Option<drive_core::write_permissions::LocalPolicy>,
    #[serde(default)]
    pub writable_source: Option<String>,
    /// Issue #50: task-scoped exclusion patterns matched against POSIX paths
    /// relative to `scope.path`. Absent in old profiles and therefore empty.
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    /// Issue #56B: what a matching exclusion pattern means for the local view.
    /// Absent in profiles written before the field existed; those default to
    /// `local_only` (visible locally, never synced). `hidden` keeps the issue
    /// #50 behaviour. An unknown value is rejected by serde with the raw value
    /// in the error so the settings UI can show it.
    #[serde(default)]
    pub exclude_mode: drive_core::exclude::ExcludeMode,
}
impl Profile {
    pub fn effective_local_policy(&self) -> drive_core::write_permissions::LocalPolicy {
        self.local_policy.unwrap_or(if self.writable {
            drive_core::write_permissions::LocalPolicy::FollowRemote
        } else { drive_core::write_permissions::LocalPolicy::ExplicitReadOnly })
    }
    /// Pre-compile the profile's exclusion patterns. An empty list is a cheap
    /// constant-time no-op at match time.
    pub fn exclude_rules(&self) -> io::Result<drive_core::exclude::ExcludeRules> {
        drive_core::exclude::ExcludeRules::compile(&self.exclude_patterns)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))
    }
    pub fn read(path: &Path) -> io::Result<Self> {
        use std::io::Read;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.len() > 65536
        {
            return Err(io::Error::other(
                "profile must be an owned private regular file (0600), at most 64 KiB",
            ));
        }
        let mut text = String::new();
        file.take(65537).read_to_string(&mut text)?;
        if text.len() > 65536 {
            return Err(io::Error::other("profile exceeds size limit"));
        }
        let profile: Self = serde_json::from_str(&text).map_err(|error| {
            // Keep the serde detail: an unknown `exclude_mode` value must reach
            // the settings UI with the raw value it contains (#56B).
            io::Error::other(format!("invalid profile format: {error}"))
        })?;
        profile.validate()?;
        Ok(profile)
    }
    pub fn validate(&self) -> io::Result<()> {
        if self.schema != 1
            || uuid::Uuid::parse_str(&self.task_id).is_err()
            || uuid::Uuid::parse_str(&self.device_id).is_err()
            || [&self.host, &self.tls_name, &self.username]
                .iter()
                .any(|s| s.is_empty() || s.len() > 1024 || s.chars().any(char::is_control))
            || self.scope.file_id.is_empty()
            || self.scope.file_id.len() > 128
            || !self.scope.path.starts_with('/')
            || self.scope.path.contains('\0')
            || (self.scope.path != "/"
                && self.scope.path[1..]
                    .split('/')
                    .any(|p| matches!(p, "" | "." | "..")))
            || !self.mount.is_absolute()
            || self
                .mount
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(io::Error::other(
                "invalid profile identity, address, scope or mount",
            ));
        }
        sproto::trust::parse_trusted_pem(&self.trusted_ca_pem).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid extra trust certificates",
            )
        })?;
        if self.writable_source.as_deref().is_some_and(|s| !matches!(s,"user"|"legacy")) {
            return Err(io::Error::other("invalid local permission policy source"));
        }
        // Reject invalid regular expressions at the profile boundary so a typo
        // is reported with its pattern and compiler error instead of surfacing
        // as an undefined initialization failure.
        self.exclude_rules()?;
        if self.effective_local_policy() == drive_core::write_permissions::LocalPolicy::FollowRemote && !cfg!(feature = "native-research") {
            return Err(io::Error::other(
                "writable native protocol release gate is closed in this build",
            ));
        }
        Ok(())
    }
    fn login(&self, password: String, trusted_ca_pem: Vec<String>) -> Login {
        Login {
            host: self.host.clone(),
            tls_name: self.tls_name.clone(),
            trusted_ca_pem,
            username: self.username.clone(),
            password,
            device_id: self.device_id.clone(),
            scope: self.scope.clone(),
        }
    }
}

/// Do not follow a state-root or mount symlink, mount over existing contents,
/// or allow the mounted tree to cover its own durable database/content files.
pub fn prepare_paths(profile: &Profile, data_base: &Path) -> io::Result<PathBuf> {
    profile.validate()?;
    if unsafe { libc::geteuid() } == 0 {
        return Err(io::Error::other("run the client as an ordinary user"));
    }
    if !data_base.is_absolute() {
        return Err(io::Error::other("XDG data directory must be absolute"));
    }
    let state = data_base.join("drive-native").join(&profile.task_id);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)?;
    let canonical = state.canonicalize()?;
    if canonical != state {
        return Err(io::Error::other(
            "state path must not contain symlink components",
        ));
    }
    let meta = state.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "state directory must be owned and private (0700)",
        ));
    }
    if !profile.mount.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&profile.mount)?;
    }
    let mount = profile.mount.canonicalize()?;
    if mount != profile.mount
        || mount.starts_with(&state)
        || state.starts_with(&mount)
        || mount.metadata()?.uid() != unsafe { libc::geteuid() }
        || fs::read_dir(&mount)?.next().is_some()
    {
        return Err(io::Error::other(
            "mount must be an owned empty canonical directory, separate from state",
        ));
    }
    Ok(state)
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Locked,
    Connecting,
    Online,
    Offline,
    Paused,
    NeedsAttention,
    Stopping,
}
#[derive(Debug, Serialize)]
pub struct RecoveryRequest {
    pub schema: u8,
    pub accepted: bool,
    pub paused_preserved: bool,
    pub message_code: &'static str,
}
/// Issue #61: origin of the current pause, reported additively as
/// `GetOverview.paused_by`. `None` covers a normally running session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseOrigin {
    None,
    /// The user paused in this session.
    User,
    /// A fresh `startup-pause-v1.json` handover intent paused the new owner.
    StartupIntent,
    /// A persisted pause from a previous process lifetime was auto-resumed at
    /// startup; reported for the rest of this session as the last pause event.
    PersistedAutoResumed,
}

impl PauseOrigin {
    pub(crate) fn as_str(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::User => Some("user"),
            Self::StartupIntent => Some("startup_intent"),
            Self::PersistedAutoResumed => Some("persisted_flag_auto_resumed"),
        }
    }
}

pub struct Control {
    pub state: ConnectionState,
    pub error: Option<&'static str>,
    pub revision: u64,
    generation: u64,
    pub(crate) paused: bool,
    /// Issue #61: why `paused` is set (or why the last startup pause was
    /// auto-resumed). Never persisted; a process lifetime concept only.
    pub(crate) pause_origin: PauseOrigin,
    attention: bool,
    password: Option<String>,
    active: Option<Arc<Rpc>>,
    trust: crate::trust::TrustSettings,
    trust_pending_durability: bool,
}
/// Memory-only snapshot of one background release job. It lives only for the
/// lifetime of the service process: a restart has no job to resume or report.
pub(crate) struct ReleaseJob {
    pub(crate) id: String,
    pub(crate) total: usize,
    pub(crate) done: usize,
    pub(crate) released_count: usize,
    pub(crate) skipped_count: usize,
    pub(crate) protected_count: usize,
    pub(crate) released: Vec<String>,
    pub(crate) skipped: Vec<String>,
    pub(crate) protected: Vec<String>,
    pub(crate) reclaimed_bytes: u64,
    pub(crate) finished: bool,
    pub(crate) cancelled: bool,
    pub(crate) error: Option<String>,
}
pub(crate) struct ReleaseState {
    pub(crate) seq: u64,
    pub(crate) job: Option<ReleaseJob>,
    /// Cancellation flag of the running job; cloning it out keeps the worker
    /// independent of the state lock while it reclaims files.
    pub(crate) cancel: Option<Arc<AtomicBool>>,
}
/// One reusable `GetCacheSettings` usage snapshot.
///
/// `cache_usage` scans committed rows (`shared_blobs` still has to walk the
/// dirty-blob side of `nodes`) and the file trees. The DB half only changes when
/// the committed Store generation changes, so a poll inside one generation
/// reuses the previous accounting instead of repeating the scan. Conditions that
/// make the snapshot invalid are part of the key: the open-handle count (a
/// protected/reclaimable split input) and the active-download set. Policy edits
/// live in `metadata` outside the generation, so [`Service::cache_policy_changed`]
/// clears the memo explicitly.
pub(crate) struct CacheUsageMemoEntry {
    pub(crate) key: drive_core::shared_store::CommitState,
    pub(crate) active: Vec<String>,
    pub(crate) open_handles: usize,
    pub(crate) at: std::time::Instant,
    pub(crate) usage: drive_core::cache_policy::CacheUsage,
}
/// Usage snapshots stay valid this long inside one committed generation. The
/// bound covers the file-tree and wall-clock inputs (recent-download protection,
/// draft orphan age) that are not part of the Store generation.
pub(crate) const CACHE_USAGE_MEMO_TTL: std::time::Duration =
    std::time::Duration::from_millis(1500);

/// Issue #67 R1: bounded idle pool of private read-only SQLite connections.
///
/// Every desktop poll used to open a fresh read-only connection. On a 294k
/// store that open dominated 16-way `GetStates` concurrency (each open read the
/// WAL/schema pages and contended with the others) even though the warm
/// projection render is O(#paths). A [`ReadOnlyHandle`] borrows one connection
/// and returns it on drop, so sequential polls pay the open once and a
/// concurrent burst only fills the idle capacity.
const READ_ONLY_POOL_CAPACITY: usize = 8;
/// Slice a cold-batch joiner sleeps between gate re-checks. Short slices keep
/// the wait interruptible; a joiner that sees no response keeps waiting for the
/// *leader* rather than starting a competing O(#nodes) read.
const COLD_STATES_JOIN_SLICE: std::time::Duration = std::time::Duration::from_secs(2);
/// Hard upper bound on joining. Only a leader that is wedged past this (long
/// writer hold, stuck transport) makes a joiner fall back to its own read, so
/// the normal path always keeps one computation per overlapping key.
const COLD_STATES_JOIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) struct ReadOnlyPool {
    shared: Arc<drive_core::SharedStore>,
    idle: Mutex<Vec<Store>>,
    #[cfg(test)]
    opens: AtomicUsize,
    #[cfg(test)]
    open_ns: AtomicU64,
}
impl ReadOnlyPool {
    fn new(shared: Arc<drive_core::SharedStore>) -> Self {
        Self {
            shared,
            idle: Mutex::new(Vec::new()),
            #[cfg(test)]
            opens: AtomicUsize::new(0),
            #[cfg(test)]
            open_ns: AtomicU64::new(0),
        }
    }
    /// Borrow a reusable read-only handle, or open one when the pool is empty.
    /// Connections opened against a replaced Store root are discarded instead
    /// of serving the old database. `None` keeps the serialized fallback.
    fn handle(self: &Arc<Self>) -> Option<ReadOnlyHandle> {
        let root = self.shared.root();
        loop {
            let store = self
                .idle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop();
            let Some(store) = store else { break };
            if store.root() == root.as_path() {
                return Some(ReadOnlyHandle {
                    pool: self.clone(),
                    store: Some(store),
                });
            }
            // The Store behind this pool was replaced: never serve the old root.
            drop(store);
        }
        #[cfg(test)]
        let started = Instant::now();
        let store = self.shared.read_only().ok()?;
        #[cfg(test)]
        self.record_open(elapsed_ns(started));
        Some(ReadOnlyHandle {
            pool: self.clone(),
            store: Some(store),
        })
    }
    fn release(&self, store: Store) {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if idle.len() < READ_ONLY_POOL_CAPACITY {
            idle.push(store);
        }
    }
    #[cfg(test)]
    fn record_open(&self, ns: u64) {
        self.opens.fetch_add(1, Ordering::Relaxed);
        self.open_ns.fetch_add(ns, Ordering::Relaxed);
    }
    #[cfg(test)]
    fn open_stats(&self) -> (usize, u64) {
        (
            self.opens.load(Ordering::Relaxed),
            self.open_ns.load(Ordering::Relaxed),
        )
    }
    #[cfg(test)]
    fn reset_open_stats(&self) {
        self.opens.store(0, Ordering::Relaxed);
        self.open_ns.store(0, Ordering::Relaxed);
    }
}
/// One borrowed private read-only [`Store`]. It derefs to the underlying Store,
/// so callers use it exactly like the historical per-request handle, and
/// returns the connection to the idle pool on drop.
pub(crate) struct ReadOnlyHandle {
    pool: Arc<ReadOnlyPool>,
    store: Option<Store>,
}
impl ReadOnlyHandle {
    pub(crate) fn as_deref(&self) -> Option<&Store> {
        self.store.as_ref()
    }
}
impl std::ops::Deref for ReadOnlyHandle {
    type Target = Store;
    fn deref(&self) -> &Store {
        self.store.as_ref().expect("live read-only handle")
    }
}
impl std::ops::DerefMut for ReadOnlyHandle {
    fn deref_mut(&mut self) -> &mut Store {
        self.store.as_mut().expect("live read-only handle")
    }
}
impl Drop for ReadOnlyHandle {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            self.pool.release(store);
        }
    }
}
/// Issue #67 R2: identity of one cold (no committed projection) `GetStates`
/// batch. Paths and the active-download set are order-insensitive, and the
/// committed store state keeps a gate from ever bridging a commit.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ColdStatesKey {
    paths: Vec<String>,
    active: Vec<String>,
    commit: drive_core::shared_store::CommitState,
}
impl ColdStatesKey {
    pub(crate) fn new(
        paths: &[String],
        active: &std::collections::HashSet<String>,
        commit: drive_core::shared_store::CommitState,
    ) -> Self {
        let mut paths = paths.to_vec();
        paths.sort_unstable();
        let mut active: Vec<String> = active.iter().cloned().collect();
        active.sort_unstable();
        Self {
            paths,
            active,
            commit,
        }
    }
}
/// Leader outcome kept for joiners. `io::Error` is not `Clone`, so the kind and
/// message are stored and each joiner rebuilds an equivalent error.
type ColdStatesOutcome = std::result::Result<String, (std::io::ErrorKind, String)>;
struct ColdStatesEntry {
    key: ColdStatesKey,
    outcome: Option<ColdStatesOutcome>,
    followers: usize,
}
fn rebuild_cold_states_outcome(outcome: &ColdStatesOutcome) -> std::io::Result<String> {
    match outcome {
        Ok(body) => Ok(body.clone()),
        Err((kind, message)) => Err(std::io::Error::new(*kind, message.clone())),
    }
}
/// RAII registration of the in-flight cold batch: a panicking leader clears its
/// gate instead of wedging every later waiter.
struct ColdStatesLeader<'a> {
    service: &'a Service,
    key: ColdStatesKey,
    published: bool,
}
impl ColdStatesLeader<'_> {
    fn finish(mut self, result: &std::io::Result<String>) {
        self.published = true;
        let mut gate = self
            .service
            .cold_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut clear = false;
        if let Some(entry) = gate.as_mut() {
            if entry.key == self.key {
                entry.outcome = Some(match result {
                    Ok(body) => Ok(body.clone()),
                    Err(error) => Err((error.kind(), error.to_string())),
                });
                // The last waiting caller clears the gate after copying it, so
                // nothing is cached once the overlap ends.
                clear = entry.followers == 0;
            }
        }
        if clear {
            *gate = None;
        }
        self.service.cold_states_changed.notify_all();
    }
}
impl Drop for ColdStatesLeader<'_> {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let mut gate = self
            .service
            .cold_states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gate
            .as_ref()
            .is_some_and(|entry| entry.key == self.key && entry.outcome.is_none())
        {
            *gate = None;
        }
        self.service.cold_states_changed.notify_all();
    }
}
/// Nanosecond resolution for the test-only read-path breakdown.
#[cfg(test)]
fn elapsed_ns(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

pub struct Service {
    pub profile: Profile,
    pub bridge: Arc<Bridge>,
    /// Committed desktop status projection published off the global lock.
    status_cache: std::sync::OnceLock<Arc<crate::status_cache::StatusCache>>,
    /// Expensive overview counters keyed by the committed Store generation;
    /// only read and written off the Store lock (issue #21).
    overview_cache: Mutex<Option<crate::desktop::OverviewDerived>>,
    /// Issue #67 W1: one committed-projection render reused by warm desktop
    /// status batches. Guarded and single-flight: a miss builds the render once
    /// while concurrent batches wait for it.
    desktop_entries: Mutex<Option<crate::desktop::CachedProjectionEntries>>,
    /// Warm render cache switch (`DN_DESKTOP_ENTRIES_CACHE=0` disables it for
    /// A/B diagnosis; the cache-on/off equivalence tests use the same seam).
    desktop_entries_enabled: AtomicBool,
    /// Issue #67 W4b: the last `GetCacheSettings` usage accounting, reused for
    /// polls inside one committed Store generation (see [`CacheUsageMemoEntry`]).
    cache_usage_memo: Mutex<Option<CacheUsageMemoEntry>>,
    pub control: Mutex<Control>,
    changed: Condvar,
    pub stop: AtomicBool,
    /// Single-slot background release job polled through the desktop bus.
    pub(crate) release: Mutex<ReleaseState>,
    /// Test-only spacing between released files, so progress and cancel can be
    /// observed without racing a job that finishes instantly.
    #[cfg(test)]
    pub(crate) release_step_delay: AtomicU64,
    /// Set by `cache_policy_changed()` so a policy edit runs a trim even when
    /// it did not change `local_revision` (the cache limit lives in metadata).
    cache_policy_dirty: AtomicBool,
    /// Test-only observation of how many trim passes ran.
    #[cfg(test)]
    cache_trim_runs: AtomicUsize,
    /// Issue #67 R1: bounded idle pool of private read-only connections.
    read_only_pool: Arc<ReadOnlyPool>,
    /// Issue #67 R2: the in-flight cold (no projection) `GetStates` batch.
    /// Overlapping identical batches join it and reuse its JSON; it is cleared
    /// as soon as the overlap ends, so nothing is cached across requests.
    cold_states: Mutex<Option<ColdStatesEntry>>,
    cold_states_changed: Condvar,
    /// Issue #67 R2 test hooks: count the actual cold authoritative
    /// computations, slow one down so overlapping batches are deterministic,
    /// and inject one leader failure to test propagation/recovery.
    #[cfg(test)]
    cold_states_computations: AtomicUsize,
    #[cfg(test)]
    cold_states_joins: AtomicUsize,
    /// Joiners that fell back to their own read after the leader missed the
    /// hard deadline (must stay zero for a merely slow leader).
    #[cfg(test)]
    cold_states_abandoned: AtomicUsize,
    #[cfg(test)]
    cold_states_delay_ms: AtomicU64,
    #[cfg(test)]
    cold_states_fail_next: AtomicBool,
    pub mounted: AtomicBool,
    /// Issue #61: structured startup pause decision, exposed additively in
    /// `GetOverview.startup_pause`. `None` for a store that could not be read.
    startup_pause: Mutex<Option<drive_core::task_control::StartupPauseRecovery>>,
    pub shutdown_diagnostics: crate::shutdown::Diagnostics,
    // Keep the matching worker inode alive across atomic package replacement.
    worker_image: Option<fs::File>,
    pub(crate) diagnostics: crate::connection_diagnostics::Recorder,
}
pub struct Tasks {
    supervisor: std::thread::JoinHandle<()>,
    uploads: std::thread::JoinHandle<()>,
    cache: std::thread::JoinHandle<()>,
    status: std::thread::JoinHandle<()>,
}
impl Tasks {
    pub fn join(self) {
        let _ = self.supervisor.join();
        let _ = self.uploads.join();
        let _ = self.cache.join();
        let _ = self.status.join();
    }
}
/// How often the cache worker wakes when nothing notifies it.
const CACHE_LOOP_INTERVAL: Duration = Duration::from_secs(15);
/// Minimum spacing between trim passes that are only triggered by a new local
/// revision. Every write bumps the revision, so trimming per revision would
/// re-run `cache_candidates()` after each operation; the policy/limit changes
/// and over-limit pressure paths bypass this debounce.
const CACHE_TRIM_MIN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct CacheLoopState {
    last_revision: Option<u64>,
    last_limit: Option<u64>,
    last_trim: Option<Instant>,
    pressure: bool,
}

enum CacheTick {
    Skipped,
    Ran(Option<&'static str>),
}

impl Service {
    pub fn new(profile: Profile, store: Store, worker: PathBuf) -> io::Result<Arc<Self>> {
        Self::new_with_trust_sync(
            profile,
            store,
            worker,
            crate::trust::TrustSettings::confirm_durable,
        )
    }
    fn new_with_trust_sync(
        profile: Profile,
        mut store: Store,
        worker: PathBuf,
        sync: impl Fn(&Path) -> io::Result<()>,
    ) -> io::Result<Arc<Self>> {
        profile.validate()?;
        // Issue #61: a pause is a session control, not a durable preference.
        // Consume a fresh one-shot handover intent exactly once; otherwise
        // auto-resume a pause persisted by a previous process lifetime (stop,
        // crash, kill -9) and report the decision. An explicit pause issued
        // later in this session is never touched here.
        let startup_pause = store
            .reconcile_startup_pause(&profile.task_id)
            .map_err(io::Error::other)?;
        let paused = startup_pause.paused;
        let pause_origin = if paused && startup_pause.maintenance_intent {
            PauseOrigin::StartupIntent
        } else if startup_pause.auto_resumed {
            PauseOrigin::PersistedAutoResumed
        } else {
            PauseOrigin::None
        };
        let trust = crate::trust::TrustSettings::read(
            store.storage_directory(),
            &profile.task_id,
            &profile.trusted_ca_pem,
        )?;
        let worker_image = fs::File::open(&worker).ok();
        drive_core::write_permissions::initialize_policy(&store, &profile.scope.file_id,
            profile.effective_local_policy(), profile.writable_source.as_deref().unwrap_or("legacy"))
            .map_err(io::Error::other)?;
        let trust_pending_durability = sync(store.storage_directory()).is_err();
        let diagnostics = crate::connection_diagnostics::Recorder::open(store.storage_directory());
        let bridge = Arc::new(Bridge::offline(Arc::new(drive_core::SharedStore::new(
            store,
        )))?);
        bridge.enable_initialization_owner(&profile.task_id)?;
        // Issue #58: catch-up/attempt supervision deadlines (env-overridable,
        // production defaults) are shared with the event-loop tracker.
        bridge.configure_initialization_limits(crate::initialization::Limits::from_env());
        // Issue #50: compile the exclusion rules once and share the state with
        // both the initialization owner (import pruning) and the mount (read
        // path filtering). Empty rules never build or consult an index.
        // Issue #56B: the profile-selected mode decides whether a match is
        // hidden (#50) or kept local-only (visible, never synced; the default).
        let exclusion = Arc::new(drive_core::exclude::ExclusionState::with_mode(
            profile.exclude_rules()?,
            profile.exclude_mode,
        ));
        bridge.set_exclusion_state(exclusion);
        let read_only_pool = Arc::new(ReadOnlyPool::new(bridge.store.clone()));
        Ok(Arc::new(Self {
            profile,
            bridge,
            status_cache: std::sync::OnceLock::new(),
            overview_cache: Mutex::new(None),
            desktop_entries: Mutex::new(None),
            cache_usage_memo: Mutex::new(None),
            desktop_entries_enabled: AtomicBool::new(
                !std::env::var("DN_DESKTOP_ENTRIES_CACHE").is_ok_and(|value| value == "0"),
            ),
            control: Mutex::new(Control {
                state: if paused {
                    ConnectionState::Paused
                } else if trust_pending_durability {
                    ConnectionState::NeedsAttention
                } else {
                    ConnectionState::Locked
                },
                error: trust_pending_durability.then_some("trust_settings_not_durable"),
                revision: 0,
                generation: 0,
                paused,
                pause_origin,
                attention: trust_pending_durability,
                password: None,
                active: None,
                trust,
                trust_pending_durability,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
            release: Mutex::new(ReleaseState {
                seq: 0,
                job: None,
                cancel: None,
            }),
            #[cfg(test)]
            release_step_delay: AtomicU64::new(0),
            cache_policy_dirty: AtomicBool::new(false),
            #[cfg(test)]
            cache_trim_runs: AtomicUsize::new(0),
            read_only_pool,
            cold_states: Mutex::new(None),
            cold_states_changed: Condvar::new(),
            #[cfg(test)]
            cold_states_computations: AtomicUsize::new(0),
            #[cfg(test)]
            cold_states_joins: AtomicUsize::new(0),
            #[cfg(test)]
            cold_states_abandoned: AtomicUsize::new(0),
            #[cfg(test)]
            cold_states_delay_ms: AtomicU64::new(0),
            #[cfg(test)]
            cold_states_fail_next: AtomicBool::new(false),
            mounted: AtomicBool::new(false),
            shutdown_diagnostics: crate::shutdown::Diagnostics::default(),
            worker_image,
            startup_pause: Mutex::new(Some(startup_pause)),
            diagnostics,
        }))
    }
    fn worker_executable(&self) -> io::Result<PathBuf> {
        use std::os::fd::AsRawFd;
        self.worker_image
            .as_ref()
            .map(|image| PathBuf::from(format!("/proc/self/fd/{}", image.as_raw_fd())))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "matching worker image unavailable; restart after repairing installation",
                )
            })
    }
    fn configure_transfers(
        rpc: &Arc<Rpc>,
        limits: drive_core::transfer_policy::TransferLimits,
    ) -> io::Result<()> {
        let reply = rpc.call(
            crate::wire::Command::ConfigureTransfers(limits),
            Duration::from_secs(2),
        )?;
        match reply.body {
            crate::wire::Response::TransfersConfigured(applied) if applied == limits => Ok(()),
            _ => Err(io::Error::other("transfer policy was not acknowledged")),
        }
    }
    pub fn set_transfer_limits(
        &self,
        expected: &str,
        limits: drive_core::transfer_policy::TransferLimits,
    ) -> io::Result<()> {
        limits.validate().map_err(io::Error::other)?;
        let mut c = self.control.lock().unwrap();
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("mount is stopping"));
        }
        let mut store = self.bridge.store.lock().unwrap();
        if store
            .transfer_limits()
            .map_err(io::Error::other)?
            .fingerprint()
            != expected
        {
            return Err(io::Error::other("transfer settings changed"));
        }
        store
            .set_transfer_limits(limits)
            .map_err(io::Error::other)?;
        drop(store);
        if c.state == ConnectionState::Online {
            let result = c
                .active
                .as_ref()
                .ok_or_else(|| io::Error::other("worker absent"))
                .and_then(|rpc| Self::configure_transfers(rpc, limits));
            if result.is_err() {
                c.state = ConnectionState::Offline;
                c.error = Some("network_unavailable");
                self.interrupt(&mut c);
                return Err(io::Error::other(
                    "settings saved; worker application pending reconnection",
                ));
            }
        } else if matches!(
            c.state,
            ConnectionState::Connecting | ConnectionState::Offline
        ) {
            // No online transfer is interrupted; the next authenticated worker
            // must receive the latest persisted settings before becoming active.
            self.interrupt(&mut c);
        }
        c.revision += 1;
        self.changed.notify_all();
        Ok(())
    }
    pub fn trust_settings(&self) -> crate::trust::TrustSettings {
        self.control.lock().unwrap().trust.clone()
    }
    pub fn set_trust_settings(
        &self,
        expected: &str,
        settings: crate::trust::TrustSettings,
    ) -> io::Result<()> {
        self.set_trust_settings_with(expected, settings, |settings, directory| {
            settings.publish(directory)
        })
    }
    fn set_trust_settings_with(
        &self,
        expected: &str,
        settings: crate::trust::TrustSettings,
        publish: impl FnOnce(
            &crate::trust::TrustSettings,
            &Path,
        ) -> io::Result<crate::trust::Publication>,
    ) -> io::Result<()> {
        settings.validate(&self.profile.task_id)?;
        let mut c = self.control.lock().unwrap();
        if self.stop.load(Ordering::Acquire) || c.trust.fingerprint() != expected {
            return Err(io::Error::other(
                "trust settings changed or service stopping",
            ));
        }
        let store = self.bridge.store.lock().unwrap();
        let publication = publish(&settings, store.storage_directory())?;
        drop(store);
        c.trust = settings;
        c.trust_pending_durability = publication == crate::trust::Publication::VisibleNotDurable;
        if c.trust_pending_durability {
            c.attention = true;
            c.error = Some("trust_settings_not_durable");
            c.state = if c.paused {
                ConnectionState::Paused
            } else {
                ConnectionState::NeedsAttention
            };
            self.interrupt(&mut c);
            return Err(io::Error::other(
                "trust settings visible but durability unconfirmed; reload and save again",
            ));
        }
        c.attention = false;
        c.error = None;
        c.state = if c.paused {
            ConnectionState::Paused
        } else if c.password.is_some() {
            ConnectionState::Connecting
        } else {
            ConnectionState::Locked
        };
        self.interrupt(&mut c);
        Ok(())
    }
    pub fn start(self: &Arc<Self>) -> Tasks {
        let a = self.clone();
        let b = self.clone();
        let c = self.clone();
        let (status_cache, status_task) = crate::status_cache::StatusCache::start(self.clone());
        let _ = self.status_cache.set(status_cache);
        Tasks {
            supervisor: std::thread::spawn(move || a.supervise()),
            uploads: std::thread::spawn(move || b.bridge.upload_loop(&b.stop)),
            cache: std::thread::spawn(move || c.cache_loop()),
            status: status_task,
        }
    }
    /// Issue #67 R1: borrow one private read-only connection. The handle returns
    /// it to the idle pool on drop; the call takes no global lock.
    pub(crate) fn read_only_handle(&self) -> Option<ReadOnlyHandle> {
        self.read_only_pool.handle()
    }
    #[cfg(test)]
    pub(crate) fn read_only_open_stats(&self) -> (usize, u64) {
        self.read_only_pool.open_stats()
    }
    #[cfg(test)]
    pub(crate) fn reset_read_only_open_stats(&self) {
        self.read_only_pool.reset_open_stats();
    }
    #[cfg(test)]
    pub(crate) fn count_cold_states_computation(&self) {
        self.cold_states_computations.fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(test)]
    pub(crate) fn cold_states_computations(&self) -> usize {
        self.cold_states_computations.load(Ordering::Relaxed)
    }
    #[cfg(test)]
    pub(crate) fn cold_states_joins(&self) -> usize {
        self.cold_states_joins.load(Ordering::Relaxed)
    }
    #[cfg(test)]
    pub(crate) fn cold_states_abandoned(&self) -> usize {
        self.cold_states_abandoned.load(Ordering::Relaxed)
    }
    #[cfg(test)]
    pub(crate) fn reset_cold_states_stats(&self) {
        self.cold_states_computations.store(0, Ordering::Relaxed);
        self.cold_states_joins.store(0, Ordering::Relaxed);
        self.cold_states_abandoned.store(0, Ordering::Relaxed);
    }
    #[cfg(test)]
    pub(crate) fn set_cold_states_delay_ms(&self, ms: u64) {
        self.cold_states_delay_ms.store(ms, Ordering::Relaxed);
    }
    #[cfg(test)]
    pub(crate) fn cold_states_test_delay(&self) {
        let ms = self.cold_states_delay_ms.load(Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
    #[cfg(test)]
    pub(crate) fn set_cold_states_fail_next(&self, fail: bool) {
        self.cold_states_fail_next.store(fail, Ordering::Release);
    }
    #[cfg(test)]
    pub(crate) fn take_cold_states_test_failure(&self) -> bool {
        self.cold_states_fail_next.swap(false, Ordering::AcqRel)
    }
    /// Issue #67 R2: run one cold authoritative `GetStates` computation, or
    /// join the identical batch already in flight.
    ///
    /// This is request coalescing only: the leader publishes its response to the
    /// callers that are already waiting, the last of them clears the gate, and a
    /// different key or a later request always computes again. A panicking
    /// leader clears the gate through [`ColdStatesLeader`]'s drop guard.
    pub(crate) fn join_cold_states<F>(&self, key: ColdStatesKey, work: F) -> std::io::Result<String>
    where
        F: FnOnce() -> std::io::Result<String>,
    {
        let mut waited = false;
        let joined_at = Instant::now();
        let mut leader = false;
        {
            let mut gate = self
                .cold_states
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                // Publish the in-flight key before releasing the lock, so a
                // caller that finds "no gate" can only become the single leader.
                // The earlier two-phase check (wait loop, then publish attempt)
                // let two simultaneous first callers both run the authoritative
                // read when the publication race was lost.
                if gate.is_none() {
                    *gate = Some(ColdStatesEntry {
                        key: key.clone(),
                        outcome: None,
                        followers: 0,
                    });
                    leader = true;
                    break;
                }
                if gate.as_ref().is_some_and(|entry| entry.key != key) {
                    // A different batch owns the gate: never wait for it.
                    break;
                }
                let ready = {
                    let entry = gate.as_mut().unwrap();
                    if let Some(outcome) = &entry.outcome {
                        Some(rebuild_cold_states_outcome(outcome))
                    } else {
                        if !waited {
                            waited = true;
                            entry.followers += 1;
                        }
                        None
                    }
                };
                if let Some(result) = ready {
                    if waited {
                        let entry = gate.as_mut().unwrap();
                        entry.followers = entry.followers.saturating_sub(1);
                        if entry.followers == 0 {
                            *gate = None;
                        }
                        self.cold_states_changed.notify_all();
                    }
                    #[cfg(test)]
                    self.cold_states_joins.fetch_add(1, Ordering::Relaxed);
                    return result;
                }
                let (next, timeout) = self
                    .cold_states_changed
                    .wait_timeout(gate, COLD_STATES_JOIN_SLICE)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                gate = next;
                // Re-check the gate after every slice: a timeout is not a
                // reason to start a competing O(#nodes) read. Only a leader
                // wedged past the hard deadline lets this caller fall back.
                if timeout.timed_out() && joined_at.elapsed() >= COLD_STATES_JOIN_DEADLINE {
                    if waited {
                        waited = false;
                        if let Some(entry) = gate.as_mut() {
                            entry.followers = entry.followers.saturating_sub(1);
                            if entry.followers == 0 && entry.outcome.is_some() {
                                *gate = None;
                            }
                        }
                        self.cold_states_changed.notify_all();
                    }
                    #[cfg(test)]
                    self.cold_states_abandoned.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
        if leader {
            #[cfg(test)]
            self.cold_states_test_delay();
            #[cfg(test)]
            if self.take_cold_states_test_failure() {
                let failure = Err(std::io::Error::other("injected cold-states failure"));
                ColdStatesLeader {
                    service: self,
                    key,
                    published: false,
                }
                .finish(&failure);
                return failure;
            }
            let result = work();
            #[cfg(test)]
            self.count_cold_states_computation();
            ColdStatesLeader {
                service: self,
                key,
                published: false,
            }
            .finish(&result);
            result
        } else {
            #[cfg(test)]
            self.count_cold_states_computation();
            work()
        }
    }
    /// Latest committed desktop status projection, if the cache is ready.
    ///
    /// Callers must treat `None` as "use the authoritative SQLite path"; the
    /// projection is only published after a complete committed read.
    pub(crate) fn status_projection(
        &self,
    ) -> Option<Arc<crate::status_cache::StatusProjection>> {
        self.status_cache.get().and_then(|cache| cache.snapshot())
    }
    /// Derived overview counters captured for one committed Store generation.
    pub(crate) fn overview_derived(
        &self,
        key: drive_core::shared_store::CommitState,
    ) -> Option<crate::desktop::OverviewDerived> {
        let guard = self
            .overview_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.as_ref().filter(|derived| derived.key == key).cloned()
    }
    /// Publish derived counters for a generation this projection just read.
    pub(crate) fn cache_overview_derived(&self, derived: crate::desktop::OverviewDerived) {
        *self
            .overview_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(derived);
    }
    /// Issue #67 W4b: reusable `GetCacheSettings` usage accounting for one
    /// committed generation. Returns `None` when the memo is absent, was taken
    /// under a different generation/active set/handle count, or is older than
    /// [`CACHE_USAGE_MEMO_TTL`].
    pub(crate) fn cached_cache_usage(
        &self,
        key: drive_core::shared_store::CommitState,
        active: &[String],
        open_handles: usize,
    ) -> Option<drive_core::cache_policy::CacheUsage> {
        let memo = self
            .cache_usage_memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = memo.as_ref()?;
        (entry.key == key
            && entry.active == active
            && entry.open_handles == open_handles
            && entry.at.elapsed() < CACHE_USAGE_MEMO_TTL)
            .then(|| entry.usage.clone())
    }
    /// Publish a usage snapshot for later polls in the same generation.
    pub(crate) fn remember_cache_usage(
        &self,
        key: drive_core::shared_store::CommitState,
        active: Vec<String>,
        open_handles: usize,
        usage: drive_core::cache_policy::CacheUsage,
    ) {
        *self
            .cache_usage_memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CacheUsageMemoEntry {
            key,
            active,
            open_handles,
            at: std::time::Instant::now(),
            usage,
        });
    }
    /// Drop the usage memo (policy edits change usage outside the generation).
    fn clear_cache_usage_memo(&self) {
        *self
            .cache_usage_memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
    /// Issue #67 W1: the warm committed-projection render cache. Only the
    /// off-lock desktop projection path reads or writes it.
    pub(crate) fn desktop_entries_cache(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<crate::desktop::CachedProjectionEntries>> {
        self.desktop_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Issue #67 W1: whether warm desktop batches may reuse a committed render.
    pub(crate) fn desktop_entries_cache_enabled(&self) -> bool {
        self.desktop_entries_enabled.load(Ordering::Acquire)
    }
    /// Test seam: force the committed-render cache on or off so a batch can be
    /// compared field by field against the historical render.
    #[cfg(test)]
    pub(crate) fn set_desktop_entries_cache_enabled(&self, enabled: bool) {
        self.desktop_entries_enabled.store(enabled, Ordering::Release);
    }
    pub fn cache_policy_changed(&self) {
        // The limit lives in `metadata`, outside the status journal, so a policy
        // edit does not move the committed generation: invalidate explicitly.
        self.clear_cache_usage_memo();
        self.cache_policy_dirty.store(true, Ordering::Release);
        self.control.lock().unwrap().revision += 1;
        self.changed.notify_all();
    }
    /// Slow down each released file so tests can observe a running job.
    #[cfg(test)]
    pub(crate) fn set_release_step_delay(&self, ms: u64) {
        self.release_step_delay.store(ms, Ordering::Release);
    }
    /// Issue #61: structured startup pause decision for this process. Exposed
    /// additively as `GetOverview.startup_pause`; `None` only if this service
    /// was built without a readable store decision (tests/legacy fixtures).
    pub fn startup_pause_recovery(&self) -> Option<drive_core::task_control::StartupPauseRecovery> {
        self.startup_pause.lock().unwrap().clone()
    }

    fn cache_loop(&self) {
        self.cache_loop_with(CACHE_LOOP_INTERVAL);
    }
    fn cache_loop_with(&self, interval: Duration) {
        let mut state = CacheLoopState::default();
        loop {
            let control = self.control.lock().unwrap();
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let control = self.changed.wait_timeout(control, interval).unwrap().0;
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let online = control.state == ConnectionState::Online;
            drop(control);
            if !online {
                continue;
            }
            let outcome = self.cache_tick(&mut state);
            let error = match outcome {
                CacheTick::Skipped => continue,
                CacheTick::Ran(error) => error.map(str::to_owned),
            };
            let changed = {
                let mut current = self.bridge.cache_error.lock().unwrap();
                let changed = *current != error;
                *current = error;
                changed
            };
            if changed {
                self.control.lock().unwrap().revision += 1;
            }
        }
    }
    /// One cache decision. Trimming is skipped unless the policy changed, the
    /// limit changed, the cache is over target, or a new local revision arrived
    /// outside the debounce window. `cache_policy_changed()` must take effect
    /// immediately, so it is never debounced.
    fn cache_tick(&self, state: &mut CacheLoopState) -> CacheTick {
        let policy_dirty = self.cache_policy_dirty.swap(false, Ordering::AcqRel);
        let now = Instant::now();
        let (policy, revision) = {
            let st = self.bridge.store.lock().unwrap();
            (st.cache_limit(), st.local_revision())
        };
        let limit = match policy {
            Ok(0) => {
                state.last_revision = None;
                state.last_limit = Some(0);
                state.pressure = false;
                return CacheTick::Skipped;
            }
            Ok(limit) => limit,
            Err(_) => {
                state.last_limit = None;
                return CacheTick::Ran(Some("cache_maintenance_failed"));
            }
        };
        let limit_changed = state.last_limit != Some(limit);
        let revision_changed = state.last_revision != Some(revision);
        let debounced = state
            .last_trim
            .is_some_and(|last| now.duration_since(last) < CACHE_TRIM_MIN_INTERVAL);
        if !policy_dirty && !limit_changed && !state.pressure && !(revision_changed && !debounced) {
            return CacheTick::Skipped;
        }
        #[cfg(test)]
        self.cache_trim_runs.fetch_add(1, Ordering::Relaxed);
        match self.bridge.maintain_cache() {
            Ok(result) => {
                state.last_revision = Some(result.revision);
                state.last_limit = Some(limit);
                // A full-sync cache can intentionally exceed its normal limit.
                // Finish the current GC round, then wait for a new revision or
                // policy edit instead of rescanning protected bodies every tick.
                state.pressure = result.usage.over_target_bytes > 0
                    && (self.bridge.cache_maintenance_pending()
                        || !matches!(
                            self.bridge.store.lock().unwrap().sync_mode(),
                            Ok(drive_core::task_control::SyncMode::Full)
                        ));
                state.last_trim = Some(now);
                CacheTick::Ran(None)
            }
            Err(_) => CacheTick::Ran(Some("cache_maintenance_failed")),
        }
    }
    fn interrupt(&self, c: &mut Control) {
        c.generation += 1;
        c.revision += 1;
        if let Some(rpc) = &c.active {
            rpc.close();
        }
        self.bridge.disconnect();
        self.changed.notify_all();
    }
    pub fn unlock(&self, password: String) -> io::Result<()> {
        if password.is_empty() || password.len() > 16384 {
            return Err(io::Error::other("invalid credential length"));
        }
        let mut c = self.control.lock().unwrap();
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("mount is stopping"));
        }
        if c.trust_pending_durability {
            return Err(io::Error::other(
                "trust settings require a successful save before unlocking",
            ));
        }
        c.password = Some(password);
        c.attention = false;
        c.error = None;
        c.state = if c.paused {
            ConnectionState::Paused
        } else {
            ConnectionState::Connecting
        };
        self.interrupt(&mut c);
        Ok(())
    }
    pub fn pause(&self) -> io::Result<()> {
        let mut c = self.control.lock().unwrap();
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("mount is stopping"));
        }
        self.bridge
            .store
            .lock()
            .unwrap()
            .set_sync_paused(true)
            .map_err(io::Error::other)?;
        c.paused = true;
        c.pause_origin = PauseOrigin::User;
        c.state = ConnectionState::Paused;
        self.interrupt(&mut c);
        Ok(())
    }
    pub fn resume(&self) -> io::Result<()> {
        let mut c = self.control.lock().unwrap();
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::other("mount is stopping"));
        }
        self.bridge
            .store
            .lock()
            .unwrap()
            .set_sync_paused(false)
            .map_err(io::Error::other)?;
        c.paused = false;
        c.pause_origin = PauseOrigin::None;
        drive_core::write_permissions::reset_session(&self.bridge.store.lock().unwrap()).map_err(io::Error::other)?;
        // Authentication/certificate/recovery failures require a fresh explicit
        // unlock; pause/resume must not silently retry rejected credentials.
        c.state = if c.attention {
            ConnectionState::NeedsAttention
        } else if c.password.is_none() {
            ConnectionState::Locked
        } else {
            ConnectionState::Connecting
        };
        self.interrupt(&mut c);
        Ok(())
    }
    /// Explicit recovery request: preserve pause/trust/authentication gates and
    /// all durable intents. Online recovery wakes the usual reconciliation
    /// path; it never resets uncertain operations to pending. Independent
    /// pending writes may proceed normally after that read-only reconciliation.
    pub fn recheck_issues(&self) -> io::Result<RecoveryRequest> {
        let result = |code, accepted| RecoveryRequest {
            schema: 1,
            accepted,
            paused_preserved: true,
            message_code: code,
        };
        // Maintenance and durable pause may temporarily own Control while
        // waiting for Store. A recovery button must not queue behind that
        // work: report busy without changing any gate or persistent intent.
        let mut c = match self.control.try_lock() {
            Ok(control) => control,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(result("busy", false)),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                return Err(io::Error::other("local control state unavailable"));
            }
        };
        if self.stop.load(Ordering::Acquire) {
            return Ok(result("stopping", false));
        }
        if c.paused {
            return Ok(result("paused", false));
        }
        if c.trust_pending_durability
            || matches!(c.error, Some("certificate_or_configuration" | "worker_image_unavailable"))
        {
            return Ok(result("settings_required", false));
        }
        if c.password.is_none() || c.error == Some("authentication_or_protocol_rejected") {
            return Ok(result("login_required", false));
        }
        if c.attention && !matches!(c.error, Some("native_state_recovery_required" | "native_root_unavailable")) {
            return Ok(result("settings_required", false));
        }
        if matches!(c.state, ConnectionState::Online | ConnectionState::Connecting) && !c.attention {
            let fresh = self.bridge.request_issue_recheck();
            if fresh { c.revision += 1; }
            return Ok(result(if fresh { "queued" } else { "already_queued" }, true));
        }
        // Existing credentials only; supervisor performs authentication outside
        // this method. It resumes persisted candidates/cursors, not a forced
        // clear-cache or unconditional full re-index.
        c.attention = false;
        c.error = None;
        c.state = ConnectionState::Connecting;
        self.interrupt(&mut c);
        self.bridge.request_issue_recheck();
        Ok(result("reconnecting", true))
    }
    pub fn shutdown(&self) {
        self.shutdown_diagnostics
            .phase(crate::shutdown::Phase::Requested);
        let mut c = self.control.lock().unwrap();
        self.stop.store(true, Ordering::Release);
        c.password = None;
        c.state = ConnectionState::Stopping;
        self.interrupt(&mut c);
        self.bridge.signal_upload();
    }
    pub fn mount_if_ready(&self) -> io::Result<Option<fuser::BackgroundSession>> {
        if self.stop.load(Ordering::Acquire) {
            return Ok(None);
        }
        // A preview-only root is mountable before the committed namespace
        // exists (initialization preview). The exclusion index is built from the
        // committed `nodes` table, so it cannot be built in that phase; the
        // bridge rebuilds it after initialization commits or a recovery
        // snapshot installs.
        let mut committed_root = true;
        {
            let store = self.bridge.store.lock().unwrap();
            match store.node(&self.profile.scope.file_id) {
                Ok(_) => {}
                Err(e) if e.is_not_found() => {
                    match store.preview_mount_root(&self.profile.scope.file_id) {
                        Ok(Some(_)) => committed_root = false,
                        Ok(None) => return Ok(None),
                        Err(drive_core::Error::Io(e))
                            if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)) =>
                        {
                            return Ok(None);
                        }
                        Err(_) => {
                            return Err(io::Error::other(
                                "initialization preview root cannot be loaded",
                            ));
                        }
                    }
                }
                Err(_) => return Err(io::Error::other("cached root cannot be loaded")),
            }
        }
        // Issue #50 (phase 4): reconcile the committed namespace with the active
        // exclusion rules before the mount becomes visible, so the FUSE inode
        // map is backfilled from the reconciled namespace. Preview mounts have
        // no committed rows yet.
        if committed_root {
            self.reconcile_exclusion_before_mount()?;
        }
        // One hub owns the publication gate and invalidation delivery for both
        // the FUSE replies and the runtime's state-change notifications.
        let notify = drive_fs::NotifyHub::from_env();
        let mut fs = match drive_fs::CacheFilesystem::new(
            self.bridge.store.clone(),
            &self.profile.scope.file_id,
            unsafe { libc::getuid() },
            unsafe { libc::getgid() },
        ) {
            Ok(fs) => fs,
            // A candidate can be revoked between the readiness check and
            // constructor. Keep FSD alive to display/resolve the native error.
            Err(drive_core::Error::Io(e))
                if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(io::Error::other(e)),
        }
        .with_hydrator(self.bridge.clone())
        .with_notify_hub(notify.clone())
        .with_exclusion_state(self.bridge.exclusion_state());
        // `new` has now backfilled inodes. Index construction is local metadata
        // only; previews, budget exhaustion and any load error keep the SQL path.
        if drive_fs::namespace_index_enabled() {
            let timing = drive_fs::diagnostics::span(drive_fs::diagnostics::Stage::IndexBuildUs);
            let index = {
                let store = self.bridge.store.lock().unwrap();
                drive_core::namespace_index::NamespaceIndex::build(&store)
            };
            drop(timing);
            match index {
                Ok(index) => fs = fs.with_namespace_index(Arc::new(index)),
                Err(_) => {
                    drive_fs::diagnostics::count(drive_fs::diagnostics::Stage::IndexDegraded);
                    fs = fs.with_namespace_index(Arc::new(drive_core::namespace_index::NamespaceIndex::degraded()));
                }
            }
        }
        let writable = drive_core::write_permissions::mount_writable(
            &self.bridge.store.lock().unwrap(), &self.profile.scope.file_id).map_err(io::Error::other)?;
        if writable && !cfg!(feature="native-research"){return Err(io::Error::other("writable native protocol release gate is closed"));}
        if writable {
            fs = fs.with_writes_enabled();
        }
        // The exclusion index was built (and rebuilt after the phase-4 purge)
        // above, before the FUSE inode map was backfilled; later namespace swaps
        // rebuild it from the bridge.
        let session = fuser::spawn_mount2(
            fs,
            &self.profile.mount,
            &[
                if writable {
                    fuser::MountOption::RW
                } else {
                    fuser::MountOption::RO
                },
                fuser::MountOption::DefaultPermissions,
                fuser::MountOption::NoDev,
                fuser::MountOption::NoSuid,
                fuser::MountOption::FSName("drive-native".into()),
            ],
        )?;
        notify.install(session.notifier());
        self.bridge.set_notify_hub(notify);
        self.mounted.store(true, Ordering::Release);
        self.control.lock().unwrap().revision += 1;
        Ok(Some(session))
    }
    /// Reconcile the committed namespace with the task's exclusion rules before
    /// the mount becomes visible (issue #50 phase 4, fixed for #56).
    ///
    /// A previous mount may have purged paths that the current rules no longer
    /// match: restore those even while other rules stay active (the old code
    /// only restored when the whole rule list was empty, so a partial rule
    /// removal left them hidden until the list was cleared and the service
    /// restarted twice). The paths the current rules still match are then hidden
    /// (or stay hidden) and their local cache/scheduling state is dropped; this
    /// never queues a remote delete.
    pub(crate) fn reconcile_exclusion_before_mount(&self) -> io::Result<()> {
        let exclusion = self.bridge.exclusion_state();
        let root = self.profile.scope.file_id.as_str();
        {
            let store = self.bridge.store.lock().unwrap();
            refresh_exclusion_before_mount(&exclusion, &store, root, true)?;
        }
        // Issue #56: restore unmatched rows even when some rules remain active.
        self.bridge.restore_excluded_from_store()?;
        if exclusion.is_active() {
            if exclusion.hides() {
                self.bridge.purge_excluded_from_store()?;
                // The purge changed the committed namespace; rebuild before the
                // mount and the inode backfill observe it.
                let store = self.bridge.store.lock().unwrap();
                refresh_exclusion_before_mount(&exclusion, &store, root, true)?;
            } else {
                // Issue #56B local_only: a previous hidden-mode mount may have
                // purged rows the current rules still match; restore them all so
                // the local view stays usable, then drop only their sync work.
                {
                    let mut store = self.bridge.store.lock().unwrap();
                    store.restore_excluded_nodes().map_err(io::Error::other)?;
                }
                {
                    let store = self.bridge.store.lock().unwrap();
                    refresh_exclusion_before_mount(&exclusion, &store, root, true)?;
                }
                self.bridge.quiesce_local_only_from_store(root)?;
            }
        }
        Ok(())
    }
    fn supervise(&self) {
        use crate::connection_diagnostics::{ProcessState, Record, Stage};
        let mut delay = 1;
        // Issue #58: bounded attempt-stall rebuild accounting (rolling hour).
        let mut stalls = crate::attempt_watchdog::StallTracker::new();
        // Explicit unlock/resume/trust changes create a new generation and
        // refresh quarantined permissions. A transport reconnect in the same
        // generation resumes the cursor instead of re-enumerating every denied
        // subtree. Cursor/restore invalidation still invokes snapshot recovery.
        let mut permissions_generation = None;
        loop {
            let (generation, password, trusted_ca_pem) = {
                let mut c = self.control.lock().unwrap();
                while !self.stop.load(Ordering::Acquire)
                    && (c.paused || c.attention || c.password.is_none())
                {
                    c = self.changed.wait(c).unwrap();
                }
                if self.stop.load(Ordering::Acquire) {
                    break;
                }
                c.state = ConnectionState::Connecting;
                c.revision += 1;
                (
                    c.generation,
                    c.password.as_ref().unwrap().clone(),
                    c.trust.trusted_ca_pem.clone(),
                )
            };
            let mut worker = None;
            self.bridge.initialization.begin();
            let mut stage = Stage::StartWorker;
            let started = std::time::Instant::now();
            let result = (|| -> io::Result<()> {
                worker = Some(
                    WorkerProcess::start(&self.worker_executable()?).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "worker executable unavailable")
                    })?,
                );
                let worker = worker.as_ref().unwrap();
                {
                    let mut c = self.control.lock().unwrap();
                    if c.generation != generation {
                        return Ok(());
                    }
                    c.active = Some(worker.rpc.clone());
                }
                stage = Stage::Authenticate;
                self.bridge
                    .initialization
                    .phase(crate::initialization::Phase::Authenticating);
                let restore = Bridge::authenticate(
                    &worker.rpc,
                    self.profile.login(password, trusted_ca_pem),
                )?;
                self.bridge.initialization.activity();
                {
                    let c = self.control.lock().unwrap();
                    if c.generation != generation {
                        return Ok(());
                    }
                    stage = Stage::ConfigureTransfers;
                    self.bridge
                        .initialization
                        .phase(crate::initialization::Phase::Configuring);
                    let limits = self
                        .bridge
                        .store
                        .lock()
                        .unwrap()
                        .transfer_limits()
                        .map_err(io::Error::other)?;
                    Self::configure_transfers(&worker.rpc, limits)?;
                    self.bridge.initialization.activity();
                    stage = Stage::BindScope;
                    self.bridge
                        .initialization
                        .phase(crate::initialization::Phase::Binding);
                }
                // Acquiring the recovery writer may wait for an interrupted
                // upload to drain. Keep Control free so Pause/Stop can close RPC.
                self.bridge.attach(
                    worker.rpc.clone(),
                    &restore,
                    &serde_json::to_string(&self.profile.scope)?,
                )?;
                self.bridge.initialization.activity();
                if self.control.lock().unwrap().generation != generation {
                    self.bridge.disconnect();
                    return Ok(());
                }
                if permissions_generation == Some(generation) {
                    stage = Stage::ResumeEvents;
                    self.bridge.pull()?;
                } else {
                    stage = Stage::InitialIndex;
                    self.bridge.initial_pull()?;
                    permissions_generation = Some(generation);
                }
                {
                    let mut c = self.control.lock().unwrap();
                    if c.generation != generation {
                        return Ok(());
                    }
                    c.state = ConnectionState::Online;
                    c.error = None;
                    c.revision += 1;
                }
                delay = 1;
                // A keep-alive-renewed notification wait can hide an attempt
                // that is alive but making no business progress. The watchdog
                // shares the bridge state and closes the connection on a stall,
                // which ends the event loop and lands in the bounded rebuild
                // path below.
                self.bridge.take_attempt_stall();
                let stop_watchdog = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let watchdog = {
                    let bridge = self.bridge.clone();
                    let stop = stop_watchdog.clone();
                    std::thread::spawn(move || bridge.attempt_watchdog_loop(&stop))
                };
                let result = self.bridge.event_loop_observed(|current| stage = current);
                stop_watchdog.store(true, Ordering::Release);
                // Join after the loop ends: the stop flag bounds the wait. The
                // latch is authoritative even if the loop observed the stall
                // itself before the watchdog did.
                let watchdog_stall = watchdog.join().ok().flatten();
                let _ = watchdog_stall;
                result
            })();
            self.bridge.initialization.end();
            let requested = self.stop.load(Ordering::Acquire)
                || self.control.lock().unwrap().generation != generation;
            let worker_pid = worker.as_ref().map(WorkerProcess::pid);
            let before_cleanup = worker
                .as_mut()
                .map(WorkerProcess::before_cleanup)
                .unwrap_or(ProcessState::NotStarted);
            // Save the reason and child state before close/kill/wait can obscure
            // the original failure. No control or Store lock spans diagnostic IO.
            let stalled = self
                .bridge
                .take_attempt_stall()
                .then_some(crate::initialization::StallReason::NoBusinessProgress);
            let stall_action =
                stalled.map(|reason| (reason, stalls.observe(std::time::Instant::now())));
            let last_business_progress = self
                .bridge
                .initialization
                .last_business_progress_at_unix_ms();
            let mut record = Record::new(
                stage,
                &result,
                requested,
                started.elapsed(),
                worker_pid,
                before_cleanup,
            )
            .with_business_progress(last_business_progress);
            if let Some((reason, action)) = stall_action {
                record = record.with_stall(
                    reason,
                    last_business_progress,
                    matches!(action, crate::attempt_watchdog::StallAction::NeedsAttention),
                );
            }
            self.diagnostics.record(record);
            if let Some(mut worker) = worker {
                worker.stop();
            }
            let mut c = self.control.lock().unwrap();
            if c.generation != generation {
                continue;
            }
            c.active = None;
            self.bridge.disconnect();
            if let Some((_reason, action)) = stall_action {
                use crate::attempt_watchdog::StallAction;
                match action {
                    StallAction::Rebuild(wait) => {
                        // One controlled rebuild after a bounded delay; nothing
                        // persisted (cursor, catalog, queue) is reset.
                        c.state = ConnectionState::Offline;
                        c.error = Some("worker_stalled");
                        c.revision += 1;
                        let _ = self.changed.wait_timeout_while(c, wait, |c| {
                            c.generation == generation && !self.stop.load(Ordering::Acquire)
                        });
                        continue;
                    }
                    StallAction::NeedsAttention => {
                        c.state = ConnectionState::NeedsAttention;
                        c.error = Some("worker_stalled");
                        c.attention = true;
                        c.revision += 1;
                        continue;
                    }
                }
            }
            if let Err(error) = result {
                let retry = crate::connection_diagnostics::retryable(&error)
                    || crate::connection_diagnostics::recovery_cause(&error).is_some();
                c.attention = !retry;
                c.state = if retry {
                    ConnectionState::Offline
                } else {
                    ConnectionState::NeedsAttention
                };
                c.error = Some(if self.worker_image.is_none() {
                    "worker_image_unavailable"
                } else if let Some(category) = crate::bridge::capacity_error(&error) {
                    category
                } else if crate::bridge::is_root_unavailable(&error) {
                    "native_root_unavailable"
                } else {
                    match error.kind() {
                        _ if crate::connection_diagnostics::recovery_cause(&error).is_some() => {
                            // The runtime rebuilds this session automatically;
                            // it is a retry, never a request for human action.
                            "network_unavailable"
                        }
                        io::ErrorKind::PermissionDenied => "authentication_or_protocol_rejected",
                        io::ErrorKind::InvalidInput => "certificate_or_configuration",
                        io::ErrorKind::InvalidData => "native_state_recovery_required",
                        _ if retry => "network_unavailable",
                        _ => "local_or_protocol_error",
                    }
                });
                c.revision += 1;
            }
            if !c.attention {
                let _ = self
                    .changed
                    .wait_timeout_while(c, Duration::from_secs(delay), |c| {
                        c.generation == generation && !self.stop.load(Ordering::Acquire)
                    })
                    .unwrap();
                delay = (delay * 2).min(30);
            }
        }
    }
}

/// Build the exclusion index before the mount becomes visible.
///
/// `committed` is false while the mount is a preview-only root: the exclusion
/// index is derived from the committed `nodes` table, which does not exist yet,
/// so the preview keeps an empty index (the bridge refresh paths build it after
/// owner initialization, a recovery snapshot install, or a pull). In the
/// committed phase a failure stays fatal: swallowing it would leak excluded
/// paths into the mount view.
fn refresh_exclusion_before_mount(
    exclusion: &drive_core::exclude::ExclusionState,
    store: &drive_core::Store,
    root: &str,
    committed: bool,
) -> io::Result<()> {
    if !exclusion.is_active() || !committed {
        return Ok(());
    }
    exclusion.refresh(store, root).map_err(io::Error::other)
}

#[cfg(test)]
#[path = "trust_service_tests.rs"]
mod trust_service_tests;

#[cfg(test)]
#[path = "cache_loop_tests.rs"]
mod cache_loop_tests;

#[cfg(test)]
#[path = "mount_exclusion_tests.rs"]
mod mount_exclusion_tests;

#[cfg(test)]
#[path = "startup_pause_tests.rs"]
mod startup_pause_tests;
#[path = "exclude_restore_tests.rs"]
mod exclude_restore_tests;
