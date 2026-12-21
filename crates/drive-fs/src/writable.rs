use super::*;
use drive_core::drafts::DraftHandle;
use fuser::{ReplyWrite, TimeOrNow};
use std::time::SystemTime;

fn content(
    store: &Store,
    ino: u64,
    preview_error: i32,
) -> drive_core::Result<(String, OpenContent)> {
    let record = preview::authoritative(store, ino, preview_error)?;
    if record.node.directory {
        return Err(Error::Io(std::io::Error::from_raw_os_error(libc::EISDIR)));
    }
    if let Some(d) = store.open_dirty_draft(&record.node.id)? {
        return Ok((record.node.id, OpenContent::Draft(Arc::new(d))));
    }
    let body = match store.open_cached(&record.node.id) {
        Ok(h) => OpenContent::Cached(Arc::new(h)),
        Err(Error::Offline) => OpenContent::Missing(record.node.clone()),
        Err(e) => return Err(e),
    };
    Ok((record.node.id, body))
}
fn draft(
    store: &Arc<drive_core::SharedStore>,
    handles: &Arc<Mutex<Handles>>,
    updates: &Arc<Mutex<()>>,
    hydrator: &Option<Arc<dyn Hydrator>>,
    id: &str,
    body: OpenContent,
    empty: bool,
    action: permissions::Action,
) -> Result<Arc<DraftHandle>, i32> {
    // Preparing a timestamp edit changes no content. Its local authorization
    // is Setattr; the eventual full-body upload retains its WriteContent gate.
    permissions::node(&store.lock().unwrap(), id, action).map_err(|e|errno(&e))?;
    if let OpenContent::Draft(d) = body {
        return Ok(d);
    }
    let (base, source) = match body {
        OpenContent::Cached(c) => (c.version().to_owned(), Some(c)),
        OpenContent::Missing(n) if empty => (n.version, None),
        OpenContent::Missing(n) => {
            let c = hydrator.as_ref().ok_or(libc::ENETDOWN)?.hydrate(&n)?;
            (c.version().to_owned(), Some(c))
        }
        OpenContent::Draft(_) => unreachable!(),
    };
    let _update = updates.lock().unwrap();
    let d = { let mut s=store.lock().unwrap();
        permissions::node(&s,id,action).map_err(|e|errno(&e))?;
        Arc::new(s.begin_draft(id, &base, if empty { None } else { source.as_deref() }).map_err(|e|errno(&e))?) };
    let candidates: Vec<_> = {
        let h = handles.lock().unwrap();
        h.entries
            .iter()
            .filter(|(_, h)| h.node == id)
            .map(|(fh, h)| (*fh, h.content.clone()))
            .collect()
    };
    let matching: Vec<_> = {
        let s = store.lock().unwrap();
        candidates
            .iter()
            .filter_map(|(fh, content)| {
                let matches = match content {
                    OpenContent::Cached(c) => s
                        .equivalent_content_version(id, c.version())
                        .is_ok_and(|v| v == d.version),
                    OpenContent::Missing(n) => s
                        .equivalent_content_version(id, &n.version)
                        .is_ok_and(|v| v == d.version),
                    OpenContent::Draft(old) => old.token == d.token,
                };
                matches.then_some(*fh)
            })
            .collect()
    };
    let mut h = handles.lock().unwrap();
    for fh in matching {
        if let Some(entry) = h.entries.get_mut(&fh) {
            entry.content = OpenContent::Draft(d.clone());
        }
    }
    Ok(d)
}
pub(super) fn open(
    fs: &mut CacheFilesystem,
    ino: u64,
    flags: i32,
    reply: ReplyOpen,
    deadline: request::RequestDeadline,
    local_only: bool,
) {
    let writable = flags & libc::O_ACCMODE != libc::O_RDONLY;
    if (writable || flags & libc::O_TRUNC != 0) && !fs.writable {
        reply.error(libc::EROFS);
        return;
    }
    if flags & libc::O_TRUNC != 0 && !writable {
        reply.error(libc::EACCES);
        return;
    }
    let store = fs.store.clone();
    let handles = fs.handles.clone();
    let updates = fs.handle_updates.clone();
    let hydrator = fs.hydrator.clone();
    fs.queue.submit(Box::new(move || {
        let _deadline = deadline;
        let result = {
            let s = store.lock().unwrap();
            (|| { permissions::inode(&s,ino,if writable {permissions::Action::WriteContent}else{permissions::Action::Read})?;
                if flags & libc::O_ACCMODE == libc::O_RDWR {permissions::inode(&s,ino,permissions::Action::Read)?;}
                content(&s, ino, if writable { libc::EROFS } else { libc::EAGAIN }) })()
        };
        let (id, mut body) = match result {
            Ok(r) => r,
            Err(e) => {
                reply.error(errno(&e));
                return;
            }
        };
        if local_only && matches!(body, OpenContent::Missing(_)) {
            // #56B F2: local-only content is never fetched from the server.
            reply.error(libc::ENOENT);
            return;
        }
        if flags & libc::O_TRUNC != 0 {
            match draft(&store, &handles, &updates, &hydrator, &id, body, true, permissions::Action::WriteContent) {
                Ok(d) => {
                    let result={let mut s=store.lock().unwrap();permissions::node(&s,&id,permissions::Action::WriteContent).and_then(|_|s.draft_truncate(&d,0))};
                    if let Err(e) = result {
                        reply.error(errno(&e));
                        return;
                    }
                    body = OpenContent::Draft(d)
                }
                Err(e) => {
                    reply.error(e);
                    return;
                }
            }
        }
        let _update = updates.lock().unwrap();
        let refreshed = (|| -> drive_core::Result<()> {
            let s = store.lock().unwrap();
            s.node(&id)?;
            permissions::node(&s,&id,if writable{permissions::Action::WriteContent}else{permissions::Action::Read})?;
            let base = match &body {
                OpenContent::Cached(c) => Some(c.version()),
                OpenContent::Missing(n) => Some(n.version.as_str()),
                OpenContent::Draft(_) => None,
            };
            if let Some(base) = base {
                if let Some(d) = s.open_draft_for_version(&id, base)? {
                    body = OpenContent::Draft(Arc::new(d));
                }
            }
            let _ = s.note_cache_use(&id);
            Ok(())
        })();
        if let Err(e) = refreshed {
            reply.error(errno(&e));
            return;
        }
        let mut h = handles.lock().unwrap();
        if h.entries.len() >= 65536 || h.next == u64::MAX {
            reply.error(libc::EMFILE);
            return;
        }
        let fh = h.next;
        h.next += 1;
        h.entries.insert(
            fh,
            Handle {
                ino,
                node: id,
                flags,
                content: body,
            },
        );
        reply.opened(fh, fuser::consts::FOPEN_DIRECT_IO);
    }));
}
pub(super) fn write(
    fs: &mut CacheFilesystem,
    ino: u64,
    fh: u64,
    offset: i64,
    bytes: &[u8],
    reply: ReplyWrite,
    deadline: request::RequestDeadline,
) {
    if !fs.writable {
        reply.error(libc::EROFS);
        return;
    }
    if offset < 0 || bytes.len() > 1024 * 1024 {
        reply.error(libc::EINVAL);
        return;
    }
    let store = fs.store.clone();
    let handles = fs.handles.clone();
    let updates = fs.handle_updates.clone();
    let hydrator = fs.hydrator.clone();
    let network = fs.network_queue.clone();
    let data = bytes.to_vec();
    let notify = fs.notify.clone();
    fs.queue.submit(Box::new(move || {
        let (id, body, flags) = {
            let h = handles.lock().unwrap();
            match h.entries.get(&fh) {
                Some(h) if h.ino == ino => (h.node.clone(), h.content.clone(), h.flags),
                _ => {
                    reply.error(libc::EBADF);
                    return;
                }
            }
        };
        if flags & libc::O_ACCMODE == libc::O_RDONLY {
            reply.error(libc::EBADF);
            return;
        }
        let missing = matches!(body, OpenContent::Missing(_));
        // Issue #24: make write-path queueing and store-lock footprint visible.
        let queued = diagnostics::span(diagnostics::Stage::WriteQueue);
        let job: Job = Box::new(move || {
            let _deadline = deadline;
            drop(queued);
            let result =
                draft(&store, &handles, &updates, &hydrator, &id, body, false, permissions::Action::WriteContent).and_then(|d| {
                    let wait = diagnostics::span(diagnostics::Stage::WriteStoreWait);
                    let mut s=store.lock().unwrap();
                    drop(wait);
                    let hold = diagnostics::span(diagnostics::Stage::WriteHold);
                    permissions::node(&s,&id,permissions::Action::WriteContent).map_err(|e|errno(&e))?;
                    let written = s.draft_write(&d, offset as u64, &data, flags & libc::O_APPEND != 0)
                        .map_err(|e| errno(&e))?;
                    drop(hold);
                    Ok(written)
                });
            match result {
                Ok(n) => {
                    notify.invalidate_inode(ino);
                    reply.written(n as u32)
                }
                Err(e) => reply.error(e),
            }
        });
        if missing { network.submit(job) } else { job() }
    }));
}
enum SyncRoute {
    // A removed handle is owned by the queued release, including queue rejection.
    Immutable(Option<Handle>),
    Metadata,
    Invalid,
}
fn sync_route(handles: &mut Handles, ino: u64, fh: u64, release: bool) -> SyncRoute {
    match handles.entries.get(&fh) {
        Some(handle) if handle.ino == ino => {
            if handle.flags & libc::O_ACCMODE == libc::O_RDONLY
                && matches!(handle.content, OpenContent::Cached(_))
            {
                // Classification and ownership transfer share the handle-table
                // lock used by promotion. Never re-read it on the read queue.
                SyncRoute::Immutable(if release {
                    handles.entries.remove(&fh)
                } else {
                    None
                })
            } else {
                SyncRoute::Metadata
            }
        }
        _ => SyncRoute::Invalid,
    }
}

struct ReleaseCleanup {
    handles: Arc<Mutex<Handles>>,
    ino: u64,
    fh: u64,
}
impl Drop for ReleaseCleanup {
    fn drop(&mut self) {
        let removed = {
            let mut handles = self.handles.lock().unwrap();
            if handles
                .entries
                .get(&self.fh)
                .is_some_and(|h| h.ino == self.ino)
            {
                handles.entries.remove(&self.fh)
            } else {
                None
            }
        };
        // Drop local content references outside the table lock; never take Store.
        drop(removed);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncKind {
    Flush,
    Fsync,
    Release,
}

pub(super) fn sync(
    fs: &mut CacheFilesystem,
    ino: u64,
    fh: u64,
    kind: SyncKind,
    reply: ReplyEmpty,
    deadline: request::RequestDeadline,
) {
    let release = kind == SyncKind::Release;
    let route = sync_route(&mut fs.handles.lock().unwrap(), ino, fh, release);
    match route {
        SyncRoute::Immutable(None) => {
            // This read-only handle has no local writes to checkpoint. A later
            // promotion cannot retroactively change the captured flush/fsync.
            reply.ok();
            return;
        }
        SyncRoute::Immutable(Some(handle)) => {
            fs.read_queue.submit(Box::new(move || {
                let _deadline = deadline;
                drop(handle);
                reply.ok();
            }));
            return;
        }
        SyncRoute::Invalid => {
            reply.error(libc::EBADF);
            return;
        }
        SyncRoute::Metadata => {}
    }
    // Issue #56B: checkpointing a `local_only` file still snapshots the local
    // bytes, but the resulting upload operation is dropped right away.
    let local_only = fs.local_only_inode(ino);
    let exclusion = fs.exclusion.clone();
    let store = fs.store.clone();
    let handles = fs.handles.clone();
    let hydrator = fs.hydrator.clone();
    let notify = fs.notify.clone();
    // The slow path must observe any promotion when it actually executes.
    // Its cleanup also runs if the metadata queue rejects the release job.
    let cleanup = release.then(|| ReleaseCleanup {
        handles: handles.clone(),
        ino,
        fh,
    });
    fs.queue.submit(Box::new(move || {
        let _deadline = deadline;
        let snapshot = {
            let h = handles.lock().unwrap();
            match h.entries.get(&fh) {
                Some(h) if h.ino == ino => Some((h.flags, h.content.clone())),
                _ => None,
            }
        };
        let result = match snapshot {
            Some((flags, OpenContent::Draft(d))) if flags & libc::O_ACCMODE != libc::O_RDONLY => {
                // FLUSH also arrives on close(dup(fd)), e.g. a shell
                // setting up redirection before its first write. Persist the
                // working file, but defer an empty O_TRUNC publication until
                // explicit fsync or final release. Both still checkpoint.
                if kind == SyncKind::Flush && flags & libc::O_TRUNC != 0 && matches!(d.size(), Ok(0)) {
                    match d.sync_working_file() {
                        Ok(()) => reply.ok(),
                        Err(e) => reply.error(e.raw_os_error().unwrap_or(libc::EIO)),
                    }
                    return;
                }
                let total = diagnostics::span(diagnostics::Stage::CheckpointTotal);
                // The working-file fsync runs outside the store lock; only the
                // snapshot copy and the draft-row advance stay inside it.
                let result = drive_core::drafts::checkpoint_draft_shared(&store, &d)
                    .map_err(|e| errno(&e))
                    .and_then(|_| {
                        let mut s = store.lock().unwrap();
                        s.creation_saved(&d.node).map_err(|e| errno(&e))?;
                        // Newly created local-only nodes are not in the committed
                        // index yet; the session mark covers that window.
                        let node_local_only = local_only
                            || exclusion
                                .as_ref()
                                .is_some_and(|state| state.is_local_only_node(&d.node));
                        if node_local_only {
                            s.quiesce_local_only_nodes(std::slice::from_ref(&d.node))
                                .map_err(|e| errno(&e))?;
                        }
                        Ok(())
                    });
                if local_only || exclusion.as_ref().is_some_and(|state| state.is_local_only_node(&d.node)) {
                    if let Some(state) = &exclusion {
                        state.mark_local_only_node(&d.node);
                    }
                }
                drop(total);
                result
            }
            Some((_, OpenContent::Draft(d))) => store
                .lock()
                .unwrap()
                .creation_saved(&d.node)
                .map_err(|e| errno(&e)),
            Some(_) => Ok(()),
            None => Err(libc::EBADF),
        };
        drop(cleanup);
        match result {
            Ok(()) => {
                if let Some(h) = hydrator {
                    h.local_saved()
                }
                notify.invalidate_inode(ino);
                reply.ok()
            }
            Err(e) => reply.error(e),
        }
    }));
}

#[cfg(test)]
#[path = "sync_routing_tests.rs"]
mod sync_routing_tests;
#[path = "timestamp_setattr.rs"]
mod timestamp_setattr;
#[allow(clippy::too_many_arguments)]
pub(super) fn setattr(
    fs: &mut CacheFilesystem,
    ino: u64,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    size: Option<u64>,
    atime: Option<TimeOrNow>,
    mtime: Option<TimeOrNow>,
    _ctime: Option<SystemTime>,
    fh: Option<u64>,
    _crtime: Option<SystemTime>,
    _chgtime: Option<SystemTime>,
    _bkuptime: Option<SystemTime>,
    flags: Option<u32>,
    reply: ReplyAttr,
    deadline: request::RequestDeadline,
) {
    if !fs.writable {
        reply.error(libc::EROFS);
        return;
    }
    // This mount belongs to one ordinary user. Restoring the same owner is
    // idempotent; never acknowledge a request to transfer ownership.
    if uid.is_some_and(|v| v != fs.uid) || gid.is_some_and(|v| v != fs.gid) {
        reply.error(libc::EPERM);
        return;
    }
    if flags.is_some() || mode.is_some_and(|v| v & !(0o777 | libc::S_IFMT) != 0) {
        reply.error(libc::EOPNOTSUPP);
        return;
    }
    if atime.is_some() || mtime.is_some() {
        // Validate the whole supported request before starting any local edit.
        if mode.is_some() || size.is_some() {
            reply.error(libc::EOPNOTSUPP);
        } else {
            timestamp_setattr::set_times(fs, ino, fh, atime, mtime, reply, deadline);
        }
        return;
    }
    let Some(size) = size else {
        let store = fs.store.clone();
        let handles = fs.handles.clone();
        let notify = fs.notify.clone();
        let (uid, gid) = (fs.uid, fs.gid);
        fs.queue.submit(Box::new(move || {
            let _deadline = deadline;
            if let Some(fh) = fh {
                if !handles
                    .lock()
                    .unwrap()
                    .entries
                    .get(&fh)
                    .is_some_and(|h| h.ino == ino)
                {
                    reply.error(libc::EBADF);
                    return;
                }
            }
            let result = (|| -> drive_core::Result<_> {
                let mut s = store.lock().unwrap();
                let record = preview::authoritative(&s, ino, libc::EROFS)?;
                permissions::node(&s,&record.node.id,permissions::Action::Setattr)?;
                if let Some(mode) = mode {
                    s.set_local_mode(&record.node.id, mode & 0o777)?;
                }
                s.record_by_inode(ino)
            })();
            match result {
                Ok(record) => {
                    notify.invalidate_inode(record.ino);
                    reply.attr(&TTL, &attr(&record, uid, gid))
                }
                Err(e) => reply.error(errno(&e)),
            }
        }));
        return;
    };
    // Combined chmod + truncate is not emitted by the supported Linux calls;
    // reject before touching contents instead of partially applying attributes.
    if mode.is_some() {
        reply.error(libc::EOPNOTSUPP);
        return;
    }
    let store = fs.store.clone();
    let handles = fs.handles.clone();
    let hydrator = fs.hydrator.clone();
    let network = fs.network_queue.clone();
    let notify = fs.notify.clone();
    let (uid, gid) = (fs.uid, fs.gid);
    let updates = fs.handle_updates.clone();
    // Issue #56B: computed before the queue closure so it captures plain values
    // instead of borrowing the filesystem reference.
    let local_only = fs.local_only_inode(ino);
    let exclusion = fs.exclusion.clone();
    fs.queue.submit(Box::new(move || {
        let resolved = if let Some(fh) = fh {
            let h = handles.lock().unwrap();
            match h.entries.get(&fh) {
                Some(h) if h.ino == ino && h.flags & libc::O_ACCMODE != libc::O_RDONLY => {
                    Ok((h.node.clone(), h.content.clone()))
                }
                _ => Err(Error::Io(std::io::Error::from_raw_os_error(libc::EBADF))),
            }
        } else {
            content(&store.lock().unwrap(), ino, libc::EROFS)
        };
        let (id, body) = match resolved {
            Ok(v) => v,
            Err(e) => {
                reply.error(errno(&e));
                return;
            }
        };
        let missing = matches!(body, OpenContent::Missing(_)) && size != 0;
        let job: Job = Box::new(move || {
            let _deadline = deadline;
            let result = draft(&store, &handles, &updates, &hydrator, &id, body, size == 0, permissions::Action::WriteContent)
                .and_then(|d| {
                    {
                        let mut s = store.lock().unwrap();
                        permissions::node(&s,&id,permissions::Action::WriteContent).map_err(|e|errno(&e))?;
                        s.draft_truncate(&d, size).map_err(|e| errno(&e))?;
                    }
                    // Path-based truncate has no later file-handle fsync/release
                    // callback, so it checkpoints here; the fsync barrier no
                    // longer holds the store lock (#24).
                    if fh.is_none() {
                        let total = diagnostics::span(diagnostics::Stage::CheckpointTotal);
                        drive_core::drafts::checkpoint_draft_shared(&store, &d)
                            .map_err(|e| errno(&e))?;
                        drop(total);
                        store
                            .lock()
                            .unwrap()
                            .creation_saved(&d.node)
                            .map_err(|e| errno(&e))?;
                        let node_local_only = local_only
                            || exclusion
                                .as_ref()
                                .is_some_and(|state| state.is_local_only_node(&d.node));
                        if node_local_only {
                            store
                                .lock()
                                .unwrap()
                                .quiesce_local_only_nodes(std::slice::from_ref(&d.node))
                                .map_err(|e| errno(&e))?;
                            if let Some(state) = &exclusion {
                                state.mark_local_only_node(&d.node);
                            }
                        }
                    }
                    store
                        .lock()
                        .unwrap()
                        .record_for_handle(&id)
                        .map_err(|e| errno(&e))
                });
            match result {
                Ok(record) => {
                    if let Some(h) = hydrator {
                        h.local_saved()
                    }
                    notify.invalidate_inode(record.ino);
                    reply.attr(&TTL, &attr(&record, uid, gid))
                }
                Err(e) => reply.error(e),
            }
        });
        if missing { network.submit(job) } else { job() }
    }));
}

pub(super) fn create(
    fs: &mut CacheFilesystem,
    parent: u64,
    name: &OsStr,
    mode: u32,
    umask: u32,
    flags: i32,
    reply: fuser::ReplyCreate,
    deadline: request::RequestDeadline,
) {
    if !fs.writable {
        reply.error(libc::EROFS);
        return;
    }
    let Some(name) = name.to_str().map(str::to_owned) else {
        reply.error(libc::EINVAL);
        return;
    };
    // Issue #56B: a local_only target is still created on the local view; its
    // upload operation and creation intent are dropped before any scheduler
    // wakeup, and the node is marked so the defense skips it.
    let local_only = fs.local_only_child(parent, &name, false);
    let exclusion = fs.exclusion.clone();
    let store = fs.store.clone();
    let handles = fs.handles.clone();
    let notify = fs.notify.clone();
    let (uid, gid) = (fs.uid, fs.gid);
    let updates = fs.handle_updates.clone();
    fs.queue.submit(Box::new(move || {
        let _deadline = deadline;
        let _update = updates.lock().unwrap();
        {
            let h = handles.lock().unwrap();
            if h.entries.len() >= 65536 || h.next == u64::MAX {
                reply.error(libc::EMFILE);
                return;
            }
        }
        let result = (|| -> drive_core::Result<_> {
            let mut s = store.lock().unwrap();
            let parent = preview::authoritative(&s, parent, libc::EROFS)?;
            permissions::node(&s,&parent.node.id,permissions::Action::CreateFile)?;
            let n = s.create_local_file(&parent.node.id, &name, mode & !umask)?;
            let source = s.open_cached(&n.id)?;
            let draft = Arc::new(s.begin_draft(&n.id, &n.version, Some(&source))?);
            if local_only {
                s.quiesce_local_only_nodes(std::slice::from_ref(&n.id))?;
            }
            let record = s.record(&n.id)?;
            drop(s);
            if local_only {
                if let Some(state) = &exclusion {
                    state.mark_local_only_node(&n.id);
                }
            }
            Ok((record, draft))
        })();
        match result {
            Ok((record, draft)) => {
                let mut h = handles.lock().unwrap();
                let fh = h.next;
                h.next += 1;
                h.entries.insert(
                    fh,
                    Handle {
                        ino: record.ino,
                        node: record.node.id.clone(),
                        flags,
                        content: OpenContent::Draft(draft),
                    },
                );
                notify.invalidate_entry(parent, &name);
                notify.invalidate_inode(parent);
                notify.invalidate_inode(record.ino);
                reply.created(
                    &TTL,
                    &attr(&record, uid, gid),
                    0,
                    fh,
                    fuser::consts::FOPEN_DIRECT_IO,
                )
            }
            Err(e) => reply.error(errno(&e)),
        }
    }));
}
