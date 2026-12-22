use drive_core::{download_jobs::*, *};
use drive_core::task_control::SyncMode;
fn node(version: &str) -> Node {
    Node {
        id: "file".into(),
        parent: Some("root".into()),
        name: "A.doc".into(),
        version: version.into(),
        directory: false,
        metadata: None,
    }
}
fn root() -> Node {
    Node {
        id: "root".into(),
        parent: None,
        name: "root".into(),
        version: "v1".into(),
        directory: true,
        metadata: None,
    }
}
fn ticket(version: &str) -> DownloadTicket {
    DownloadTicket {
        id: "file".into(),
        version: version.into(),
    }
}
fn fixture() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::open(d.path()).unwrap();
    s.install_remote_snapshot(&[root(), node("v1")], "c1", "server")
        .unwrap();
    (d, s)
}

#[test]
fn full_sync_persists_across_restart_and_keeps_user_pins_independent() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path()).unwrap();
    assert!(s.set_sync_mode("root", SyncMode::Full).is_err());
    s.install_remote_snapshot(&[root(), node("v1")], "c1", "server").unwrap();
    assert_eq!(s.sync_mode().unwrap(), SyncMode::OnDemand);
    assert!(s.downloads_needed().unwrap().is_empty());
    assert!(s.set_sync_mode("file", SyncMode::Full).is_err());
    s.set_sync_mode("root", SyncMode::Full).unwrap();
    assert!(!s.is_pinned("file").unwrap());
    assert_eq!(s.downloads_needed().unwrap()[0].id, "file");
    drop(s);

    let mut s = Store::open(dir.path()).unwrap();
    assert_eq!(s.sync_mode().unwrap(), SyncMode::Full);
    assert!(s.wants_background_download(&ticket("v1")).unwrap());
    s.pin("file", true).unwrap();
    s.set_sync_mode("root", SyncMode::OnDemand).unwrap();
    assert!(s.is_pinned("file").unwrap());
    assert_eq!(s.downloads_needed().unwrap().len(), 1);
    s.pin("root", true).unwrap();
    s.set_sync_mode("root", SyncMode::Full).unwrap();
    s.pin("file", false).unwrap();
    s.set_sync_mode("root", SyncMode::OnDemand).unwrap();
    assert!(s.is_pinned("root").unwrap());
    s.pin("root", false).unwrap();
    assert!(!s.wants_background_download(&ticket("v1")).unwrap());
    drop(s);
    let s = Store::open(dir.path()).unwrap();
    assert_eq!(s.sync_mode().unwrap(), SyncMode::OnDemand);
    assert!(s.downloads_needed().unwrap().is_empty());
}

#[test]
fn full_sync_protects_existing_and_new_bodies_from_release_and_budget_eviction() {
    let (_dir, mut s) = fixture();
    s.ensure_fs_root("root").unwrap();
    s.set_cache_limit(1).unwrap();
    s.publish_download(&ticket("v1"), b"old", &sha256(b"old")).unwrap();
    s.begin_cache_release("file").unwrap();
    s.set_sync_mode("root", SyncMode::Full).unwrap();
    assert!(!s.finish_cache_release(&ticket("v1")).unwrap());
    assert!(s.release("file").is_err());
    s.install_remote_snapshot(&[root(), node("v2")], "c2", "server").unwrap();
    assert_eq!(s.downloads_needed().unwrap()[0].version, "v2");
    s.publish_download(&ticket("v2"), b"new", &sha256(b"new")).unwrap();
    assert!(s.downloads_needed().unwrap().is_empty());
    let none = std::collections::HashSet::new();
    assert_eq!(s.cache_usage(u64::MAX, &none).unwrap().reclaimable_bytes, 0);
    assert!(s.release_over_limit(u64::MAX, &none, &none, 3, 10).unwrap().0.is_empty());
    s.set_sync_mode("root", SyncMode::OnDemand).unwrap();
    assert_eq!(s.open_cached("file").unwrap().version(), "v2");
    assert_eq!(s.release_over_limit(u64::MAX, &none, &none, 3, 10).unwrap().0, ["file"]);
}

#[test]
fn full_sync_rechecks_pause_policy_acl_and_local_writes_before_dispatch() {
    use write_permissions::{self as permissions, Action, LocalPolicy};
    let (_dir, mut s) = fixture();
    s.ensure_fs_root("root").unwrap();
    s.set_sync_mode("root", SyncMode::Full).unwrap();
    let t = s.downloads_needed().unwrap().remove(0);
    s.set_sync_paused(true).unwrap();
    assert!(s.downloads_needed().unwrap().is_empty());
    assert!(!s.wants_background_download(&t).unwrap());
    s.set_sync_paused(false).unwrap();
    s.set_downloads_paused(true).unwrap();
    assert!(!s.wants_background_download(&t).unwrap());
    s.set_downloads_paused(false).unwrap();
    assert!(s.wants_background_download(&t).unwrap());
    for (id, action) in [("file", Action::Read), ("root", Action::Traverse)] {
        permissions::record_observed(&s, "root", id, action, false).unwrap();
        assert!(s.downloads_needed().unwrap().is_empty());
        assert!(!s.wants_background_download(&t).unwrap());
        permissions::reset_observed(&s, "root").unwrap();
    }
    permissions::set_local_policy(&s, "root", LocalPolicy::ExplicitReadOnly).unwrap();
    assert!(!s.full_sync_available("root").unwrap());
    assert!(!s.wants_background_download(&t).unwrap());
    s.set_sync_mode("root", SyncMode::OnDemand).unwrap();
    assert!(s.set_sync_mode("root", SyncMode::Full).is_err());
    permissions::set_local_policy(&s, "root", LocalPolicy::FollowRemote).unwrap();
    s.set_sync_mode("root", SyncMode::Full).unwrap();
    s.save_local("file", b"local").unwrap();
    assert!(s.downloads_needed().unwrap().is_empty());
    assert!(!s.wants_background_download(&t).unwrap());
    assert_eq!(s.pending_operations().unwrap(), 1);
}

#[test]
fn full_sync_pages_bound_visited_rows_even_when_nothing_needs_downloading() {
    let (_dir, mut s) = fixture();
    let mut nodes = vec![root()];
    for i in 0..600 {
        let id = format!("dir-{i:03}");
        nodes.push(Node { id: id.clone(), name: id, parent: Some("root".into()), ..root() });
    }
    nodes.push(node("v1"));
    s.install_remote_snapshot(&nodes, "c2", "server").unwrap();
    s.ensure_fs_root("root").unwrap();
    s.set_sync_mode("root", SyncMode::Full).unwrap();
    let (first, cursor) = s.downloads_needed_page(None).unwrap();
    assert!(first.is_empty());
    assert_eq!(cursor.as_deref(), Some("dir-255"));
    let (second, cursor) = s.downloads_needed_page(cursor.as_deref()).unwrap();
    assert!(second.is_empty());
    assert_eq!(cursor.as_deref(), Some("dir-511"));
    let (last, cursor) = s.downloads_needed_page(cursor.as_deref()).unwrap();
    assert_eq!(last[0].id, "file");
    assert!(cursor.is_none());
}
#[test]
fn definite_read_refusal_survives_restart_without_automatic_retry() {
    use write_permissions::{self as permissions, Action};
    let (directory, mut store) = fixture();
    store.ensure_fs_root("root").unwrap();
    let t = ticket("v1");
    store.pin("file", true).unwrap();
    store.begin_download(&t).unwrap();
    permissions::record_observed(&store, "root", "file", Action::Read, false).unwrap();
    store.refuse_download(&t, 100).unwrap();
    let failure = store.download_failure("file").unwrap().unwrap();
    assert_eq!(failure.attempts, 1);
    assert_eq!(failure.retry_at, None);
    drop(store);
    let mut store = Store::open(directory.path()).unwrap();
    assert_eq!(store.download_failure("file").unwrap(), Some(failure));
    assert!(!store.download_ready(&t, u64::MAX).unwrap());
    assert!(!store.wants_background_download(&t).unwrap());
    assert_eq!(store.next_download_retry().unwrap(), None);
    assert!(matches!(store.begin_download(&t), Err(Error::Io(e)) if e.raw_os_error()==Some(libc::EACCES)));
    // Retrying a transfer alone cannot override effective permission evidence.
    assert!(store.retry_download("file").unwrap());
    assert!(!store.download_ready(&t, u64::MAX).unwrap());
    permissions::reset_observed(&store, "root").unwrap();
    assert!(store.download_ready(&t, 0).unwrap());
    assert!(store.wants_background_download(&t).unwrap());
    store.begin_download(&t).unwrap();
}

#[test]
fn revoked_traversal_suppresses_existing_transport_retry_wakes() {
    use write_permissions::{self as permissions, Action};
    let (_directory, mut store) = fixture();
    store.ensure_fs_root("root").unwrap();
    let t = ticket("v1");
    store.fail_download(&t, DownloadFailureKind::Transport, None, 100).unwrap();
    permissions::record_observed(&store, "root", "root", Action::Traverse, false).unwrap();
    assert!(!store.download_ready(&t, u64::MAX).unwrap());
    assert!(!store.wants_background_download(&t).unwrap());
    assert_eq!(store.next_download_retry().unwrap(), None);
    permissions::reset_observed(&store, "root").unwrap();
    assert_eq!(store.next_download_retry().unwrap(), Some(102));
    assert!(!store.download_ready(&t, 101).unwrap());
    assert!(store.download_ready(&t, 102).unwrap());
}

#[test]
fn failure_backoff_survives_restart_and_stops_until_explicit_retry() {
    let (d, mut s) = fixture();
    let t = ticket("v1");
    for attempt in 1..=5 {
        s.begin_download(&t).unwrap();
        s.fail_download(&t, DownloadFailureKind::ServerRejected, Some(32772), 100)
            .unwrap();
        let f = s.download_failure("file").unwrap().unwrap();
        assert_eq!(f.attempts, attempt);
        assert_eq!(f.server_code, Some(32772));
        assert!(!s.download_ready(&t, 100).unwrap());
        assert_eq!(
            f.retry_at,
            if attempt < 5 {
                Some(100 + (2 << (attempt - 1)))
            } else {
                None
            }
        );
        drop(s);
        s = Store::open(d.path()).unwrap();
        assert_eq!(s.download_failure("file").unwrap(), Some(f));
    }
    assert_eq!(s.next_download_retry().unwrap(), None);
    assert!(!s.download_ready(&t, u64::MAX).unwrap());
    assert_eq!(s.download_failure_count().unwrap(), 1);
    assert_eq!(s.downloads_needed().unwrap().len(), 1);
    assert!(s.retry_download("file").unwrap());
    assert!(s.download_ready(&t, 0).unwrap());
    assert_eq!(s.download_failure_count().unwrap(), 0);
}
#[test]
fn failure_is_bound_to_version_and_preserves_complete_old_content() {
    let (_d, mut s) = fixture();
    s.publish_download(&ticket("v1"), b"old", &sha256(b"old"))
        .unwrap();
    s.install_remote_snapshot(&[root(), node("v2")], "c2", "server")
        .unwrap();
    s.fail_download(&ticket("v2"), DownloadFailureKind::Transport, None, 10)
        .unwrap();
    assert_eq!(s.open_cached("file").unwrap().version(), "v1");
    assert_eq!(s.next_download_retry().unwrap(), Some(12));
    s.install_remote_snapshot(&[root(), node("v3")], "c3", "server")
        .unwrap();
    assert!(s.download_failure("file").unwrap().is_none());
    assert!(s.download_ready(&ticket("v3"), 0).unwrap());
    s.fail_download(
        &ticket("v2"),
        DownloadFailureKind::InvalidContent,
        None,
        100,
    )
    .unwrap();
    assert!(s.download_failure("file").unwrap().is_none());
    s.begin_download(&ticket("v3")).unwrap();
    s.publish_download(&ticket("v3"), b"new", &sha256(b"new"))
        .unwrap();
    s.finish_download(&ticket("v3")).unwrap();
    assert_eq!(s.download_failure_count().unwrap(), 0);
    assert_eq!(s.open_cached("file").unwrap().version(), "v3");
}
#[test]
fn release_cancels_failed_read_intent_without_remote_operation() {
    let (_d, mut s) = fixture();
    s.fail_download(&ticket("v1"), DownloadFailureKind::Transport, None, 100)
        .unwrap();
    assert_eq!(s.downloads_needed().unwrap().len(), 1);
    s.release("file").unwrap();
    assert!(s.downloads_needed().unwrap().is_empty());
    assert_eq!(s.next_download_retry().unwrap(), None);
    assert_eq!(s.pending_operations().unwrap(), 0);
    assert_eq!(s.pending_namespace_operations().unwrap(), 0);
}
#[test]
fn in_flight_read_survives_restart_and_local_edits_block_background_retry() {
    let (d, mut s) = fixture();
    let t = ticket("v1");
    s.begin_download(&t).unwrap();
    drop(s);
    let mut s = Store::open(d.path()).unwrap();
    assert_eq!(s.downloads_needed().unwrap().len(), 1);
    s.fail_download(&t, DownloadFailureKind::Transport, None, 100)
        .unwrap();
    s.save_local("file", b"local").unwrap();
    assert!(s.downloads_needed().unwrap().is_empty());
    assert_eq!(s.next_download_retry().unwrap(), None);
}

#[test]
fn v9_upgrade_backs_up_and_preserves_cache_cursor_and_download_intent() {
    let (d, mut s) = fixture();
    s.publish_download(&ticket("v1"), b"old", &sha256(b"old"))
        .unwrap();
    s.queue_download(&ticket("v1")).unwrap();
    drop(s);
    let db = rusqlite::Connection::open(d.path().join("state.sqlite")).unwrap();
    db.pragma_update(None, "user_version", 9).unwrap();
    drop(db);
    let s = Store::open(d.path()).unwrap();
    assert_eq!(s.cursor().unwrap(), "c1");
    assert_eq!(s.open_cached("file").unwrap().version(), "v1");
    assert!(std::fs::read_dir(d.path()).unwrap().any(|p| {
        p.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(&format!(
                "state-before-v{}-",
                drive_core::STATE_SCHEMA_VERSION
            ))
    }));
    let db = rusqlite::Connection::open(d.path().join("state.sqlite")).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))
            .unwrap(),
        drive_core::STATE_SCHEMA_VERSION as u32
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM transfers", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        1
    );
}
