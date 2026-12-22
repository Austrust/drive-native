//! Local filesystem metadata. No method in this module performs network I/O.
use crate::file_identity::{FileIdentitySource, PlatformFileId, StoreFileIdentity};
use crate::{Error, Node, NodeMetadata, Result, Status, Store};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

#[path = "filesystem_inodes.rs"]
mod inodes;
#[path = "filesystem_posix.rs"]
mod posix;
pub(crate) use inodes::{
    allocate_namespace_inodes, mark_inode_map_complete, mark_inode_map_incomplete,
};
pub use posix::{DirectorySlot, PosixRecord};

// Match namespace_unfinished before applying the narrower pending count (#32).
pub(crate) const PENDING_NAMESPACE_COUNT: &str = "SELECT count(*) FROM namespace_ops
    WHERE state NOT IN ('committed','superseded') AND state<>'conflict'";

#[derive(Debug, Clone, Serialize)]
pub struct FileRecord {
    pub node: Node,
    pub ino: u64,
    pub size: u64,
    pub mtime: u64,
    pub atime: u64,
    pub atime_nsec: u32,
    pub mode: u32,
    pub status: Status,
    pub unlinked: bool,
}
// Shared with the desktop count/page projection; preserve ACL and local creation precedence.
const VISIBLE_CHILDREN: &str = "n.id NOT IN (SELECT id FROM access_blocked) AND n.parent=?1 AND n.deleted=0 AND NOT EXISTS(SELECT 1 FROM nodes l JOIN local_creations c ON c.node=l.id WHERE l.parent=n.parent AND l.name=n.name AND l.id!=n.id AND l.deleted=0)";

/// Cached SQL text plus SQLite prepared statements keep directory construction
/// proportional to its visible children, not repeated parsing of ACL/shadow SQL.
/// This is a query-plan cache only: every execution reads current transaction data.
struct DirectorySql {
    identity: String,
    count: String,
    allocate: String,
    collect: String,
    /// Read-only variant of `collect` used by `directory_snapshot_read`:
    /// a NULL inode marks a child the writer has not allocated yet.
    read_collect: String,
}
fn directory_sql() -> &'static DirectorySql {
    static SQL: std::sync::OnceLock<DirectorySql> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        // Match Store::node for both the selected directory and its parent.
        // Parent metadata/body/version are irrelevant to '..', but its live
        // identity and BOTH local/remote-overlay permission edges are required.
        let identity = format!(
            "SELECT n.id,n.directory,n.parent,pi.ino FROM fs_inodes i
             JOIN nodes n ON n.id=i.node
             LEFT JOIN nodes p ON p.id=n.parent
             LEFT JOIN fs_inodes pi ON pi.node=p.id
             WHERE i.ino=?1 AND n.deleted=0 AND {visible}
               AND (n.parent IS NULL OR (p.id IS NOT NULL AND p.deleted=0 AND {parent_visible}))",
            visible = posix::not_inaccessible("n"),
            parent_visible = posix::not_inaccessible("p"),
        );
        // Short-circuit an empty ACL seed table before constructing the recursive
        // blocked set. The denied case retains the original full predicate.
        let visible = "(NOT EXISTS(SELECT 1 FROM access_denied) OR n.id NOT IN (SELECT id FROM access_blocked)) AND n.parent=?1 AND n.deleted=0 AND NOT EXISTS(SELECT 1 FROM nodes l JOIN local_creations c ON c.node=l.id WHERE l.parent=n.parent AND l.name=n.name AND l.id!=n.id AND l.deleted=0)";
        DirectorySql {
            identity,
            count: format!("SELECT count(*),coalesce(sum(length(CAST(n.name AS BLOB))),0) FROM nodes n WHERE {visible}"),
            allocate: format!("INSERT INTO fs_inodes(node) SELECT n.id FROM nodes n WHERE {visible} AND NOT EXISTS(SELECT 1 FROM fs_inodes i WHERE i.node=n.id) ORDER BY n.name,n.id"),
            collect: format!("SELECT i.ino,n.directory,n.name FROM nodes n JOIN fs_inodes i ON i.node=n.id WHERE {visible} ORDER BY n.name,n.id"),
            read_collect: format!("SELECT i.ino,n.directory,n.name FROM nodes n LEFT JOIN fs_inodes i ON i.node=n.id WHERE {visible} ORDER BY n.name,n.id"),
        }
    })
}

/// Directory enumeration never needs body state, hashes or per-file attributes.
#[derive(Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub ino: u64,
    pub directory: bool,
    pub name: String,
}
#[derive(Debug)]
pub struct DirectorySnapshot {
    pub entries: Vec<DirectoryEntry>,
    /// Owned allocation estimate (entry capacity and UTF-8 name capacity).
    pub bytes: usize,
}
#[derive(Debug, Default)]
pub struct DirectoryBuildTimings {
    pub identity_us: u64,
    pub count_us: u64,
    pub inode_allocation_us: u64,
    /// Rows the projection had to insert into `fs_inodes`. `0` means the
    /// snapshot install (or mount backfill) already allocated this directory,
    /// so its commit carries no WAL frames.
    pub inode_writes: u64,
    pub collect_us: u64,
    pub commit_us: u64,
}

/// Conservative identity of the committed authoritative namespace. Compare it
/// while holding the same Store serialization boundary as view selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryViewStamp {
    cursor: crate::status_changes::StatusCursor,
    snapshot_resets: u64,
    overflows: u64,
}

impl Store {
    /// Private initialization receipts and append-only inode allocation do not
    /// change directory names, visibility, types or existing inode identities.
    /// The journal covers nodes, local creation precedence and every dependency
    /// of access_blocked (nodes, access_denied and namespace_overlay). Production
    /// echo-inode deletion in creations/replacements accompanies those semantic
    /// writes in the SAME transaction; root inode replacement is prohibited.
    /// Any future standalone inode remap must invalidate this stamp as well.
    ///
    /// Uses the actual transactional journal, never a separately published
    /// SharedStore atomic. Open transactions, unconfirmed bulk replacement and
    /// invalid counters return an error instead of reusing old views.
    pub fn directory_view_stamp(&self) -> Result<DirectoryViewStamp> {
        let watermark = self.status_change_watermark()?;
        Ok(DirectoryViewStamp {
            cursor: watermark.cursor,
            snapshot_resets: watermark.snapshot_resets,
            overflows: watermark.overflows,
        })
    }

    /// Build one stable directory view in a single transaction. Inodes are
    /// allocated in one INSERT SELECT, without constructing FileRecords or
    /// touching cached bodies/drafts. The byte limit is checked before allocation.
    pub fn directory_snapshot(&self, ino: u64, max_bytes: usize) -> Result<DirectorySnapshot> {
        self.directory_snapshot_impl(ino, max_bytes, None)
    }
    /// Explicit opt-in measurements. Normal callers do not read a clock.
    pub fn directory_snapshot_measured(
        &self,
        ino: u64,
        max_bytes: usize,
    ) -> Result<(DirectorySnapshot, DirectoryBuildTimings)> {
        let mut timings = DirectoryBuildTimings::default();
        let snapshot = self.directory_snapshot_impl(ino, max_bytes, Some(&mut timings))?;
        Ok((snapshot, timings))
    }
    /// Read-only projection of one authoritative directory for callers that do
    /// not hold the writer lock (issue #23). Mirrors `directory_snapshot` but
    /// never allocates inodes: `Ok(None)` means the namespace is not fully
    /// mapped yet (an unmapped parent or child inode), so the caller must fall
    /// back to `directory_snapshot` under the Store lock. Callers must also
    /// re-read `SharedStore::change_state` after this call and only publish the
    /// result when the semantic token is unchanged and verified.
    pub fn directory_snapshot_read(
        &self,
        ino: u64,
        max_bytes: usize,
    ) -> Result<Option<DirectorySnapshot>> {
        let sql = directory_sql();
        let tx = self.db.unchecked_transaction()?;
        let identity = tx
            .prepare_cached(&sql.identity)?
            .query_row([sql_unsigned(ino)?], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?
                        .map(u64::try_from)
                        .transpose()
                        .map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                3,
                                rusqlite::types::Type::Integer,
                                Box::new(e),
                            )
                        })?,
                ))
            })
            .optional()?;
        let Some((id, directory, parent, mapped_parent)) = identity else {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOENT)));
        };
        if !directory {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOTDIR)));
        }
        let (count, names) = tx
            .prepare_cached(&sql.count)?
            .query_row([&id], |r| Ok((read_unsigned(r, 0)?, read_unsigned(r, 1)?)))?;
        let count =
            usize::try_from(count).map_err(|_| Error::State("directory size overflow".into()))?;
        let names =
            usize::try_from(names).map_err(|_| Error::State("directory size overflow".into()))?;
        let count = count
            .checked_add(2)
            .ok_or_else(|| Error::State("directory size overflow".into()))?;
        let bytes = count
            .checked_mul(std::mem::size_of::<DirectoryEntry>())
            .and_then(|n| n.checked_add(names))
            .and_then(|n| n.checked_add(3))
            .ok_or_else(|| Error::State("directory size overflow".into()))?;
        if bytes > max_bytes {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOMEM)));
        }
        let parent_ino = match (parent.as_deref(), mapped_parent) {
            (None, _) => 1,
            (Some(_), Some(ino)) => ino,
            (Some(_), None) => return Ok(None),
        };
        let mut entries = Vec::with_capacity(count);
        entries.push(DirectoryEntry {
            ino,
            directory: true,
            name: ".".into(),
        });
        entries.push(DirectoryEntry {
            ino: parent_ino,
            directory: true,
            name: "..".into(),
        });
        {
            let mut query = tx.prepare_cached(&sql.read_collect)?;
            let rows = query.query_map([&id], |r| {
                let ino = r.get::<_, Option<i64>>(0)?;
                Ok((ino, r.get::<_, bool>(1)?, r.get::<_, String>(2)?))
            })?;
            for row in rows {
                let (child, directory, name) = row?;
                let Some(child) = child else {
                    return Ok(None);
                };
                let child = u64::try_from(child)
                    .map_err(|_| Error::State("inode overflow".into()))?;
                entries.push(DirectoryEntry {
                    ino: child,
                    directory,
                    name,
                });
            }
        }
        let actual = entries.capacity() * std::mem::size_of::<DirectoryEntry>()
            + entries.iter().map(|e| e.name.capacity()).sum::<usize>();
        if actual > max_bytes {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOMEM)));
        }
        tx.commit()?;
        Ok(Some(DirectorySnapshot {
            entries,
            bytes: actual,
        }))
    }
    /// Lightweight check that `ino` still names a listable directory. Used by
    /// the indexed readdir continuation path instead of rebuilding the whole
    /// directory just to validate the open view.
    pub fn directory_identity(&self, ino: u64) -> Result<()> {
        let sql = directory_sql();
        let identity: Option<bool> = self
            .db
            .prepare_cached(&sql.identity)?
            .query_row([sql_unsigned(ino)?], |r| r.get::<_, bool>(1))
            .optional()?;
        match identity {
            None => Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOENT))),
            Some(false) => Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOTDIR))),
            Some(true) => Ok(()),
        }
    }
    fn directory_snapshot_impl(
        &self,
        ino: u64,
        max_bytes: usize,
        mut timings: Option<&mut DirectoryBuildTimings>,
    ) -> Result<DirectorySnapshot> {
        let mut start = timings.as_ref().map(|_| std::time::Instant::now());
        let mut elapsed = || {
            let Some(old) = start.replace(std::time::Instant::now()) else {
                return 0;
            };
            old.elapsed().as_micros().min(u64::MAX as u128) as u64
        };
        let tx = self.db.unchecked_transaction()?;
        let sql = directory_sql();
        let (id, directory, parent, mapped_parent): (String, bool, Option<String>, Option<u64>) =
            tx.prepare_cached(&sql.identity)?
                .query_row([sql_unsigned(ino)?], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, Option<i64>>(3)?
                            .map(u64::try_from)
                            .transpose()
                            .map_err(|e| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    3,
                                    rusqlite::types::Type::Integer,
                                    Box::new(e),
                                )
                            })?,
                    ))
                })?;
        if !directory {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOTDIR)));
        }
        if let Some(t) = timings.as_deref_mut() {
            t.identity_us = elapsed();
        }
        let (count, names) = tx
            .prepare_cached(&sql.count)?
            .query_row([&id], |r| Ok((read_unsigned(r, 0)?, read_unsigned(r, 1)?)))?;
        let count =
            usize::try_from(count).map_err(|_| Error::State("directory size overflow".into()))?;
        let names =
            usize::try_from(names).map_err(|_| Error::State("directory size overflow".into()))?;
        let count = count
            .checked_add(2)
            .ok_or_else(|| Error::State("directory size overflow".into()))?;
        let bytes = count
            .checked_mul(std::mem::size_of::<DirectoryEntry>())
            .and_then(|n| n.checked_add(names))
            .and_then(|n| n.checked_add(3))
            .ok_or_else(|| Error::State("directory size overflow".into()))?;
        if bytes > max_bytes {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOMEM)));
        }
        if let Some(t) = timings.as_deref_mut() {
            t.count_us = elapsed();
        }
        // Snapshot install allocates the whole namespace in its own transaction
        // (and mount initialization backfills older stores), so these statements
        // usually insert zero rows and the commit below appends no WAL frame.
        let mut inode_writes = 0u64;
        let parent_ino = match (parent.as_deref(), mapped_parent) {
            (None, _) => 1,
            (Some(_), Some(ino)) => ino,
            (Some(parent), None) => {
                inode_writes += tx.prepare_cached("INSERT INTO fs_inodes(node) SELECT ?1 WHERE NOT EXISTS(SELECT 1 FROM fs_inodes WHERE node=?1)")?.execute([parent])? as u64;
                tx.prepare_cached("SELECT ino FROM fs_inodes WHERE node=?1")?
                    .query_row([parent], |r| read_unsigned(r, 0))?
            }
        };
        inode_writes += tx.prepare_cached(&sql.allocate)?.execute([&id])? as u64;
        if let Some(t) = timings.as_deref_mut() {
            t.inode_allocation_us = elapsed();
            t.inode_writes = inode_writes;
        }
        let mut entries = Vec::with_capacity(count);
        entries.push(DirectoryEntry {
            ino,
            directory: true,
            name: ".".into(),
        });
        entries.push(DirectoryEntry {
            ino: parent_ino,
            directory: true,
            name: "..".into(),
        });
        {
            let mut query = tx.prepare_cached(&sql.collect)?;
            let rows = query.query_map([&id], |r| {
                Ok(DirectoryEntry {
                    ino: read_unsigned(r, 0)?,
                    directory: r.get(1)?,
                    name: r.get(2)?,
                })
            })?;
            for row in rows {
                entries.push(row?);
            }
        }
        let actual = entries.capacity() * std::mem::size_of::<DirectoryEntry>()
            + entries.iter().map(|e| e.name.capacity()).sum::<usize>();
        if actual > max_bytes {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::ENOMEM)));
        }
        if let Some(t) = timings.as_deref_mut() {
            t.collect_us = elapsed();
        }
        tx.commit()?;
        if let Some(t) = timings.as_deref_mut() {
            t.commit_us = elapsed();
        }
        Ok(DirectorySnapshot {
            entries,
            bytes: actual,
        })
    }
    /// Local change token for coalescing desktop notifications. This is not a
    /// server cursor; false-positive notifications after a rollback are safe.
    pub fn local_revision(&self) -> u64 {
        self.db.total_changes()
    }
    pub fn pending_namespace_operations(&self) -> Result<i64> {
        Ok(self.db.query_row(PENDING_NAMESPACE_COUNT, [], |r| r.get(0))?)
    }

    /// Directory containing durable local contents; space is local, not NAS quota.
    pub fn storage_directory(&self) -> &std::path::Path {
        &self.root
    }
    /// POSIX permissions belong to this Linux inode. They are not NAS ACL writes.
    /// An independent table prevents remote content updates resetting chmod.
    pub fn set_local_mode(&mut self, id: &str, mode: u32) -> Result<()> {
        if mode & !0o777 != 0 {
            return Err(Error::Io(std::io::Error::from_raw_os_error(libc::EINVAL)));
        }
        self.node_for_handle(id)?;
        self.db.execute("INSERT INTO local_modes(node,mode) VALUES(?1,?2) ON CONFLICT(node) DO UPDATE SET mode=excluded.mode",params![id,mode])?;
        Ok(())
    }

    pub fn ensure_fs_root(&self, id: &str) -> Result<()> {
        let root = self.node(id)?;
        if root.parent.is_some() || !root.directory {
            return Err(Error::State(
                "mount root is not the indexed directory root".into(),
            ));
        }
        // Issue #11 step 1 replacement point: the kernel-facing root probe now
        // goes through the platform identity contract. On Linux this delegates
        // to the same `fs_inodes` read; step 2 persists the platform id.
        let existing = StoreFileIdentity::new(self).node_for_id(PlatformFileId::ROOT)?;
        if existing.as_deref().is_some_and(|n| n != id) {
            return Err(Error::State("mount root identity changed".into()));
        }
        if existing.is_none() {
            // Step 2 replacement point: id pinning/allocation moves behind the
            // platform FileIdentity adapter together with the v30 table.
            self.db
                .execute("INSERT INTO fs_inodes(ino,node) VALUES(1,?1)", [id])?;
        }
        let actual: i64 =
            self.db
                .query_row("SELECT ino FROM fs_inodes WHERE node=?1", [id], |r| {
                    r.get(0)
                })?;
        if actual != 1 {
            return Err(Error::State("root inode was not initialized first".into()));
        }
        Ok(())
    }
    pub fn metadata(&self, id: &str) -> Result<Option<NodeMetadata>> {
        Ok(self
            .db
            .query_row(
                "SELECT size,mtime,mode FROM node_metadata WHERE node=?1",
                [id],
                |r| {
                    Ok(NodeMetadata {
                        size: read_unsigned(r, 0)?,
                        mtime: read_unsigned(r, 1)?,
                        mode: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }
    pub fn record(&self, id: &str) -> Result<FileRecord> {
        self.record_impl(id, false)
    }
    pub fn record_for_handle(&self, id: &str) -> Result<FileRecord> {
        self.record_impl(id, true)
    }
    fn record_impl(&self, id: &str, orphan: bool) -> Result<FileRecord> {
        let node = if orphan {
            self.node_for_handle(id)?
        } else {
            self.node(id)?
        };
        let initialized: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM fs_inodes WHERE ino=1)",
            [],
            |r| r.get(0),
        )?;
        if !initialized {
            return Err(Error::State("filesystem root not initialized".into()));
        }
        // INSERT OR IGNORE still advances AUTOINCREMENT and fsyncs the WAL.
        // Existing inode queries must remain read-only, including getattr.
        let existing = self
            .db
            .query_row("SELECT ino FROM fs_inodes WHERE node=?1", [id], |r| {
                read_unsigned(r, 0)
            })
            .optional()?;
        let ino = match existing {
            Some(ino) => ino,
            None => {
                self.db
                    .execute("INSERT INTO fs_inodes(node) VALUES(?1)", [id])?;
                u64::try_from(self.db.last_insert_rowid())
                    .map_err(|_| Error::State("invalid inode".into()))?
            }
        };
        let meta = node.metadata.clone().unwrap_or(NodeMetadata {
            size: 0,
            mtime: 0,
            mode: if node.directory { 0o755 } else { 0o644 },
        });
        let (blob, dirty): (Option<String>, bool) = self.db.query_row(
            "SELECT COALESCE(dirty_blob,blob),dirty_blob IS NOT NULL FROM nodes WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if blob.is_none() && node.metadata.is_none() && !node.directory {
            return Err(Error::State(
                "file metadata missing; native snapshot recovery required".into(),
            ));
        }
        let mut size = meta.size;
        let mut mtime = meta.mtime;
        if let Some(blob) = blob {
            let stat = std::fs::metadata(self.root.join("blobs").join(blob))?;
            size = stat.len();
            // A pending rename alone does not change the cached file's mtime.
            if dirty {
                mtime = stat
                    .modified()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
            }
        }
        if let Some(draft) = self.open_dirty_draft(id)? {
            size = draft.size()?;
            mtime = draft.mtime()?;
        }
        let mode = self
            .db
            .query_row("SELECT mode FROM local_modes WHERE node=?1", [id], |r| {
                r.get::<_, u32>(0)
            })
            .optional()?
            .unwrap_or(meta.mode & 0o777);
        let (atime, atime_nsec) = self.local_atime(id, mtime)?;
        Ok(FileRecord {
            node,
            ino,
            size,
            mtime,
            atime,
            atime_nsec,
            mode,
            status: self.status(id)?,
            unlinked: self.locally_unlinked(id)?,
        })
    }
    /// Issue #11 step 1 keeps this u64 entry point direct: the FUSE
    /// getattr/read path must keep its exact SQL count and error shape, so it
    /// moves behind `FileIdentitySource` only in step 2 (v30 + Windows adapter).
    pub fn record_by_inode(&self, ino: u64) -> Result<FileRecord> {
        let id: String = self.db.query_row(
            "SELECT node FROM fs_inodes WHERE ino=?1",
            [sql_unsigned(ino)?],
            |r| r.get(0),
        )?;
        self.record_for_handle(&id)
    }
    pub fn children(&self, parent: &str) -> Result<Vec<FileRecord>> {
        if !self.node(parent)?.directory {
            return Err(Error::State("not a directory".into()));
        }
        let mut q = self
            .db
            .prepare("SELECT n.id FROM nodes n WHERE n.id NOT IN (SELECT id FROM access_blocked) AND n.parent=?1 AND n.deleted=0 AND NOT EXISTS(SELECT 1 FROM nodes l JOIN local_creations c ON c.node=l.id WHERE l.parent=n.parent AND l.name=n.name AND l.id!=n.id AND l.deleted=0) ORDER BY n.name,n.id")?;
        let ids = q
            .query_map([parent], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let tx = self.db.unchecked_transaction()?;
        let records = ids
            .iter()
            .map(|id| self.record(id))
            .collect::<Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(records)
    }
    /// Desktop aggregation needs node metadata, never inode allocation or body handles.
    pub fn child_nodes(&self, parent: &str) -> Result<Vec<Node>> {
        self.child_nodes_page(parent, 0, usize::MAX)
    }
    /// Local metadata only: paginate before constructing nodes. No inode or body IO.
    /// Pages reflect the current store state, not a stable cross-request snapshot.
    pub fn child_nodes_page(&self, parent: &str, offset: usize, limit: usize) -> Result<Vec<Node>> {
        if !self.node(parent)?.directory {
            return Err(Error::State("not a directory".into()));
        }
        let sql = format!(
            "SELECT n.id FROM nodes n WHERE {VISIBLE_CHILDREN} ORDER BY n.name,n.id LIMIT ?2 OFFSET ?3"
        );
        let mut q = self.db.prepare(&sql)?;
        let ids = q
            .query_map(
                params![
                    parent,
                    i64::try_from(limit).unwrap_or(i64::MAX),
                    i64::try_from(offset).unwrap_or(i64::MAX)
                ],
                |r| r.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.iter().map(|id| self.node(id)).collect()
    }
    /// Count the same visible set used by child_nodes_page, including local shadows.
    pub fn child_node_count(&self, parent: &str) -> Result<usize> {
        if !self.node(parent)?.directory {
            return Err(Error::State("not a directory".into()));
        }
        let sql = format!("SELECT count(*) FROM nodes n WHERE {VISIBLE_CHILDREN}");
        let count: i64 = self.db.query_row(&sql, [parent], |r| r.get(0))?;
        usize::try_from(count).map_err(|_| Error::State("invalid child count".into()))
    }
    pub fn lookup(&self, parent: &str, name: &str) -> Result<FileRecord> {
        self.record(&self.lookup_node(parent, name)?.id)
    }
    pub fn lookup_node(&self, parent: &str, name: &str) -> Result<Node> {
        let mut q = self
            .db
            .prepare("SELECT n.id FROM nodes n WHERE n.parent=?1 AND n.name=?2 AND n.deleted=0 AND NOT EXISTS(SELECT 1 FROM nodes l JOIN local_creations c ON c.node=l.id WHERE l.parent=n.parent AND l.name=n.name AND l.id!=n.id AND l.deleted=0)")?;
        let ids = q
            .query_map(params![parent, name], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if ids.len() > 1 {
            // Denied duplicates are invisible: the old closure-filtered query
            // simply did not return them. Keep that contract while taking the
            // ancestor walk instead of materializing the whole blocked closure.
            let mut visible = Vec::new();
            for id in &ids {
                if !self.is_inaccessible(id)? {
                    visible.push(id.clone());
                }
            }
            if visible.len() > 1 {
                return Err(Error::State(
                    "ambiguous namespace; recovery required".into(),
                ));
            }
            return match visible.first() {
                Some(id) => self.node(id),
                None => Err(rusqlite::Error::QueryReturnedNoRows.into()),
            };
        }
        let id = ids.first().ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        self.node(id)
    }
}

const UPSERT_METADATA: &str = "INSERT INTO node_metadata(node,size,mtime,mode) VALUES(?1,?2,?3,?4) ON CONFLICT(node) DO UPDATE SET size=excluded.size,mtime=excluded.mtime,mode=excluded.mode";
const DELETE_METADATA: &str = "DELETE FROM node_metadata WHERE node=?1";

fn checked_metadata(m: &NodeMetadata) -> Result<(i64, i64, u32)> {
    if m.mode & !0o777 != 0 {
        return Err(Error::State("unsupported filesystem mode bits".into()));
    }
    Ok((sql_unsigned(m.size)?, sql_unsigned(m.mtime)?, m.mode))
}

pub(crate) fn write_metadata(tx: &rusqlite::Transaction<'_>, n: &Node) -> Result<()> {
    if let Some(m) = &n.metadata {
        let (size, mtime, mode) = checked_metadata(m)?;
        tx.execute(UPSERT_METADATA, params![n.id, size, mtime, mode])?;
    } else {
        tx.execute(DELETE_METADATA, [&n.id])?;
    }
    Ok(())
}

/// Snapshot-local statements. Preparing an UPSERT also compiles its triggers;
/// reuse that program across rows, without retaining it across transactions.
pub(crate) struct SnapshotMetadataWriter<'db> {
    upsert: rusqlite::Statement<'db>,
    delete: rusqlite::Statement<'db>,
}
impl<'db> SnapshotMetadataWriter<'db> {
    pub(crate) fn new(db: &'db rusqlite::Connection) -> Result<Self> {
        Ok(Self {
            upsert: db.prepare(UPSERT_METADATA)?,
            delete: db.prepare(DELETE_METADATA)?,
        })
    }
    pub(crate) fn write(&mut self, n: &Node) -> Result<()> {
        if let Some(m) = &n.metadata {
            let (size, mtime, mode) = checked_metadata(m)?;
            self.upsert.execute(params![n.id, size, mtime, mode])?;
        } else {
            self.delete.execute([&n.id])?;
        }
        Ok(())
    }
}

pub(crate) fn read_unsigned(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    value
        .try_into()
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}
fn sql_unsigned(value: u64) -> Result<i64> {
    value
        .try_into()
        .map_err(|_| Error::State("filesystem integer exceeds SQLite signed range".into()))
}

#[cfg(test)]
#[path = "filesystem_directory_stamp_tests.rs"]
mod directory_stamp_tests;
#[cfg(test)]
#[path = "filesystem_posix_tests.rs"]
mod posix_tests;

#[cfg(test)]
#[path = "filesystem_directory_scale_tests.rs"]
mod directory_scale_tests;
