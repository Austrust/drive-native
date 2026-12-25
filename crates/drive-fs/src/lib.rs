//! Linux platform adapter. Current development slice: metadata and immutable
//! cached reads, injected native hydration, durable writes and file creation.
//! Rename, replacement, unlink and mkdir use durable local journals.
//! No callback waits for the NAS, and unsupported writes are never acknowledged.
#[cfg(test)]
mod cached_close_tests;
#[cfg(test)]
mod exclude_read_tests;
#[cfg(test)]
mod exclude_write_tests;
pub mod diagnostics;
mod directory;
#[cfg(test)]
mod hardlink_tests;
#[cfg(test)]
mod inode_backfill_tests;
#[cfg(test)]
mod inline_metadata_tests;
#[cfg(test)]
mod isolation_tests;
mod namespace;
mod namespace_index_glue;
mod preview;
pub mod publication;
pub use publication::{NotifyHealth, NotifyHub, NotifyStats, ENTRY_TTL};
pub use namespace_index_glue::enabled as namespace_index_enabled;
mod read_requests;
pub mod request;
#[cfg(test)]
mod shutdown_tests;
mod writable;
mod permissions;
use drive_core::filesystem::FileRecord;
use drive_core::{Error, Node, ReadHandle, Store};
use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory, ReplyDirectoryPlus,
    ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};
pub use read_requests::ReadCancellation;
use read_requests::{ReadReply, ReadRequests};
use std::{
    collections::HashMap,
    ffi::OsStr,
    sync::{
        Arc, Mutex,
        mpsc::{SyncSender, sync_channel},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

const TTL: Duration = Duration::ZERO;
/// `link(2)` cannot be represented: a Synology Drive node is identified by a
/// single path and carries no hard-link identity. Reject with the standard
/// "operation not supported" errno (`EOPNOTSUPP`, the same value as `ENOTSUP`
/// on Linux) instead of the vendored fuser default `EPERM`, so tools that land
/// files via "write temp + link into place" can fall back to rename/copy.
/// See docs/FUSE_HARDLINK.md.
const HARD_LINK_UNSUPPORTED: libc::c_int = libc::EOPNOTSUPP;
type Job = Box<dyn FnOnce() + Send + 'static>;
/// Bounded pools keep work off the FUSE dispatcher. Metadata/file I/O use the
/// metadata pool; held-file reads and native hydration each use separate pools.
struct LocalQueue {
    sender: Option<SyncSender<Job>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}
impl LocalQueue {
    fn new() -> Self {
        let (sender, receiver) = sync_channel::<Job>(256);
        let receiver = Arc::new(Mutex::new(receiver));
        let threads = (0..4)
            .map(|_| {
                let receiver = receiver.clone();
                std::thread::spawn(move || {
                    loop {
                        let job = receiver.lock().unwrap().recv();
                        match job {
                            Ok(job) => job(),
                            Err(_) => break,
                        }
                    }
                })
            })
            .collect();
        Self {
            sender: Some(sender),
            threads,
        }
    }
    fn submit(&self, job: Job) {
        // fuser replies EIO when an unsent Reply is dropped on overload. No
        // successful operation or empty data is fabricated to satisfy a read.
        let _ = self.sender.as_ref().unwrap().try_send(job);
    }
}
impl LocalQueue {
    fn drain(&mut self) {
        self.sender.take();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
impl Drop for LocalQueue {
    fn drop(&mut self) {
        self.drain();
    }
}
#[derive(Clone)]
enum OpenContent {
    Cached(Arc<ReadHandle>),
    Missing(Node),
    Draft(Arc<drive_core::drafts::DraftHandle>),
}
struct Handle {
    ino: u64,
    node: String,
    flags: i32,
    content: OpenContent,
}
struct Handles {
    next: u64,
    entries: HashMap<u64, Handle>,
}
/// Shared only with the local state owner; the network process receives IPC,
/// never a SQLite connection. The runtime injects network integration here.
pub trait Hydrator: Send + Sync {
    fn local_saved(&self) {}
    fn hydrate(&self, node: &Node) -> Result<Arc<ReadHandle>, i32>;
    fn hydrate_cancellable(
        &self,
        node: &Node,
        cancel: &ReadCancellation,
    ) -> Result<Arc<ReadHandle>, i32> {
        if cancel.is_cancelled() {
            return Err(libc::EINTR);
        }
        self.hydrate(node)
    }
}
pub struct CacheFilesystem {
    storage: Arc<std::fs::File>,
    writable: bool,
    store: Arc<drive_core::SharedStore>,
    handles: Arc<Mutex<Handles>>,
    // Serializes registration/promotion/namespace barriers, never held by reads.
    // Inside this gate, Store and the handle table are acquired separately.
    handle_updates: Arc<Mutex<()>>,
    directories: Arc<directory::Views>,
    namespace_index: Option<Arc<namespace_index_glue::Binding>>,
    queue: LocalQueue,
    read_queue: LocalQueue,
    reads: ReadRequests,
    network_queue: Arc<LocalQueue>,
    hydrator: Option<Arc<dyn Hydrator>>,
    // Metadata publication gate + kernel invalidation delivery (see
    // publication.rs). Inert until a session notifier is installed.
    notify: NotifyHub,
    // Request READDIRPLUS at FUSE_INIT. FUSE_INIT necessarily happens before
    // the session (and therefore the notifier) exists, so "notifier installed"
    // cannot be observed here; `with_notify_hub` is the mount owner's
    // declaration that it will install one. Without that declaration the mount
    // keeps the plain READDIR profile (e.g. kernel tests that never install a
    // notifier).
    readdirplus: bool,
    /// Issue #50: shared exclusion rules and derived namespace index. `None`
    /// (or empty rules) keeps every read-path check a constant-time no-op.
    exclusion: Option<Arc<drive_core::exclude::ExclusionState>>,
    /// Issue #59: kernel FUSE queue tuning applied at FUSE_INIT. Defaults are
    /// resolved from `DRIVE_NATIVE_FUSE_MAX_BACKGROUND` /
    /// `DRIVE_NATIVE_FUSE_CONGESTION_THRESHOLD` (64/48 when unset).
    fuse_tuning: request::FuseTuning,
    uid: u32,
    gid: u32,
}
impl CacheFilesystem {
    /// Attach an index only after `new` has backfilled the authoritative inode
    /// map. Disabled by DRIVE_NATIVE_FS_INDEX=0 for exact SQL-path comparison.
    pub fn with_namespace_index(mut self, index: Arc<drive_core::namespace_index::NamespaceIndex>) -> Self {
        if namespace_index_enabled() {
            self.namespace_index = Some(Arc::new(namespace_index_glue::Binding::new(index, &self.store)));
        }
        self
    }
    fn refresh_index_later(&self) {
        // Keep refreshing while the hub is degraded: leases stay gated by
        // `delivery_failed`, but the index must already be fresh when the quiet
        // window ends so recovery needs no restart and no extra round trip.
        if let Some(binding) = &self.namespace_index {
            binding.schedule(self.store.clone(), &self.queue);
        }
    }
    pub fn with_writes_enabled(mut self) -> Self {
        self.writable = true;
        self
    }

    /// Issue #59: override the kernel queue tuning for this mount and publish
    /// it to the diagnostics snapshot. Effective at the next FUSE_INIT.
    pub fn with_fuse_tuning(mut self, tuning: request::FuseTuning) -> Self {
        self.fuse_tuning = tuning;
        request::install(tuning, request::budgets());
        self
    }

    pub fn with_hydrator(mut self, hydrator: Arc<dyn Hydrator>) -> Self {
        self.hydrator = Some(hydrator);
        self
    }

    /// Install the mount's publication/invalidation hub. Mount owners must call
    /// [`NotifyHub::install`] with `BackgroundSession::notifier()` after the
    /// session exists; until then replies carry zero TTL.
    pub fn with_notify_hub(mut self, hub: NotifyHub) -> Self {
        self.notify = hub;
        // The owner promises to install the session notifier right after the
        // session exists, which is the earliest point the API allows.
        self.readdirplus = true;
        self
    }

    /// Install the shared exclusion state (issue #50). Empty rules stay inert;
    /// the index is rebuilt by the runtime after every namespace swap.
    pub fn with_exclusion_state(
        mut self,
        state: Arc<drive_core::exclude::ExclusionState>,
    ) -> Self {
        self.exclusion = Some(state);
        self
    }

    /// Snapshot of the exclusion index for a read-path reply, or `None` when
    /// rules are inactive or the profile selected the `local_only` mode
    /// (#56B): local-only matches stay visible to every read path, so those
    /// replies must not be filtered. Matching runs after the Store lock is
    /// released.
    pub(crate) fn exclusion_index(
        &self,
    ) -> Option<Arc<drive_core::exclude::ExclusionIndex>> {
        self.exclusion.as_ref().and_then(|state| {
            if state.is_active() && state.hides() {
                Some(state.current())
            } else {
                None
            }
        })
    }

    /// The exclusion index of a `local_only` task, or `None` for hidden/empty
    /// rules (#56B). Write paths use it to decide whether an allowed local
    /// operation must be quiesced instead of refused.
    fn local_only_index(&self) -> Option<Arc<drive_core::exclude::ExclusionIndex>> {
        self.exclusion.as_ref().and_then(|state| {
            if state.is_active() && !state.hides() {
                Some(state.current())
            } else {
                None
            }
        })
    }

    /// True when `ino` belongs to a matched subtree in `local_only` mode.
    pub(crate) fn local_only_inode(&self, ino: u64) -> bool {
        self.local_only_index()
            .is_some_and(|index| index.inode_excluded(ino))
    }

    /// True when the directory entry `(parent, name)` matches a `local_only`
    /// rule. Unlike [`Self::entry_excluded`] this does not hide the entry.
    pub(crate) fn local_only_entry(&self, parent: u64, name: &str) -> bool {
        self.local_only_index()
            .is_some_and(|index| index.entry_excluded(parent, name))
    }

    /// Issue #56B F2: local-only content is served only from local state. When
    /// `missing` is true (no cached body, no draft) the mount must answer ENOENT
    /// instead of hydrating the body from the server.
    pub(crate) fn local_only_content_unavailable(&self, ino: u64, missing: bool) -> bool {
        missing && self.local_only_inode(ino)
    }

    /// True when a not-yet-created entry below `parent` matches a `local_only`
    /// rule (#56B); the operation is allowed but its sync intents are dropped.
    pub(crate) fn local_only_child(&self, parent: u64, name: &str, is_dir: bool) -> bool {
        let Some(state) = self.exclusion.as_ref() else {
            return false;
        };
        if !state.is_active() || state.hides() {
            return false;
        }
        let index = state.current();
        state.child_matches(&index, parent, name, is_dir) || index.inode_excluded(parent)
    }

    /// Issue #56B: remove a `local_only` entry from the local view without
    /// queueing a remove operation and without hydrating a missing body.
    fn local_only_remove(&mut self, parent: u64, name: &str, directory: bool, reply: ReplyEmpty) {
        let store = self.store.clone();
        let notify = self.notify.clone();
        let hydrator = self.hydrator.clone();
        let exclusion = self.exclusion.clone();
        let name = name.to_owned();
        let parent_ino = parent;
        self.queue.submit(Box::new(move || {
            let result = (|| -> drive_core::Result<()> {
                let mut s = store.lock().unwrap();
                let parent_id = preview::authoritative(&s, parent_ino, libc::EROFS)?.node.id;
                let id = s.lookup(&parent_id, &name)?.node.id;
                permissions::remove(&s, &parent_id, &id, directory)?;
                // Mark before the tombstone exists so the scheduler guard covers
                // the in-flight window; quiesce then removes the remove intent.
                if let Some(state) = &exclusion {
                    state.mark_local_only_node(&id);
                }
                let ino = s.record(&id)?.ino;
                s.unlink_local(&parent_id, &name, &id, directory)?;
                s.quiesce_local_only_nodes(std::slice::from_ref(&id))?;
                drop(s);
                notify.invalidate_entry(parent_ino, &name);
                notify.invalidate_inode(parent_ino);
                notify.invalidate_inode(ino);
                Ok(())
            })();
            match result {
                Ok(()) => {
                    if let Some(h) = hydrator {
                        h.local_saved();
                    }
                    reply.ok()
                }
                Err(e) => reply.error(errno(&e)),
            }
        }));
    }

    /// Issue #56B: rename a `local_only` path locally. The remote side is not
    /// touched (no rename/replace operation, no hydration of the target).
    fn local_only_rename(
        &mut self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        let (Some(name), Some(newname)) = (
            name.to_str().map(str::to_owned),
            newname.to_str().map(str::to_owned),
        ) else {
            reply.error(libc::EINVAL);
            return;
        };
        let store = self.store.clone();
        let notify = self.notify.clone();
        let hydrator = self.hydrator.clone();
        let exclusion = self.exclusion.clone();
        let (parent_ino, newparent_ino) = (parent, newparent);
        self.queue.submit(Box::new(move || {
            let result = (|| -> drive_core::Result<()> {
                let mut s = store.lock().unwrap();
                let p = preview::authoritative(&s, parent_ino, libc::EROFS)?.node.id;
                let np = preview::authoritative(&s, newparent_ino, libc::EROFS)?.node.id;
                let source = s.lookup(&p, &name)?.node.id;
                let target = s
                    .lookup(&np, &newname)
                    .ok()
                    .map(|target| target.node)
                    .filter(|target| target.id != source);
                permissions::rename(
                    &s,
                    &p,
                    &source,
                    &np,
                    target.as_ref().map(|target| target.id.as_str()),
                )?;
                // Cover the rename/tombstone window before the journal rows exist.
                if let Some(state) = &exclusion {
                    state.mark_local_only_node(&source);
                    if let Some(target) = &target {
                        state.mark_local_only_node(&target.id);
                    }
                }
                s.rename_local_replacing(
                    &p,
                    &name,
                    &np,
                    &newname,
                    flags & (libc::RENAME_NOREPLACE as u32) != 0,
                )?;
                let mut ids = vec![source];
                if let Some(target) = target {
                    ids.push(target.id);
                }
                s.quiesce_local_only_nodes(&ids)?;
                drop(s);
                if let Some(h) = hydrator {
                    h.local_saved();
                }
                notify.invalidate_entry(parent_ino, &name);
                notify.invalidate_entry(newparent_ino, &newname);
                notify.invalidate_inode(parent_ino);
                notify.invalidate_inode(newparent_ino);
                Ok(())
            })();
            match result {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(errno(&e)),
            }
        }));
    }

    /// True when `ino` belongs to an excluded subtree and must answer ENOENT.
    fn inode_excluded(&self, ino: u64) -> bool {
        self.exclusion_index()
            .is_some_and(|index| index.inode_excluded(ino))
    }

    /// True when the directory entry `(parent, name)` is excluded.
    fn entry_excluded(&self, parent: u64, name: &str) -> bool {
        self.exclusion_index()
            .is_some_and(|index| index.entry_excluded(parent, name))
    }

    /// True when a not-yet-created entry below `parent` matches the rules.
    ///
    /// The parent directory is mapped to its scope-relative path by the
    /// exclusion index, so a name that does not exist in the namespace can
    /// still be rejected before any local operation is recorded.
    fn child_excluded(&self, parent: u64, name: &str, is_dir: bool) -> bool {
        let Some(state) = self.exclusion.as_ref() else {
            return false;
        };
        if !state.is_active() || !state.hides() {
            return false;
        }
        let index = state.current();
        state.child_matches(&index, parent, name, is_dir) || index.inode_excluded(parent)
    }

    /// Override the metadata TTL (0 disables caching). The default comes from
    /// `DRIVE_NATIVE_FS_TTL_MS` (1000 ms).
    pub fn with_metadata_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.notify = NotifyHub::with_ttl_ms(ttl_ms);
        self
    }

    pub fn notify_hub(&self) -> NotifyHub {
        self.notify.clone()
    }

    pub fn new(
        store: Arc<drive_core::SharedStore>,
        root: &str,
        uid: u32,
        gid: u32,
    ) -> drive_core::Result<Self> {
        {
            let s = store.lock().unwrap();
            match s.node(root) {
                Ok(_) => {
                    s.ensure_fs_root(root)?;
                    // Upgrade path: databases installed before batch inode
                    // allocation get their `fs_inodes` mapping backfilled in one
                    // transaction here, while mount initialization still
                    // serializes Store access. Idempotent and writes nothing
                    // (no WAL frame, no fsync) when the mapping is complete.
                    s.ensure_filesystem_inodes(root)?;
                }
                Err(e) if e.is_not_found() => {
                    if s.preview_mount_root(root)?.is_none() {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let storage = Arc::new(std::fs::File::open(
            store.lock().unwrap().storage_directory(),
        )?);
        Ok(Self {
            storage,
            writable: false,
            store,
            handles: Arc::new(Mutex::new(Handles {
                next: 1,
                entries: HashMap::new(),
            })),
            directories: Arc::new(directory::Views::default()),
            namespace_index: None,
            queue: LocalQueue::new(),
            read_queue: LocalQueue::new(),
            handle_updates: Arc::new(Mutex::new(())),
            reads: ReadRequests::default(),
            network_queue: Arc::new(LocalQueue::new()),
            hydrator: None,
            notify: NotifyHub::from_env(),
            readdirplus: false,
            exclusion: None,
            fuse_tuning: request::configure(),
            uid,
            gid,
        })
    }
}
fn errno(error: &Error) -> i32 {
    if error.is_not_found() {
        return libc::ENOENT;
    }
    match error {
        Error::Offline => libc::ENETDOWN,
        Error::Io(e) => e.raw_os_error().unwrap_or(libc::EIO),
        _ => libc::EIO,
    }
}
/// Issue #59: acquire the serialized Store for a metadata reply with a
/// two-tier bounded wait.
///
/// A fixed single-shot timeout (e.g. 50 ms) must not surface transient writer
/// contention as `EAGAIN`: plain `std::fs`/`stat`/`ls` do not retry `EAGAIN`,
/// so a cache-hit request would appear broken while the writer was merely
/// busy. The soft threshold only records the degradation; the wait then keeps
/// going with the shared exponential backoff until the opcode's own deadline.
/// `EAGAIN` is produced only when the whole budget is exhausted, which is the
/// documented, monitored degradation instead of an unbounded handler stall.
fn bounded_metadata_guard<'a>(
    store: &'a drive_core::SharedStore,
    op: request::Op,
    detail: &'static str,
) -> Option<drive_core::shared_store::StoreGuard<'a>> {
    let started = Instant::now();
    let soft = request::metadata_lock_wait();
    if let Some(guard) = store.lock_timeout(soft) {
        request::record_lock_wait(started.elapsed());
        return Some(guard);
    }
    // Soft threshold crossed: one degraded observation, then keep waiting
    // inside the opcode budget so a cache-hit reply still succeeds.
    request::record_store_busy(op, started.elapsed(), detail);
    let budget = request::budgets().for_op(op);
    let remaining = budget.saturating_sub(started.elapsed());
    let guard = store.lock_timeout(remaining);
    request::record_lock_wait(started.elapsed());
    guard
}
fn filetype(record: &FileRecord) -> FileType {
    if record.node.directory {
        FileType::Directory
    } else {
        FileType::RegularFile
    }
}
fn attr(record: &FileRecord, uid: u32, gid: u32) -> FileAttr {
    let time = UNIX_EPOCH
        .checked_add(Duration::from_secs(record.mtime))
        .unwrap_or(UNIX_EPOCH);
    FileAttr {
        ino: record.ino,
        size: record.size,
        blocks: if matches!(
            record.status,
            drive_core::Status::OnlineOnly | drive_core::Status::Pinning
        ) {
            0
        } else {
            record.size.div_ceil(512)
        },
        atime: UNIX_EPOCH
            .checked_add(Duration::new(record.atime, record.atime_nsec))
            .unwrap_or(UNIX_EPOCH),
        mtime: time,
        ctime: time,
        crtime: UNIX_EPOCH,
        kind: filetype(record),
        perm: record.mode as u16,
        nlink: if record.unlinked {
            0
        } else if record.node.directory {
            2
        } else {
            1
        },
        uid,
        gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}
impl Filesystem for CacheFilesystem {
    fn init(
        &mut self,
        _req: &Request<'_>,
        config: &mut fuser::KernelConfig,
    ) -> Result<(), libc::c_int> {
        config
            .set_time_granularity(Duration::from_secs(1))
            .map_err(|_| libc::EINVAL)?;
        // Without atomic O_TRUNC Linux sends a separate path SETATTR(0).
        // That request must checkpoint immediately, racing the actual write
        // with an independent empty upload. writable::open already handles
        // O_TRUNC on the draft and publishes it on fsync/close.
        if self.writable {
            let _ = config.add_capabilities(fuser::consts::FUSE_ATOMIC_O_TRUNC);
        }
        // Issue #59: never inherit the vendored fuser defaults (16/12). One
        // slow family must not occupy every background slot; the configured
        // values are applied here and become visible to the kernel in
        // /sys/fs/fuse/connections/<id>/{max_background,congestion_threshold}.
        let tuning = self.fuse_tuning;
        config
            .set_max_background(tuning.max_background)
            .map_err(|_| libc::EINVAL)?;
        // Only 0 is rejected; normalized tuning is never 0, but a future fuser
        // clamp must not fail the mount handshake just for the threshold.
        let _ = config.set_congestion_threshold(tuning.congestion_threshold);
        request::publish_effective(tuning);
        // READDIRPLUS pays off only with a bounded TTL and only when the mount
        // owner declared that it installs an invalidation notifier (see the
        // `readdirplus` field); otherwise the mount keeps the safe-stage profile.
        if self.readdirplus && self.notify.configured_ttl_ms() > 0 {
            let _ = config.enable_readdirplus();
        }
        Ok(())
    }
    fn destroy(&mut self) {
        // No new callbacks are dispatched after destroy. Cancel reads only;
        // accepted writes, namespace edits and fsync jobs must finish normally.
        self.reads.cancel_all();
        self.queue.drain();
        self.read_queue.drain();
        // Only read_queue jobs clone this pool; all those jobs are now joined.
        if let Some(network) = Arc::get_mut(&mut self.network_queue) {
            network.drain();
        }
    }

    fn interrupt(&mut self, _req: &Request<'_>, unique: u64, reply: ReplyEmpty) {
        if self.reads.interrupt(unique) {
            reply.ignore_interrupt();
        } else {
            // INTERRUPT can overtake its original request. Retry after a short
            // bounded queue delay; never wait on the dispatcher or disable
            // interrupts for the whole mount because this request is unknown.
            self.queue.submit(Box::new(move || {
                std::thread::sleep(Duration::from_millis(10));
                reply.error(libc::EAGAIN);
            }));
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let deadline = request::RequestDeadline::new(request::Op::Mkdir);
        if !self.writable {
            reply.error(libc::EROFS);
            return;
        }
        let Some(name) = name.to_str().map(str::to_owned) else {
            reply.error(libc::EINVAL);
            return;
        };
        // Issue #50: creating below an excluded directory or re-creating an
        // excluded name must look like a missing path and never leave a local
        // creation or upload operation behind.
        if self.child_excluded(parent, &name, true) {
            drive_core::exclude::trace_hit("mkdir");
            reply.error(libc::ENOENT);
            return;
        }
        // Issue #56B: a `local_only` match still creates the directory, but the
        // resulting sync intents are dropped immediately.
        let local_only = self.local_only_child(parent, &name, true);
        let exclusion = self.exclusion.clone();
        let store = self.store.clone();
        let hydrator = self.hydrator.clone();
        let notify = self.notify.clone();
        let (uid, gid) = (self.uid, self.gid);
        self.queue.submit(Box::new(move || {
            let _deadline = deadline;
            let result = (|| -> drive_core::Result<_> {
                let mut s = store.lock().unwrap();
                let p = preview::authoritative(&s, parent, libc::EROFS)?;
                permissions::node(&s, &p.node.id, permissions::Action::CreateDir)?;
                let node = s.create_local_directory(&p.node.id, &name, mode & !umask)?;
                if local_only {
                    s.quiesce_local_only_nodes(std::slice::from_ref(&node.id))?;
                }
                let record = s.record(&node.id)?;
                drop(s);
                if local_only {
                    if let Some(state) = &exclusion {
                        state.mark_local_only_node(&node.id);
                    }
                }
                Ok(record)
            })();
            match result {
                Ok(record) => {
                    if let Some(h) = hydrator {
                        h.local_saved();
                    }
                    // Queue after the commit: the worker takes the publication
                    // gate before writing anything to the kernel.
                    notify.invalidate_entry(parent, &name);
                    notify.invalidate_inode(record.ino);
                    reply.entry(&TTL, &attr(&record, uid, gid), 0)
                }
                Err(e) => reply.error(errno(&e)),
            }
        }));
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: fuser::ReplyStatfs) {
        let deadline = request::RequestDeadline::new(request::Op::Statfs);
        let storage = self.storage.clone();
        self.queue.submit(Box::new(move || {
            let _deadline = deadline;
            use std::os::fd::AsRawFd;
            let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            // fstatvfs initializes the complete buffer on success. The open FD
            // pins the real durable storage directory, never the FUSE mount.
            if unsafe { libc::fstatvfs(storage.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
                reply.error(
                    std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO),
                );
                return;
            }
            let s = unsafe { stat.assume_init() };
            reply.statfs(
                s.f_blocks,
                s.f_bfree,
                s.f_bavail,
                s.f_files,
                s.f_ffree,
                s.f_bsize.min(u32::MAX as u64) as u32,
                255,
                s.f_frsize.min(u32::MAX as u64) as u32,
            );
        }));
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        // Issue #50: removing an excluded entry is a missing path, not a local
        // tombstone that would later become an upload.
        if name.to_str().is_some_and(|name| self.entry_excluded(parent, name))
            || self.inode_excluded(parent)
        {
            drive_core::exclude::trace_hit("unlink");
            reply.error(libc::ENOENT);
            return;
        }
        // Issue #56B: a local-only match is removable locally; only the sync
        // intents are quiesced.
        if let Some(name) = name.to_str() {
            if self.local_only_entry(parent, name) || self.local_only_inode(parent) {
                self.local_only_remove(parent, name, false, reply);
                return;
            }
        }
        namespace::remove(self, parent, name, false, reply)
    }
    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if name.to_str().is_some_and(|name| self.entry_excluded(parent, name))
            || self.inode_excluded(parent)
        {
            drive_core::exclude::trace_hit("rmdir");
            reply.error(libc::ENOENT);
            return;
        }
        if let Some(name) = name.to_str() {
            if self.local_only_entry(parent, name) || self.local_only_inode(parent) {
                self.local_only_remove(parent, name, true, reply);
                return;
            }
        }
        namespace::remove(self, parent, name, true, reply)
    }
    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        // Issue #50: both the excluded source and the excluded target behave
        // like missing paths so no local rename operation is queued. The target
        // name does not exist yet, so the full relative path is matched.
        let source_excluded = name
            .to_str()
            .is_some_and(|name| self.entry_excluded(parent, name))
            || self.inode_excluded(parent);
        let target_excluded = newname.to_str().is_some_and(|name| {
            self.child_excluded(newparent, name, true)
                || self.child_excluded(newparent, name, false)
        });
        if source_excluded || target_excluded {
            drive_core::exclude::trace_hit("rename");
            reply.error(libc::ENOENT);
            return;
        }
        // Issue #56B: renames that touch a local-only path stay local; replacing
        // an existing local-only target is a local edit, never a remote delete.
        let local_only = name
            .to_str()
            .is_some_and(|name| self.local_only_entry(parent, name) || self.local_only_inode(parent))
            || newname.to_str().is_some_and(|name| {
                self.local_only_child(newparent, name, true)
                    || self.local_only_child(newparent, name, false)
            });
        if local_only {
            self.local_only_rename(parent, name, newparent, newname, flags, reply);
            return;
        }
        namespace::rename(self, parent, name, newparent, newname, flags, reply)
    }

    fn link(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        _newparent: u64,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        // A hard link creates a second path for one node; Synology Drive has a
        // single path per node, so there is nothing to create. `redirect`-free
        // rejection keeps the local namespace and upload queue untouched.
        reply.error(HARD_LINK_UNSUPPORTED);
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        let deadline = request::RequestDeadline::new(request::Op::Create);
        // Issue #50: an excluded target or excluded parent directory answers
        // ENOENT before any local creation is recorded.
        if name
            .to_str()
            .is_some_and(|name| self.child_excluded(parent, name, false))
        {
            drive_core::exclude::trace_hit("create");
            reply.error(libc::ENOENT);
            return;
        }
        writable::create(self, parent, name, mode, umask, flags, reply, deadline)
    }
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let deadline = request::RequestDeadline::new(request::Op::Lookup);
        diagnostics::count(diagnostics::Stage::LookupRequests);
        let Some(name) = name.to_str() else {
            reply.error(libc::ENOENT);
            return;
        };
        // Issue #50: excluded entries and subtrees must be indistinguishable
        // from missing ones for every read path.
        if self.entry_excluded(parent, name) {
            drive_core::exclude::trace_hit("lookup");
            reply.error(libc::ENOENT);
            return;
        }
        // G3 permission hook: any effective ACL cache must share this lease and
        // token, or disable the index for this request before entering here.
        if let Some(binding) = &self.namespace_index {
            let _index_time = diagnostics::span(diagnostics::Stage::IndexReadUs);
            if let Some(lease) = binding.lease(&self.store, &self.notify) {
                if let Some(slot) = binding.index.lookup(parent, name) {
                    let publication = self.notify.reply_guard();
                    let (_, attr_ttl) = preview::reply_ttls(&self.notify, true, true);
                    diagnostics::count(diagnostics::Stage::IndexHits);
                    diagnostics::ttls(Some(ENTRY_TTL), Some(attr_ttl));
                    self.notify.apply_reply_delay();
                    reply.entry_with_timeouts(&ENTRY_TTL, &attr_ttl,
                        &namespace_index_glue::attr(&slot, self.uid, self.gid), 0);
                    drop(publication);
                    drop(lease);
                    return;
                }
                diagnostics::count(diagnostics::Stage::IndexMisses);
            }
            diagnostics::count(diagnostics::Stage::IndexFallback);
        }
        self.refresh_index_later();
        let name = name.to_owned();
        // Observation only (never a lock): reply paths must not block on
        // invalidation delivery; the bounded TTL and the authoritative Store are
        // the correctness contract (see publication.rs).
        let inline_publication = self.notify.reply_guard();
        // Cheap authoritative metadata is answered on the dispatcher thread; the
        // single-statement projection owns its result before the reply is
        // written. Busy Store, negative and candidate-preview lookups keep the
        // original offloaded path.
        if let Some(result) =
            preview::try_inline_lookup(&self.store, self.uid, self.gid, parent, &name)
        {
            match result {
                Ok((attr, cacheable)) => {
                    let (entry_ttl, attr_ttl) =
                        preview::reply_ttls(&self.notify, cacheable, true);
                    diagnostics::ttls(Some(entry_ttl), Some(attr_ttl));
                    self.notify.apply_reply_delay();
                    reply.entry_with_timeouts(&entry_ttl, &attr_ttl, &attr, 0);
                }
                Err(e) => reply.error(e),
            }
            drop(inline_publication);
            return;
        }
        drop(inline_publication);
        let store = self.store.clone();
        let notify = self.notify.clone();
        let (uid, gid) = (self.uid, self.gid);
        let queued = diagnostics::span(diagnostics::Stage::LookupQueue);
        self.queue.submit(Box::new(move || {
            drop(queued);
            let publication = notify.reply_guard();
            // Issue #59: a metadata reply must not wait unbounded on the
            // serialized writer. The queue worker keeps its own result and the
            // kernel retries EAGAIN instead of the whole mount stalling.
            let wait = diagnostics::span(diagnostics::Stage::LookupStoreWait);
            let Some(store) = bounded_metadata_guard(&store, request::Op::Lookup, "detail=lookup")
            else {
                request::record_retryable(request::Op::Lookup);
                deadline.timeout("detail=lookup");
                reply.error(libc::EAGAIN);
                return;
            };
            drop(wait);
            let projection = diagnostics::span(diagnostics::Stage::LookupProjection);
            let result = preview::lookup(&store, parent, &name);
            drop(projection);
            // Authority results are owned; preview replies keep the Store
            // boundary through publication.
            if !matches!(&result, Ok(preview::Metadata::Preview(_))) {
                drop(store);
            }
            match result {
                Ok(record) => {
                    let cache_entry = matches!(&record, preview::Metadata::Authority(_));
                    let cacheable = record.cacheable();
                    let (entry_ttl, attr_ttl) =
                        preview::reply_ttls(&notify, cacheable, cache_entry);
                    diagnostics::ttls(Some(entry_ttl), Some(attr_ttl));
                    notify.apply_reply_delay();
                    reply.entry_with_timeouts(&entry_ttl, &attr_ttl, &record.attr(uid, gid), 0);
                }
                Err(e) => reply.error(errno(&e)),
            }
            drop(publication);
        }));
    }
    fn getattr(&mut self, _req: &Request<'_>, ino: u64, fh: Option<u64>, reply: ReplyAttr) {
        let deadline = request::RequestDeadline::new(request::Op::Getattr);
        diagnostics::count(diagnostics::Stage::GetattrRequests);
        // Handle-relative attributes, mutable drafts and unlinked objects retain
        // their original descriptor-aware SQL path.
        if fh.is_none() {
            // Issue #50: an excluded inode has no observable metadata.
            if self.inode_excluded(ino) {
                drive_core::exclude::trace_hit("getattr");
                reply.error(libc::ENOENT);
                return;
            }
            if let Some(binding) = &self.namespace_index {
                let _index_time = diagnostics::span(diagnostics::Stage::IndexReadUs);
                if let Some(lease) = binding.lease(&self.store, &self.notify) {
                    if let Some(slot) = binding.index.entry_by_ino(ino) {
                        let publication = self.notify.reply_guard();
                        let (_, attr_ttl) = preview::reply_ttls(&self.notify, true, true);
                        diagnostics::count(diagnostics::Stage::IndexHits);
                        diagnostics::ttls(None, Some(attr_ttl));
                        self.notify.apply_reply_delay();
                        reply.attr(&attr_ttl, &namespace_index_glue::attr(&slot, self.uid, self.gid));
                        drop(publication);
                        drop(lease);
                        return;
                    }
                    diagnostics::count(diagnostics::Stage::IndexMisses);
                }
                diagnostics::count(diagnostics::Stage::IndexFallback);
            }
        }
        self.refresh_index_later();
        let inline_publication = self.notify.reply_guard();
        if let Some(result) = preview::try_inline_getattr(
            &self.store,
            &self.handles,
            self.uid,
            self.gid,
            ino,
            fh,
        ) {
            match result {
                Ok((attr, cacheable)) => {
                    let (_, mut attr_ttl) = preview::reply_ttls(&self.notify, cacheable, true);
                    if fh.is_some() {
                        // Attributes adjusted from an open handle must revalidate.
                        attr_ttl = Duration::ZERO;
                    }
                    diagnostics::ttls(None, Some(attr_ttl));
                    self.notify.apply_reply_delay();
                    reply.attr(&attr_ttl, &attr);
                }
                Err(e) => reply.error(e),
            }
            drop(inline_publication);
            return;
        }
        drop(inline_publication);
        let store = self.store.clone();
        let handles = self.handles.clone();
        let notify = self.notify.clone();
        let (uid, gid) = (self.uid, self.gid);
        let queued = diagnostics::span(diagnostics::Stage::GetattrQueue);
        self.queue.submit(Box::new(move || {
            drop(queued);
            let publication = notify.reply_guard();
            let wait = diagnostics::span(diagnostics::Stage::GetattrStoreWait);
            // Issue #59: bounded two-tier wait; EAGAIN only after the opcode
            // budget is exhausted (see bounded_metadata_guard).
            let Some(guard) =
                bounded_metadata_guard(&store, request::Op::Getattr, "detail=getattr")
            else {
                request::record_retryable(request::Op::Getattr);
                deadline.timeout("detail=getattr");
                reply.error(libc::EAGAIN);
                return;
            };
            drop(wait);
            let projection = diagnostics::span(diagnostics::Stage::GetattrProjection);
            let result = preview::metadata(&guard, ino);
            drop(projection);
            // Candidate attributes are revocable metadata too; keep the same
            // validation boundary until its zero-TTL reply has been sent.
            if !matches!(&result, Ok(preview::Metadata::Preview(_))) {
                drop(guard);
            }
            match result {
                Ok(preview::Metadata::Preview(record)) => {
                    if fh.is_some() {
                        reply.error(libc::EBADF);
                    } else {
                        // Candidate previews never publish a cacheable answer.
                        diagnostics::ttls(None, Some(Duration::ZERO));
                        notify.apply_reply_delay();
                        reply.attr(&TTL, &preview::preview_attr(&record, uid, gid));
                    }
                }
                Ok(preview::Metadata::Authority(record)) => {
                    let (_, mut attr_ttl) = preview::reply_ttls(&notify, record.cacheable, true);
                    if fh.is_some() {
                        attr_ttl = Duration::ZERO;
                    }
                    let mut a = preview::posix_attr(&record, uid, gid);
                    if let Some(fh) = fh {
                        let content = {
                            let h = handles.lock().unwrap();
                            h.entries
                                .get(&fh)
                                .filter(|h| h.ino == ino)
                                .map(|h| h.content.clone())
                        };
                        match content {
                            Some(content) => {
                                if let OpenContent::Draft(d) = &content {
                                    match d.size() {
                                        Ok(size) => {
                                            a.size = size;
                                            a.blocks = size.div_ceil(512);
                                        }
                                        Err(e) => {
                                            reply.error(e.raw_os_error().unwrap_or(libc::EIO));
                                            return;
                                        }
                                    }
                                }

                                if let OpenContent::Cached(content) = &content {
                                    match content.size() {
                                        Ok(s) => {
                                            a.size = s;
                                            a.blocks = s.div_ceil(512)
                                        }
                                        Err(e) => {
                                            reply.error(e.raw_os_error().unwrap_or(libc::EIO));
                                            return;
                                        }
                                    }
                                }
                            }
                            _ => {
                                reply.error(libc::EBADF);
                                return;
                            }
                        }
                    }
                    diagnostics::ttls(None, Some(attr_ttl));
                    notify.apply_reply_delay();
                    reply.attr(&attr_ttl, &a)
                }
                Err(e) => reply.error(errno(&e)),
            }
            drop(publication);
        }));
    }
    fn opendir(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let deadline = request::RequestDeadline::new(request::Op::Opendir);
        if self.inode_excluded(ino) {
            drive_core::exclude::trace_hit("opendir");
            reply.error(libc::ENOENT);
            return;
        }
        directory::open(self, ino, flags, reply, deadline)
    }
    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        reply: ReplyDirectory,
    ) {
        let deadline = request::RequestDeadline::new(request::Op::Readdir);
        if self.inode_excluded(ino) {
            drive_core::exclude::trace_hit("readdir");
            reply.error(libc::ENOENT);
            return;
        }
        directory::read(self, ino, fh, offset, reply, deadline)
    }
    fn readdirplus(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        reply: ReplyDirectoryPlus,
    ) {
        let deadline = request::RequestDeadline::new(request::Op::ReaddirPlus);
        if self.inode_excluded(ino) {
            drive_core::exclude::trace_hit("readdirplus");
            reply.error(libc::ENOENT);
            return;
        }
        directory::read_plus(self, ino, fh, offset, reply, deadline)
    }
    fn releasedir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: i32,
        reply: ReplyEmpty,
    ) {
        directory::release(self, ino, fh, reply)
    }
    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let deadline = request::RequestDeadline::new(request::Op::Open);
        if self.inode_excluded(ino) {
            drive_core::exclude::trace_hit("open");
            reply.error(libc::ENOENT);
            return;
        }
        // Issue #56B F2: an uncached local-only body must not hydrate.
        let local_only = self.local_only_inode(ino);
        writable::open(self, ino, flags, reply, deadline, local_only)
    }
    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: fuser::ReplyWrite,
    ) {
        // Issue #50: writes to an excluded inode are ENOENT and never promote a
        // handle into a draft upload operation.
        let deadline = request::RequestDeadline::new(request::Op::Write);
        if self.inode_excluded(ino) {
            drive_core::exclude::trace_hit("write");
            reply.error(libc::ENOENT);
            return;
        }
        writable::write(self, ino, fh, offset, data, reply, deadline)
    }
    fn fsync(&mut self, _req: &Request<'_>, ino: u64, fh: u64, _datasync: bool, reply: ReplyEmpty) {
        let deadline = request::RequestDeadline::new(request::Op::Flush);
        writable::sync(self, ino, fh, writable::SyncKind::Fsync, reply, deadline)
    }
    fn flush(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        let deadline = request::RequestDeadline::new(request::Op::Flush);
        writable::sync(self, ino, fh, writable::SyncKind::Flush, reply, deadline)
    }
    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        ctime: Option<std::time::SystemTime>,
        fh: Option<u64>,
        crtime: Option<std::time::SystemTime>,
        chgtime: Option<std::time::SystemTime>,
        bkuptime: Option<std::time::SystemTime>,
        flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        // Issue #50: metadata/size changes on an excluded inode are missing-path
        // errors and must not create dirty drafts or upload operations.
        let deadline = request::RequestDeadline::new(request::Op::Setattr);
        if self.inode_excluded(ino) {
            drive_core::exclude::trace_hit("setattr");
            reply.error(libc::ENOENT);
            return;
        }
        writable::setattr(
            self, ino, mode, uid, gid, size, atime, mtime, ctime, fh, crtime, chgtime, bkuptime,
            flags, reply, deadline,
        )
    }
    fn read(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 || size > 1024 * 1024 {
            reply.error(libc::EINVAL);
            return;
        }
        // Issue #59: the deadline is a real reply race now, not a post-hoc
        // check. The watchdog claims the one kernel reply when the opcode
        // budget expires, even if the hydration worker is still blocked.
        let deadline = request::RequestDeadline::new(request::Op::Read);
        let reply = self.reads.register_measured(
            req.unique(),
            reply,
            deadline.started(),
            deadline.budget(),
        );
        let cancel = reply.cancellation();
        // Issue #56B F2: local-only content is served only when it is already
        // local; the missing branch below answers ENOENT instead of hydrating.
        let local_only = self.local_only_inode(ino);
        let handles = self.handles.clone();
        let network_queue = self.network_queue.clone();
        let hydrator = self.hydrator.clone();
        let store = self.store.clone();
        let enqueued = Instant::now();
        self.read_queue.submit(Box::new(move || {
            let _deadline = deadline;
            request::record_read_stage(request::ReadStage::Queue, enqueued.elapsed());
            // Expired/cancelled work is skipped before any expensive step, and
            // a reply already claimed by the watchdog is never sent twice.
            match abandon(&cancel, &reply) {
                Abandon::Live => {}
                Abandon::Answered => return,
                Abandon::Error(error) => { let _ = reply.error(error); return; }
            }
            let store_wait = Instant::now();
            let permission = permissions::read_on_worker(&store, ino, permissions::Action::Read);
            request::record_read_stage(request::ReadStage::StoreWait, store_wait.elapsed());
            if let Err(e) = permission {
                reply.error(e);
                return;
            }
            let (cached, missing) = {
                let table = handles.lock().unwrap();
                match table.entries.get(&fh) {
                    Some(h) if h.ino == ino => match &h.content {
                        OpenContent::Cached(c) => (Some(c.clone()), None),
                        OpenContent::Missing(n) => (None, Some(n.clone())),
                        OpenContent::Draft(d) => {
                            let d = d.clone();
                            drop(table);
                            let mut data = vec![0; size as usize];
                            let reply_time = Instant::now();
                            match d.read_at(&mut data, offset as u64) {
                                Ok(n) => permissions::publish_read(&store, ino, |r| match r {
                                    Ok(()) => { reply.data(&data[..n]); }
                                    Err(e) => { reply.error(e); }
                                }),
                                Err(e) => { reply.error(e.raw_os_error().unwrap_or(libc::EIO)); }
                            }
                            request::record_read_stage(request::ReadStage::Reply, reply_time.elapsed());
                            return;
                        }
                    },
                    _ => {
                        reply.error(libc::EBADF);
                        return;
                    }
                }
            };
            if let Some(content) = cached {
                let reply_time = Instant::now();
                reply_read(&store, ino, content, offset, size, reply);
                request::record_read_stage(request::ReadStage::Reply, reply_time.elapsed());
                return;
            }
            if local_only {
                // #56B F2: never start a server download for a local-only path.
                reply.error(libc::ENOENT);
                return;
            }
            let Some(hydrator) = hydrator else {
                reply.error(libc::ENETDOWN);
                return;
            };
            match abandon(&cancel, &reply) {
                Abandon::Live => {}
                Abandon::Answered => return,
                Abandon::Error(error) => { let _ = reply.error(error); return; }
            }
            let worker_enqueued = Instant::now();
            network_queue.submit(Box::new(move || {
                match abandon(&cancel, &reply) {
                    Abandon::Live => {}
                    Abandon::Answered => return,
                    Abandon::Error(error) => { let _ = reply.error(error); return; }
                }
                request::hydration_started();
                let result = hydrator.hydrate_cancellable(&missing.unwrap(), &cancel);
                request::hydration_finished();
                request::record_read_stage(request::ReadStage::WorkerWait, worker_enqueued.elapsed());
                match result {
                    Ok(content) => {
                        // The worker call cannot be preempted by userspace. If
                        // the watchdog already answered, the body is dropped
                        // here instead of becoming a second reply; it is also
                        // never installed into the handle.
                        match abandon_result(&cancel, &reply) {
                            Abandon::Live => {}
                            Abandon::Answered => return,
                            Abandon::Error(error) => { let _ = reply.error(error); return; }
                        }
                        let store_wait = Instant::now();
                        let permission =
                            permissions::read_on_worker(&store, ino, permissions::Action::Read);
                        request::record_read_stage(request::ReadStage::StoreWait, store_wait.elapsed());
                        if let Err(e) = permission {
                            reply.error(e);
                            return;
                        }
                        let mut h = handles.lock().unwrap();
                        let Some(entry) = h.entries.get_mut(&fh) else {
                            reply.error(libc::EBADF);
                            return;
                        };
                        // A concurrent write may have promoted this handle to
                        // a mutable draft while hydration was in flight.
                        if matches!(&entry.content, OpenContent::Missing(_)) {
                            entry.content = OpenContent::Cached(content);
                        }
                        let current = entry.content.clone();
                        drop(h);
                        let reply_time = Instant::now();
                        match current {
                            OpenContent::Cached(c) => {
                                reply_read(&store, ino, c, offset, size, reply);
                            }
                            OpenContent::Draft(d) => {
                                let mut data = vec![0; size as usize];
                                match d.read_at(&mut data, offset as u64) {
                                    Ok(n) => permissions::publish_read(&store, ino, |r| match r {
                                        Ok(()) => { reply.data(&data[..n]); }
                                        Err(e) => { reply.error(e); }
                                    }),
                                    Err(e) => { reply.error(e.raw_os_error().unwrap_or(libc::EIO)); }
                                }
                            }
                            OpenContent::Missing(_) => { reply.error(libc::EIO); }
                        }
                        request::record_read_stage(request::ReadStage::Reply, reply_time.elapsed());
                    }
                    Err(code) => { reply.error(code); }
                }
            }));
        }));
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let deadline = request::RequestDeadline::new(request::Op::Release);
        writable::sync(self, ino, fh, writable::SyncKind::Release, reply, deadline)
    }
}

/// Issue #59: outcome of the "should this queued read still run?" check.
enum Abandon {
    /// Still live: do the work.
    Live,
    /// A competing path already claimed the single reply; drop this result.
    Answered,
    /// Expired or cancelled before starting; answer the defined error.
    Error(i32),
}
/// Check a queued task *before* it starts: an already-answered request whose
/// budget expired is an expired-task skip (no expensive work started).
fn abandon(cancel: &ReadCancellation, reply: &ReadReply) -> Abandon {
    if reply.is_answered() {
        if cancel.is_expired() {
            request::record_expired_skip();
        } else {
            reply.record_lost();
        }
        return Abandon::Answered;
    }
    match cancel.abandoned_error() {
        Some(error) => {
            request::record_expired_skip();
            Abandon::Error(error)
        }
        None => Abandon::Live,
    }
}

/// Check the result of work that already ran: a body that arrives after the
/// deadline watchdog answered is a discarded late result, never a second reply.
fn abandon_result(cancel: &ReadCancellation, reply: &ReadReply) -> Abandon {
    if reply.is_answered() {
        reply.record_lost();
        return Abandon::Answered;
    }
    match cancel.abandoned_error() {
        Some(error) => {
            request::record_expired_skip();
            Abandon::Error(error)
        }
        None => Abandon::Live,
    }
}

fn reply_read(store:&drive_core::SharedStore,ino:u64,content: Arc<ReadHandle>, offset: i64, size: u32, reply: ReadReply) {
    let mut data = vec![0; size as usize];
    match content.read_at(&mut data, offset as u64) {
        Ok(n) => permissions::publish_read(&store,ino,|r|match r{
            Ok(())=>{ reply.data(&data[..n]); }
            Err(e)=>{ reply.error(e); }
        }),
        Err(e) => { reply.error(e.raw_os_error().unwrap_or(libc::EIO)); }
    }
}
