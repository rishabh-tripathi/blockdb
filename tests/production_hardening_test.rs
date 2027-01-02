use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::net::TcpListener;
use std::time::Duration;

use blockdb::auth::{AuthConfig, Permission, PermissionSet};
use blockdb::cluster::ClusterSecurity;
use blockdb::consensus::log_entry::{LogEntry, LogOperation, ReplicatedLog};
use blockdb::consensus::persistence::{HardStateStore, LogStore};
use blockdb::consensus::{ClusterConfig, ConsensusState, NodeAddress, NodeId, Term};
use blockdb::gdpr::MasterKey;
use blockdb::storage::wal::WriteAheadLog;
use blockdb::{AuthManager, BlockDBConfig, BlockDBHandle, ClusterNode};
use tempfile::TempDir;
use uuid::Uuid;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn raft_become_leader_preserves_voted_for() {
    let mut st = ConsensusState::new();
    st.become_candidate();
    st.voted_for = Some(NodeId::from_string("node1".to_string()));
    st.become_leader(NodeId::from_string("node1".to_string()));
    assert_eq!(
        st.voted_for,
        Some(NodeId::from_string("node1".to_string())),
        "leader must retain voted_for so it can never double-vote in the same term"
    );
}

#[test]
fn raft_reordered_append_entries_never_truncates_matching_or_committed() {
    let mut log = ReplicatedLog::new();
    let e1 = LogEntry::new(1, Term(1), LogOperation::NoOp, Uuid::new_v4());
    let e2 = LogEntry::new(2, Term(1), LogOperation::NoOp, Uuid::new_v4());
    let e3 = LogEntry::new(3, Term(1), LogOperation::NoOp, Uuid::new_v4());
    log.append(e1.clone()).unwrap();
    log.append(e2.clone()).unwrap();
    log.append(e3.clone()).unwrap();
    log.update_commit_index(3);

    // A delayed heartbeat with prev_log_index=1 and empty entries must NOT truncate entries 2..=3.
    assert!(log.append_entries(1, vec![]).unwrap());
    assert_eq!(log.last_log_index(), 3);

    // A delayed AppendEntries re-sending matching e2 must NOT truncate e3.
    assert!(log.append_entries(1, vec![e2]).unwrap());
    assert_eq!(log.last_log_index(), 3);

    // A conflicting entry at committed index 2 must be rejected.
    let conflict = LogEntry::new(2, Term(2), LogOperation::NoOp, Uuid::new_v4());
    assert!(log.append_entries(1, vec![conflict]).is_err());
    assert_eq!(log.last_log_index(), 3);
}

#[test]
fn raft_log_torn_tail_truncates_so_post_crash_appends_survive() {
    let dir = TempDir::new().unwrap();
    {
        let (mut store, _) = LogStore::open(dir.path()).unwrap();
        store
            .append(&LogEntry::new(1, Term(1), LogOperation::NoOp, Uuid::new_v4()))
            .unwrap();
    }
    // Simulate a torn tail write from a crash.
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join("log.bin"))
            .unwrap();
        f.write_all(&200u32.to_be_bytes()).unwrap();
        f.write_all(&0u32.to_be_bytes()).unwrap();
        f.write_all(b"torn").unwrap();
        f.sync_all().unwrap();
    }
    // Reopen (drops & truncates torn tail), then append entry 2.
    {
        let (mut store, entries) = LogStore::open(dir.path()).unwrap();
        assert_eq!(entries.len(), 1);
        store
            .append(&LogEntry::new(2, Term(1), LogOperation::NoOp, Uuid::new_v4()))
            .unwrap();
    }
    // Second restart must see BOTH entry 1 and entry 2.
    let (_store, entries) = LogStore::open(dir.path()).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].index, 2);
}

#[test]
fn raft_hard_state_fails_fast_on_corruption() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("hardstate.bin"), b"corrupt-bytes").unwrap();
    assert!(HardStateStore::open(dir.path()).is_err());
}

#[test]
fn wal_torn_tail_truncates_so_post_crash_writes_survive() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().to_string_lossy().to_string();
    let make_rec = |seq: u64| blockdb::Record {
        key: format!("k{}", seq).into_bytes(),
        value: format!("v{}", seq).into_bytes(),
        timestamp: seq,
        sequence_number: seq,
        hash: vec![seq as u8; 32],
    };

    {
        let mut wal = WriteAheadLog::new(&path).unwrap();
        wal.append(&make_rec(1)).unwrap();
    }
    // Append a torn frame.
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.path().join("wal.log"))
            .unwrap();
        f.write_all(&500u32.to_be_bytes()).unwrap();
        f.write_all(&0u32.to_be_bytes()).unwrap();
        f.write_all(b"partial").unwrap();
        f.sync_all().unwrap();
    }
    // Recover truncates torn bytes; subsequent write must survive the next restart.
    {
        let mut wal = WriteAheadLog::new(&path).unwrap();
        let recovered = wal.recover().unwrap();
        assert_eq!(recovered.len(), 1);
        wal.append(&make_rec(2)).unwrap();
    }
    {
        let mut wal = WriteAheadLog::new(&path).unwrap();
        let recovered = wal.recover().unwrap();
        assert_eq!(recovered.len(), 2);
        assert_eq!(recovered[1].sequence_number, 2);
    }
}

#[tokio::test]
async fn backup_restore_removes_stale_files_and_rejects_traversal() {
    let src_dir = TempDir::new().unwrap();
    let bak_dir = TempDir::new().unwrap();
    let dst_dir = TempDir::new().unwrap();

    let cfg = BlockDBConfig {
        data_dir: src_dir.path().to_string_lossy().to_string(),
        wal_sync_interval_ms: 0,
        ..Default::default()
    };
    let db = BlockDBHandle::new(cfg).unwrap();
    db.put(b"alpha", b"1").await.unwrap();
    db.backup_to(src_dir.path().to_path_buf(), bak_dir.path().to_path_buf())
        .await
        .unwrap();

    // Put a stale file in dst_dir, then restore with force=true.
    std::fs::write(dst_dir.path().join("stale.sst"), b"stale").unwrap();
    blockdb::backup::restore(bak_dir.path(), dst_dir.path(), true).unwrap();
    assert!(
        !dst_dir.path().join("stale.sst").exists(),
        "stale files must not survive a forced restore"
    );

    // Extra file injected into backup dir must fail verify().
    std::fs::write(bak_dir.path().join("injected.bin"), b"evil").unwrap();
    assert!(blockdb::backup::verify(bak_dir.path()).is_err());
    std::fs::remove_file(bak_dir.path().join("injected.bin")).unwrap();

    // Path traversal in manifest must fail verify().
    let manifest_path = bak_dir.path().join("MANIFEST.json");
    let mut m: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    m["files"]["../escape.txt"] = serde_json::json!({ "size": 1, "sha256": "00" });
    std::fs::write(&manifest_path, serde_json::to_vec(&m).unwrap()).unwrap();
    assert!(blockdb::backup::verify(bak_dir.path()).is_err());
}

#[test]
fn revoked_user_session_is_immediately_rejected() {
    let am = AuthManager::new(AuthConfig {
        require_strong_passwords: false,
        password_min_length: 4,
        ..Default::default()
    });
    am.create_user(
        "alice".to_string(),
        "pass1234",
        PermissionSet::from_permissions(vec![Permission::Read, Permission::Write]),
        Some("admin".to_string()),
        0,
    )
    .unwrap();
    let ctx = am.authenticate("alice", "pass1234").unwrap();
    assert!(am.authenticate_with_token(&ctx.session_id).unwrap().has_permission(&Permission::Write));

    // Revoking Write permission must take effect immediately on alice's existing session token.
    am.revoke_permission("alice", &Permission::Write, "admin", 1)
        .unwrap();
    let refreshed = am.authenticate_with_token(&ctx.session_id).unwrap();
    assert!(
        !refreshed.has_permission(&Permission::Write),
        "revoked permission must not persist in existing live session"
    );
}

#[tokio::test]
async fn cluster_wide_gdpr_crypto_shredding_erases_across_all_nodes() {
    let master_key = MasterKey::generate();
    let ports = [free_port(), free_port(), free_port()];
    let dirs = [
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
        TempDir::new().unwrap(),
    ];

    let mut nodes = Vec::new();
    let mut shutdowns = Vec::new();

    for i in 0..3 {
        let mut peers = HashMap::new();
        for (j, &port) in ports.iter().enumerate() {
            if i != j {
                peers.insert(
                    NodeId::from_string(format!("n{}", j + 1)),
                    NodeAddress::new("127.0.0.1".to_string(), port),
                );
            }
        }
        let ccfg = ClusterConfig {
            node_id: NodeId::from_string(format!("n{}", i + 1)),
            address: NodeAddress::new("127.0.0.1".to_string(), ports[i]),
            peers,
            heartbeat_interval: Duration::from_millis(50),
            election_timeout: Duration::from_millis(150),
            compaction_retention: 1000,
        };
        let scfg = BlockDBConfig {
            data_dir: dirs[i].path().to_string_lossy().to_string(),
            wal_sync_interval_ms: 0,
            ..Default::default()
        };
        let sec = ClusterSecurity {
            master_key: Some(master_key.clone()),
            ..Default::default()
        };
        let node = ClusterNode::new_secure(ccfg, scfg, sec).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let n_clone = node.clone();
        tokio::spawn(async move {
            let _ = n_clone.start(async move { let _ = rx.await; }).await;
        });
        nodes.push(node);
        shutdowns.push(tx);
    }

    // Wait for leader election.
    let mut leader_idx = None;
    for _ in 0..60 {
        for (i, n) in nodes.iter().enumerate() {
            if n.is_leader().await {
                leader_idx = Some(i);
                break;
            }
        }
        if leader_idx.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let leader = &nodes[leader_idx.expect("cluster must elect a leader")];

    // Grant encrypted consent on leader.
    leader
        .consent_grant("user-eu-1", "analytics", BTreeMap::new())
        .await
        .unwrap();

    // Wait briefly for replication, then verify every node can decrypt the consent.
    tokio::time::sleep(Duration::from_millis(250)).await;
    for n in &nodes {
        let st = n.consent_status("user-eu-1", "analytics").await.unwrap();
        assert!(
            matches!(st.as_ref().map(|s| s.status), Some(blockdb::ConsentStatus::Granted)),
            "all nodes must decrypt live consent"
        );
    }

    // Crypto-shred cluster-wide via Raft.
    assert!(leader.consent_erase("user-eu-1").await.unwrap());
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Every node in the cluster must now treat the subject's data as permanently erased.
    for n in &nodes {
        let st = n.consent_status("user-eu-1", "analytics").await.unwrap();
        assert!(st.is_none(), "erased subject must be unrecoverable on every node");
    }

    for tx in shutdowns {
        let _ = tx.send(());
    }
}

/// 9. Multi-node RBAC replication: users, permissions, sessions, and revocations
/// replicate through Raft and are enforced across every node in the cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_wide_rbac_auth_replication_and_revocation() {
    use blockdb::cluster::{ClusterNode, ClusterSecurity};
    use blockdb::consensus::{ClusterConfig, NodeAddress, NodeId};
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::{Method, Request, StatusCode};
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;
    use std::collections::HashMap;
    use std::time::Duration;

    let ports = [29401u16, 29402, 29403];
    let dirs: Vec<TempDir> = (0..3).map(|_| TempDir::new().unwrap()).collect();
    let mut nodes = Vec::new();
    let mut shutdowns = Vec::new();

    for i in 0..3 {
        let mut peers = HashMap::new();
        for (j, &port) in ports.iter().enumerate() {
            if i != j {
                peers.insert(
                    NodeId::from_string(format!("rbac-n{}", j + 1)),
                    NodeAddress::new("127.0.0.1".to_string(), port),
                );
            }
        }
        let ccfg = ClusterConfig {
            node_id: NodeId::from_string(format!("rbac-n{}", i + 1)),
            address: NodeAddress::new("127.0.0.1".to_string(), ports[i]),
            peers,
            heartbeat_interval: Duration::from_millis(50),
            election_timeout: Duration::from_millis(180),
            compaction_retention: 1000,
        };
        let scfg = BlockDBConfig {
            data_dir: dirs[i].path().to_string_lossy().to_string(),
            wal_sync_interval_ms: 0,
            ..Default::default()
        };
        let sec = ClusterSecurity {
            cluster_secret: Some("rbac-cluster-secret".to_string()),
            rbac_enabled: true,
            admin_password: Some("Admin!Pass123".to_string()),
            ..Default::default()
        };
        let node = ClusterNode::new_secure(ccfg, scfg, sec).unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let n_clone = node.clone();
        tokio::spawn(async move {
            let _ = n_clone.start(async move { let _ = rx.await; }).await;
        });
        nodes.push(node);
        shutdowns.push(tx);
    }

    // Wait for leader election.
    let mut leader_idx = None;
    for _ in 0..80 {
        for (i, n) in nodes.iter().enumerate() {
            if n.is_leader().await {
                leader_idx = Some(i);
                break;
            }
        }
        if leader_idx.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let leader_idx = leader_idx.expect("RBAC cluster must elect a leader");
    let follower_idx = (leader_idx + 1) % 3;
    let leader_port = ports[leader_idx];
    let follower_port = ports[follower_idx];
    tokio::time::sleep(Duration::from_millis(200)).await;

    let client = Client::builder(TokioExecutor::new()).build_http();
    let req_json = |method: Method, port: u16, path: &str, token: Option<&str>, body: &str| {
        let client = client.clone();
        let uri = format!("http://127.0.0.1:{}{}", port, path);
        let token = token.map(|s| s.to_string());
        let body = body.to_string();
        async move {
            let mut b = Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json");
            if let Some(t) = token {
                b = b.header("authorization", format!("Bearer {}", t));
            }
            let req = b.body(Full::new(Bytes::from(body))).unwrap();
            let resp = client.request(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, val)
        }
    };

    // 1. Unauthenticated write is rejected with 401.
    let (st, _) = req_json(Method::POST, leader_port, "/kv", None, r#"{"key":"k","value":"v"}"#).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. Admin logs in on leader.
    let (st, body) = req_json(
        Method::POST,
        leader_port,
        "/auth/login",
        None,
        r#"{"username":"admin","password":"Admin!Pass123"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let admin_tok = body["token"].as_str().unwrap().to_string();

    // 3. Admin creates 'writer' (read+write) and 'reader' (read-only).
    let (st, _) = req_json(
        Method::POST,
        leader_port,
        "/auth/users",
        Some(&admin_tok),
        r#"{"username":"writer","password":"Writer!Pass123","permissions":["read","write"]}"#,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = req_json(
        Method::POST,
        leader_port,
        "/auth/users",
        Some(&admin_tok),
        r#"{"username":"reader","password":"Reader!Pass123","permissions":["read"]}"#,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // 4. Writer and reader log in on leader (sessions replicate via Raft).
    let (st, body) = req_json(
        Method::POST,
        leader_port,
        "/auth/login",
        None,
        r#"{"username":"writer","password":"Writer!Pass123"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let writer_tok = body["token"].as_str().unwrap().to_string();

    let (st, body) = req_json(
        Method::POST,
        leader_port,
        "/auth/login",
        None,
        r#"{"username":"reader","password":"Reader!Pass123"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let reader_tok = body["token"].as_str().unwrap().to_string();

    tokio::time::sleep(Duration::from_millis(250)).await;

    // 5. Writer writes via FOLLOWER (proves session replicated + leader forwarding works).
    let (st, _) = req_json(
        Method::POST,
        follower_port,
        "/kv",
        Some(&writer_tok),
        r#"{"key":"rbac-k1","value":"rbac-v1"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 6. Reader can read on follower (200) but is rejected on write (403 FORBIDDEN).
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (st, body) = req_json(
        Method::GET,
        follower_port,
        "/kv?key=rbac-k1",
        Some(&reader_tok),
        "",
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["value"], "rbac-v1");

    let (st, _) = req_json(
        Method::POST,
        follower_port,
        "/kv",
        Some(&reader_tok),
        r#"{"key":"rbac-k2","value":"nope"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 7. Admin revokes 'writer' — token must be rejected across ALL 3 nodes.
    let (st, _) = req_json(
        Method::POST,
        leader_port,
        "/auth/users/revoke",
        Some(&admin_tok),
        r#"{"username":"writer","reason":"offboarded"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(250)).await;

    for &port in &ports {
        let (st, _) = req_json(
            Method::GET,
            port,
            "/kv?key=rbac-k1",
            Some(&writer_tok),
            "",
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "revoked user's token must be rejected on port {}",
            port
        );
    }

    for tx in shutdowns {
        let _ = tx.send(());
    }
}

