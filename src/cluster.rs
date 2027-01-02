//! Multi-node cluster deployment for BlockDB.
//!
//! A `ClusterNode` is one member of a Raft cluster. It owns a local, durable BlockDB
//! (the replicated state machine) and a `RaftNode`, and runs an HTTP server that
//! serves two roles:
//!
//!  * **Raft RPC** (`POST /raft/message`) — peers exchange consensus messages here.
//!  * **Client KV** (`POST /kv`, `GET /kv`) — application reads and writes.
//!
//! Consistency model: all writes are linearized through the Raft leader. A write is
//! appended to the leader's log, replicated to a majority, then applied to every
//! node's state machine in the same order — so all nodes converge on an identical
//! view. Writes sent to a follower are transparently forwarded to the leader.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::consensus::log_entry::{LogEntry, LogOperation};
use crate::consensus::raft::RaftNode;
use crate::consensus::transport::{
    ClusterHttpClient, HttpRaftTransport, RaftEnvelope, CLUSTER_AUTH_HEADER,
};
use crate::consensus::{ClusterConfig, ConsensusEngine, NodeAddress, NodeId, StateMachine};
use crate::consent::{ConsentEvent, ConsentState, ConsentStatus, ConsentStore};
use crate::error::BlockDBError;
use crate::storage::BlockDBConfig;
use crate::transaction::Operation;
use crate::BlockDBHandle;

/// Applies committed Raft log entries to the local durable BlockDB (and optional GDPR keyring & RBAC auth state).
struct BlockDBStateMachine {
    db: BlockDBHandle,
    keyring: Option<Arc<crate::gdpr::SubjectKeyring>>,
    auth: Option<Arc<crate::auth::AuthManager>>,
}

#[async_trait]
impl StateMachine for BlockDBStateMachine {
    async fn apply(&self, entry: &LogEntry) -> Result<(), BlockDBError> {
        match &entry.operation {
            LogOperation::Put { key, value } => self.db.put(key, value).await,
            LogOperation::GdprPutKey {
                subject,
                nonce,
                wrapped_key,
            } => {
                if let Some(kr) = &self.keyring {
                    kr.install_wrapped_key(
                        subject,
                        crate::gdpr::crypto_shred::WrappedKey {
                            nonce: *nonce,
                            ct: wrapped_key.clone(),
                        },
                    )?;
                }
                Ok(())
            }
            LogOperation::GdprEraseSubject { subject } => {
                if let Some(kr) = &self.keyring {
                    kr.erase(subject)?;
                }
                Ok(())
            }
            LogOperation::AuthSync { state_bytes } => {
                if let Some(auth) = &self.auth {
                    auth.apply_replicated_state(state_bytes)
                        .map_err(BlockDBError::AuthError)?;
                }
                Ok(())
            }
            // Non-Put operations (membership, no-ops) don't mutate the key/value store.
            _ => Ok(()),
        }
    }

    /// Serialize the full committed key/value state for InstallSnapshot transfer.
    async fn snapshot(&self) -> Result<Vec<u8>, BlockDBError> {
        let all = self.db.scan_prefix(b"").await?;
        bincode::serialize(&all)
            .map_err(BlockDBError::SerializationError)
    }

    /// Install a received snapshot by applying every key/value. The store is
    /// append-only, so keys we already hold are rejected as duplicates and skipped —
    /// the merge is idempotent and converges on the leader's state.
    async fn restore(&self, data: &[u8]) -> Result<(), BlockDBError> {
        if data.is_empty() {
            return Ok(());
        }
        let pairs: Vec<(Vec<u8>, Vec<u8>)> = bincode::deserialize(data)
            .map_err(BlockDBError::SerializationError)?;
        for (k, v) in pairs {
            match self.db.put(&k, &v).await {
                Ok(()) => {}
                // A key we already have (same committed value) is fine.
                Err(BlockDBError::DuplicateKey(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvWriteRequest {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvWriteResponse {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvReadResponse {
    pub success: bool,
    pub found: bool,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsentWriteRequest {
    pub subject_id: String,
    pub purpose: String,
    #[serde(default)]
    pub metadata: Option<std::collections::BTreeMap<String, String>>,
    /// Optional consent expiry (epoch ms); applies to grants only.
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddNodeRequest {
    pub node_id: String,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoveNodeRequest {
    pub node_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterStatus {
    pub node_id: String,
    pub is_leader: bool,
    pub leader_id: Option<String>,
    pub cluster_size: usize,
}

/// Credentials that gate the cluster's HTTP surface.
///
/// Both are optional so a dev/single-node setup can run open, but in production
/// both should be set (e.g. from a secrets manager):
///   * `cluster_secret` — a shared secret every node presents on `/raft/message`,
///     so a network attacker can't inject forged Raft RPCs (fake votes, bogus
///     AppendEntries) and subvert consensus.
///   * `api_token` — a bearer token required on client `/kv` reads and writes.
///
/// When a field is `None`, the corresponding endpoint is unauthenticated.
#[derive(Debug, Clone, Default)]
pub struct ClusterSecurity {
    pub cluster_secret: Option<String>,
    pub api_token: Option<String>,
    /// When set, the HTTP server is served over TLS. Strongly recommended in
    /// production: the cluster secret and API token travel in request headers and
    /// would otherwise be sent in plaintext.
    pub tls: Option<TlsConfig>,
    /// Optional 256-bit master key for cluster-wide GDPR crypto-shredding of consent
    /// records (`BLOCKDB_MASTER_KEY`, base64-encoded). Must be identical across nodes.
    pub master_key: Option<crate::gdpr::MasterKey>,
    /// Enable cluster-wide RBAC authentication replicated through Raft (`BLOCKDB_AUTH_ENABLED`).
    pub rbac_enabled: bool,
    /// Optional initial admin password when `rbac_enabled` is true (`BLOCKDB_ADMIN_PASSWORD`).
    pub admin_password: Option<String>,
}

/// Paths to the PEM-encoded server certificate chain, private key, optional CA bundle,
/// and mutual TLS (mTLS) enforcement flag.
#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert_path: String,
    pub key_path: String,
    /// Optional path to a PEM CA bundle trusted for outbound peer TLS and (when
    /// `require_client_cert` is true) inbound client certificate verification.
    /// Falls back to `BLOCKDB_TLS_CA`, then `cert_path`.
    pub ca_path: Option<String>,
    /// When true, the server requires clients and Raft peers to present a valid
    /// certificate signed by the trusted CA (mTLS), and outbound peer connections
    /// present this node's own certificate and key.
    pub require_client_cert: bool,
}

impl ClusterSecurity {
    /// Build from environment: `BLOCKDB_CLUSTER_SECRET`, `BLOCKDB_API_TOKEN`,
    /// `BLOCKDB_TLS_CERT`/`BLOCKDB_TLS_KEY`/`BLOCKDB_TLS_CA`/`BLOCKDB_TLS_REQUIRE_CLIENT_CERT`,
    /// `BLOCKDB_MASTER_KEY`, `BLOCKDB_AUTH_ENABLED`, and `BLOCKDB_ADMIN_PASSWORD`.
    pub fn from_env() -> Self {
        fn non_empty(var: &str) -> Option<String> {
            std::env::var(var).ok().filter(|s| !s.is_empty())
        }
        let require_client_cert = non_empty("BLOCKDB_TLS_REQUIRE_CLIENT_CERT")
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let rbac_enabled = non_empty("BLOCKDB_AUTH_ENABLED")
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        let tls = match (non_empty("BLOCKDB_TLS_CERT"), non_empty("BLOCKDB_TLS_KEY")) {
            (Some(cert_path), Some(key_path)) => Some(TlsConfig {
                cert_path,
                key_path,
                ca_path: non_empty("BLOCKDB_TLS_CA"),
                require_client_cert,
            }),
            _ => None,
        };
        let master_key = non_empty("BLOCKDB_MASTER_KEY")
            .and_then(|raw| crate::gdpr::MasterKey::from_base64(&raw).ok());
        ClusterSecurity {
            cluster_secret: non_empty("BLOCKDB_CLUSTER_SECRET"),
            api_token: non_empty("BLOCKDB_API_TOKEN"),
            tls,
            master_key,
            rbac_enabled,
            admin_password: non_empty("BLOCKDB_ADMIN_PASSWORD"),
        }
    }
}

/// Constant-time byte comparison (no early exit on length mismatch).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    crate::auth::CryptoUtils::constant_time_eq(a, b)
}

const MAX_CLIENT_BODY_BYTES: usize = 16 * 1024 * 1024; // 16 MiB
const MAX_RAFT_BODY_BYTES: usize = 64 * 1024 * 1024;   // 64 MiB
const MAX_CONCURRENT_TLS_CONNS: usize = 256;

type RespBody = Full<Bytes>;

/// Read an HTTP body incrementally while enforcing `limit` bytes before buffering.
async fn read_bounded_body(req: Request<Incoming>, limit: usize) -> Result<Vec<u8>, BlockDBError> {
    let collected = Limited::new(req.into_body(), limit)
        .collect()
        .await
        .map_err(|e| {
            if e.downcast_ref::<http_body_util::LengthLimitError>().is_some() {
                BlockDBError::InvalidData(format!("request body exceeds {} bytes", limit))
            } else {
                BlockDBError::ApiError(format!("read body failed: {}", e))
            }
        })?;
    Ok(collected.to_bytes().to_vec())
}

/// Operational counters exposed on `/metrics`.
#[derive(Debug, Default)]
struct ClusterMetrics {
    requests_total: AtomicU64,
    kv_writes_total: AtomicU64,
    kv_reads_total: AtomicU64,
    raft_messages_total: AtomicU64,
    forwarded_writes_total: AtomicU64,
    auth_failures_total: AtomicU64,
    write_errors_total: AtomicU64,
}

/// One node in a BlockDB Raft cluster.
pub struct ClusterNode {
    node_id: NodeId,
    address: NodeAddress,
    storage: BlockDBHandle,
    raft: Arc<RaftNode>,
    forward_timeout: Duration,
    security: ClusterSecurity,
    metrics: Arc<ClusterMetrics>,
    start_time: Instant,
    /// Pooled HTTP/HTTPS client reused for leader-forwarding (reads and writes).
    http: ClusterHttpClient,
    /// Tamper-evident audit log for membership and other security events.
    audit: Option<Arc<crate::audit::AuditLog>>,
    /// Optional per-subject crypto-shredding keyring for GDPR consent records.
    keyring: Option<Arc<crate::gdpr::SubjectKeyring>>,
    /// Optional Raft-replicated RBAC auth manager (`rbac_enabled: true`).
    auth: Option<Arc<crate::auth::AuthManager>>,
}

impl ClusterNode {
    /// Create an unauthenticated cluster node (dev/single-node). Equivalent to
    /// `new_secure` with `ClusterSecurity::default()`.
    pub fn new(
        cluster_config: ClusterConfig,
        storage_config: BlockDBConfig,
    ) -> Result<Arc<Self>, BlockDBError> {
        Self::new_secure(cluster_config, storage_config, ClusterSecurity::default())
    }

    /// Create a cluster node. `cluster_config` carries this node's id/address and the
    /// addresses of its peers; `storage_config` configures the local durable store;
    /// `security` gates the Raft RPC and client KV endpoints.
    pub fn new_secure(
        cluster_config: ClusterConfig,
        storage_config: BlockDBConfig,
        security: ClusterSecurity,
    ) -> Result<Arc<Self>, BlockDBError> {
        let data_dir = std::path::PathBuf::from(storage_config.data_dir.clone());
        let storage = BlockDBHandle::new(storage_config)?;
        let audit = crate::audit::AuditLog::open(&data_dir.join("audit"))
            .map(Arc::new)
            .ok();
        let keyring = match &security.master_key {
            Some(mk) => Some(Arc::new(crate::gdpr::SubjectKeyring::open(
                &data_dir.join("gdpr"),
                mk.clone(),
            )?)),
            None => None,
        };
        let auth = if security.rbac_enabled {
            let mut auth_cfg = crate::auth::AuthConfig::default();
            if security.admin_password.is_some() {
                auth_cfg.admin_users.clear();
            }
            let mut mgr = crate::auth::AuthManager::new_persistent(auth_cfg, &data_dir.join("auth"));
            if let Some(a) = &audit {
                mgr.attach_audit_log(a.clone());
            }
            if let Some(pw) = &security.admin_password {
                mgr.ensure_admin("admin".to_string(), pw)
                    .map_err(BlockDBError::AuthError)?;
            }
            Some(Arc::new(mgr))
        } else {
            None
        };
        let state_machine = Arc::new(BlockDBStateMachine {
            db: storage.clone(),
            keyring: keyring.clone(),
            auth: auth.clone(),
        });

        // When TLS is enabled on the cluster, configure outbound Raft RPCs and leader
        // forwarding to speak HTTPS, trusting the cluster CA/certificate.
        let tls_client_cfg = match &security.tls {
            Some(tls) => Some(load_client_tls_config(tls)?),
            None => None,
        };

        // The transport signs outbound Raft RPCs with the same shared secret the
        // server requires on inbound ones.
        let transport = Arc::new(HttpRaftTransport::with_secret_and_tls(
            Duration::from_millis(500),
            security.cluster_secret.clone(),
            tls_client_cfg.clone(),
        ));

        let node_id = cluster_config.node_id.clone();
        let address = cluster_config.address.clone();

        // Durably persist the Raft log + hard state under <data_dir>/raft so a
        // restarted node recovers its term, vote, and committed log.
        let raft = Arc::new(RaftNode::new_persistent(
            cluster_config,
            transport,
            state_machine,
            &data_dir,
        )?);

        Ok(Arc::new(ClusterNode {
            node_id,
            address,
            storage,
            raft,
            forward_timeout: Duration::from_secs(5),
            security,
            metrics: Arc::new(ClusterMetrics::default()),
            start_time: Instant::now(),
            http: crate::consensus::transport::build_cluster_http_client(tls_client_cfg),
            audit,
            keyring,
            auth,
        }))
    }

    fn peer_scheme(&self) -> &'static str {
        if self.security.tls.is_some() {
            "https"
        } else {
            "http"
        }
    }

    /// Start consensus and the cluster HTTP server. Returns once the server is bound;
    /// the server runs until `shutdown` resolves, then cleanly stops Raft.
    pub async fn start<F>(self: &Arc<Self>, shutdown: F) -> Result<(), BlockDBError>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.raft.start().await?;

        let addr: SocketAddr = format!("{}:{}", self.address.host, self.address.port)
            .parse()
            .map_err(|e| BlockDBError::ApiError(format!("invalid cluster address: {}", e)))?;

        let res = if let Some(tls) = self.security.tls.clone() {
            self.serve_tls(addr, tls, shutdown).await
        } else {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|e| BlockDBError::ApiError(format!("cluster bind failed: {}", e)))?;
            info!(node = %self.node_id.0, %addr, "cluster node listening (plaintext)");
            tokio::pin!(shutdown);
            loop {
                tokio::select! {
                    _ = &mut shutdown => break,
                    accepted = listener.accept() => {
                        let (stream, _peer) = match accepted {
                            Ok(pair) => pair,
                            Err(e) => {
                                warn!("cluster accept error: {}", e);
                                continue;
                            }
                        };
                        let node = self.clone();
                        tokio::spawn(async move {
                            let svc = service_fn(move |req| {
                                let node = node.clone();
                                async move { Ok::<_, Infallible>(node.handle(req).await) }
                            });
                            if let Err(e) = hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), svc)
                                .await
                            {
                                warn!("cluster connection error: {}", e);
                            }
                        });
                    }
                }
            }
            Ok(())
        };

        self.raft.stop().await;
        res
    }

    /// Serve the cluster HTTP surface over TLS with bounded concurrency and handshake timeouts.
    async fn serve_tls<F>(
        self: &Arc<Self>,
        addr: SocketAddr,
        tls: TlsConfig,
        shutdown: F,
    ) -> Result<(), BlockDBError>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let server_config = load_server_tls_config(&tls)?;
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| BlockDBError::ApiError(format!("cluster TLS bind failed: {}", e)))?;
        let conn_limit = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TLS_CONNS));

        info!(node = %self.node_id.0, %addr, "cluster node listening (TLS)");
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let (stream, _peer) = match accepted {
                        Ok(pair) => pair,
                        Err(e) => {
                            warn!("cluster TLS accept error: {}", e);
                            continue;
                        }
                    };
                    let permit = match conn_limit.clone().try_acquire_owned() {
                        Ok(p) => p,
                        Err(_) => {
                            warn!("cluster TLS connection limit reached; dropping connection");
                            continue;
                        }
                    };
                    let acceptor = acceptor.clone();
                    let node = self.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let tls_stream = match tokio::time::timeout(
                            Duration::from_secs(10),
                            acceptor.accept(stream),
                        )
                        .await
                        {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => {
                                warn!("cluster TLS handshake failed: {}", e);
                                return;
                            }
                            Err(_) => {
                                warn!("cluster TLS handshake timed out");
                                return;
                            }
                        };
                        let svc = service_fn(move |req| {
                            let node = node.clone();
                            async move { Ok::<_, Infallible>(node.handle(req).await) }
                        });
                        if let Err(e) = hyper::server::conn::http1::Builder::new()
                            .serve_connection(TokioIo::new(tls_stream), svc)
                            .await
                        {
                            warn!("cluster TLS connection error: {}", e);
                        }
                    });
                }
            }
        }
        Ok(())
    }

    /// Write a key/value pair with cluster-wide consistency. On the leader this drives
    /// the write through Raft; on a follower it forwards to the current leader.
    pub async fn put(&self, key: &[u8], value: &[u8]) -> Result<(), BlockDBError> {
        if self.raft.is_leader().await {
            let op = Operation::Put {
                key: key.to_vec(),
                value: value.to_vec(),
            };
            return self.raft.propose(op).await;
        }

        // Not the leader: forward to whoever is (using live dynamic membership).
        let leader = self
            .raft
            .get_leader()
            .await
            .ok_or_else(|| BlockDBError::ConsensusError("no leader elected yet".to_string()))?;

        if leader == self.node_id {
            return Err(BlockDBError::ConsensusError(
                "leadership in transition, retry".to_string(),
            ));
        }

        let peers = self.raft.active_peers().await;
        let leader_addr = peers.get(&leader).ok_or_else(|| {
            BlockDBError::ConsensusError(format!("unknown address for leader {}", leader.0))
        })?;

        self.forward_write(leader_addr, key, value).await
    }

    /// Read a key from the local durable store. Reads are served locally and are
    /// eventually consistent; use `get_linearizable` when you need the latest
    /// committed value.
    pub async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, BlockDBError> {
        self.storage.get(key).await
    }

    /// Linearizable read: always reflects the most recently committed write. On the
    /// leader this runs a ReadIndex barrier (confirm leadership + apply up to a
    /// committed no-op) and then reads locally; on a follower it forwards the read to
    /// the current leader.
    pub async fn get_linearizable(&self, key: &[u8]) -> Result<Option<Vec<u8>>, BlockDBError> {
        if self.raft.is_leader().await {
            self.raft.linearizable_barrier().await?;
            return self.storage.get(key).await;
        }

        let leader = self
            .raft
            .get_leader()
            .await
            .ok_or_else(|| BlockDBError::ConsensusError("no leader elected yet".to_string()))?;
        if leader == self.node_id {
            return Err(BlockDBError::ConsensusError(
                "leadership in transition, retry".to_string(),
            ));
        }
        let peers = self.raft.active_peers().await;
        let leader_addr = peers.get(&leader).ok_or_else(|| {
            BlockDBError::ConsensusError(format!("unknown address for leader {}", leader.0))
        })?;
        self.forward_read(leader_addr, key).await
    }

    pub async fn is_leader(&self) -> bool {
        self.raft.is_leader().await
    }

    // ---- Consent API (replicated) ----

    /// Record a consent grant, replicated through Raft. The event is built once here
    /// (id, timestamp, proof hash) and the resulting key/value is driven through
    /// consensus, so every node applies identical bytes.
    pub async fn consent_grant(
        &self,
        subject_id: &str,
        purpose: &str,
        metadata: std::collections::BTreeMap<String, String>,
    ) -> Result<ConsentEvent, BlockDBError> {
        self.record_consent(subject_id, purpose, ConsentStatus::Granted, metadata, None)
            .await
    }

    /// Record a consent grant that expires at `expires_at_ms` (consent TTL).
    pub async fn consent_grant_with_expiry(
        &self,
        subject_id: &str,
        purpose: &str,
        metadata: std::collections::BTreeMap<String, String>,
        expires_at_ms: Option<u64>,
    ) -> Result<ConsentEvent, BlockDBError> {
        self.record_consent(subject_id, purpose, ConsentStatus::Granted, metadata, expires_at_ms)
            .await
    }

    /// Record a consent withdrawal, replicated through Raft.
    pub async fn consent_withdraw(
        &self,
        subject_id: &str,
        purpose: &str,
        metadata: std::collections::BTreeMap<String, String>,
    ) -> Result<ConsentEvent, BlockDBError> {
        self.record_consent(subject_id, purpose, ConsentStatus::Withdrawn, metadata, None)
            .await
    }

    fn consent_store(&self) -> ConsentStore {
        match &self.keyring {
            Some(kr) => ConsentStore::with_keyring(self.storage.clone(), kr.clone()),
            None => ConsentStore::new(self.storage.clone()),
        }
    }

    async fn record_consent(
        &self,
        subject_id: &str,
        purpose: &str,
        status: ConsentStatus,
        metadata: std::collections::BTreeMap<String, String>,
        expires_at_ms: Option<u64>,
    ) -> Result<ConsentEvent, BlockDBError> {
        let (key, plain_value, event) =
            ConsentStore::prepare_event(subject_id, purpose, status, metadata, expires_at_ms)?;

        // When cluster-wide GDPR crypto-shredding is enabled, ensure a wrapped key exists
        // and replicate it via Raft so every node can decrypt the subject's events.
        let stored_value = if let Some(kr) = &self.keyring {
            if !kr.has_key(subject_id) {
                let wrapped = kr.ensure_wrapped_key(subject_id)?;
                if self.raft.is_leader().await {
                    self.raft
                        .propose_log_op(LogOperation::GdprPutKey {
                            subject: subject_id.to_string(),
                            nonce: wrapped.nonce,
                            wrapped_key: wrapped.ct,
                        })
                        .await?;
                }
            }
            self.consent_store().encode_value(subject_id, &event)?
        } else {
            plain_value
        };

        self.put(key.as_bytes(), &stored_value).await?;
        Ok(event)
    }

    /// Cluster-wide GDPR right-to-erasure (crypto-shredding): destroys `subject_id`'s
    /// per-subject data key across every node via Raft so all ciphertext for the subject
    /// becomes permanently unreadable. Leader-only (call on leader).
    pub async fn consent_erase(&self, subject_id: &str) -> Result<bool, BlockDBError> {
        let had_key = match &self.keyring {
            Some(kr) => kr.has_key(subject_id),
            None => {
                return Err(BlockDBError::ApiError(
                    "GDPR crypto-shredding is not enabled (set BLOCKDB_MASTER_KEY)".to_string(),
                ));
            }
        };
        let res = self
            .raft
            .propose_log_op(LogOperation::GdprEraseSubject {
                subject: subject_id.to_string(),
            })
            .await;
        self.audit_membership("gdpr.erase", subject_id, "", &res);
        res?;
        Ok(had_key)
    }

    /// Export a subject's full consent record (GDPR subject-access request).
    pub async fn consent_export(
        &self,
        subject_id: &str,
    ) -> Result<crate::consent::SubjectExport, BlockDBError> {
        self.consent_store().export_subject(subject_id).await
    }

    /// Current consent state for a (subject, purpose), read from the local store.
    pub async fn consent_status(
        &self,
        subject_id: &str,
        purpose: &str,
    ) -> Result<Option<ConsentState>, BlockDBError> {
        self.consent_store().status(subject_id, purpose).await
    }

    /// Full immutable consent history for a (subject, purpose).
    pub async fn consent_history(
        &self,
        subject_id: &str,
        purpose: &str,
    ) -> Result<Vec<ConsentEvent>, BlockDBError> {
        self.consent_store().history(subject_id, purpose).await
    }

    /// Latest consent state per purpose for a subject.
    pub async fn consent_list(
        &self,
        subject_id: &str,
    ) -> Result<Vec<ConsentState>, BlockDBError> {
        self.consent_store().list_for_subject(subject_id).await
    }

    /// Prefix scan over the local store (for the general single-write KV use case).
    pub async fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, BlockDBError> {
        self.storage.scan_prefix(prefix).await
    }

    /// Stop this node's consensus loop. Combined with resolving the `start` shutdown
    /// future (which stops the HTTP server), this fully quiesces the node — used to
    /// simulate a crash before restarting from the same data directory.
    pub async fn stop(&self) {
        self.raft.stop().await;
    }

    /// Add a node to the cluster at runtime (leader-only; replicated through the log).
    pub async fn add_node(&self, node_id: &str, host: &str, port: u16) -> Result<(), BlockDBError> {
        use crate::consensus::ConsensusEngine;
        let result = self
            .raft
            .add_node(
                NodeId::from_string(node_id.to_string()),
                NodeAddress::new(host.to_string(), port),
            )
            .await;
        self.audit_membership("cluster.add_node", node_id, &format!("{}:{}", host, port), &result);
        result
    }

    /// Remove a node from the cluster at runtime (leader-only; replicated through the log).
    pub async fn remove_node(&self, node_id: &str) -> Result<(), BlockDBError> {
        use crate::consensus::ConsensusEngine;
        let result = self
            .raft
            .remove_node(&NodeId::from_string(node_id.to_string()))
            .await;
        self.audit_membership("cluster.remove_node", node_id, "", &result);
        result
    }

    fn audit_membership(&self, action: &str, target: &str, detail: &str, result: &Result<(), BlockDBError>) {
        if let Some(log) = &self.audit {
            let (outcome, d) = match result {
                Ok(()) => (crate::audit::Outcome::Success, detail.to_string()),
                Err(e) => (crate::audit::Outcome::Failure, e.to_string()),
            };
            log.log(action, Some(&self.node_id.0), Some(target), outcome, Some(&d));
        }
    }

    async fn forward_write(
        &self,
        leader_addr: &NodeAddress,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), BlockDBError> {
        let body = serde_json::to_vec(&KvWriteRequest {
            key: String::from_utf8_lossy(key).to_string(),
            value: String::from_utf8_lossy(value).to_string(),
        })
        .map_err(|e| BlockDBError::InvalidData(e.to_string()))?;

        self.metrics.forwarded_writes_total.fetch_add(1, Ordering::Relaxed);
        let uri = format!(
            "{}://{}:{}/kv",
            self.peer_scheme(),
            leader_addr.host,
            leader_addr.port
        );
        let mut builder = Request::post(&uri).header("content-type", "application/json");
        if let Some(token) = &self.security.api_token {
            builder = builder.header(hyper::header::AUTHORIZATION, format!("Bearer {}", token));
        }
        if let Some(secret) = &self.security.cluster_secret {
            builder = builder.header(CLUSTER_AUTH_HEADER, secret);
        }
        let req = builder
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| BlockDBError::ApiError(e.to_string()))?;

        let resp = tokio::time::timeout(self.forward_timeout, self.http.request(req))
            .await
            .map_err(|_| BlockDBError::ConsensusError("forward to leader timed out".to_string()))?
            .map_err(|e| BlockDBError::ConsensusError(format!("forward to leader failed: {}", e)))?;

        if resp.status().is_success() {
            let _ = resp.into_body().collect().await;
            Ok(())
        } else {
            let status = resp.status();
            let bytes = resp
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            Err(BlockDBError::ConsensusError(format!(
                "leader rejected write ({}): {}",
                status,
                String::from_utf8_lossy(&bytes)
            )))
        }
    }

    /// Forward a linearizable read to the leader's `/kv?...&linearizable=true`.
    async fn forward_read(
        &self,
        leader_addr: &NodeAddress,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, BlockDBError> {
        let uri = format!(
            "{}://{}:{}/kv?key={}&linearizable=true",
            self.peer_scheme(),
            leader_addr.host,
            leader_addr.port,
            urlencode(&String::from_utf8_lossy(key))
        );
        let mut builder = Request::get(&uri);
        if let Some(token) = &self.security.api_token {
            builder = builder.header(hyper::header::AUTHORIZATION, format!("Bearer {}", token));
        }
        if let Some(secret) = &self.security.cluster_secret {
            builder = builder.header(CLUSTER_AUTH_HEADER, secret);
        }
        let req = builder
            .body(Full::new(Bytes::new()))
            .map_err(|e| BlockDBError::ApiError(e.to_string()))?;

        let resp = tokio::time::timeout(self.forward_timeout, self.http.request(req))
            .await
            .map_err(|_| BlockDBError::ConsensusError("read forward to leader timed out".to_string()))?
            .map_err(|e| {
                BlockDBError::ConsensusError(format!("read forward to leader failed: {}", e))
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            return Err(BlockDBError::ConsensusError(format!(
                "leader rejected read ({})",
                status
            )));
        }
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| BlockDBError::ApiError(e.to_string()))?
            .to_bytes();
        let read: KvReadResponse = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad read response: {}", e)))?;
        Ok(read.value.map(|v| v.into_bytes()))
    }

    // ---- HTTP handling ----

    async fn handle(self: Arc<Self>, req: Request<Incoming>) -> Response<RespBody> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let query = req.uri().query().unwrap_or("").to_string();

        self.metrics.requests_total.fetch_add(1, Ordering::Relaxed);

        // Authenticate before doing any work. `/status`, `/health`, `/healthz`, `/readyz`,
        // `/metrics`, and `/auth/login` are open; client data paths (`/kv`, `/consent/*`)
        // require either the static API token, an internal peer cluster secret, or a valid
        // Raft-replicated RBAC Bearer token with the required permission.
        let is_client_path = path == "/kv" || path.starts_with("/kv/") || path.starts_with("/consent");
        let is_admin_path = path.starts_with("/cluster/");
        let required_perm = match (&method, path.as_str()) {
            (&Method::POST, "/consent/erase") => crate::auth::Permission::Admin,
            (&Method::POST, _) => crate::auth::Permission::Write,
            _ => crate::auth::Permission::Read,
        };
        let auth = match (&method, path.as_str()) {
            (&Method::POST, "/raft/message") => self.check_cluster_auth(&req),
            // Cluster membership administration is gated by the inter-node secret.
            _ if is_admin_path => self.check_cluster_auth(&req),
            _ if is_client_path => self.check_client_auth(&req, required_perm),
            _ => Ok(()),
        };

        let result = match auth {
            Err(e) => {
                self.metrics.auth_failures_total.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
            Ok(()) => match (&method, path.as_str()) {
                (&Method::POST, "/raft/message") => self.handle_raft_message(req).await,
                (&Method::POST, "/auth/login") => self.handle_auth_login(req).await,
                (&Method::POST, "/auth/logout") => self.handle_auth_logout(req).await,
                (&Method::POST, "/auth/users") => self.handle_auth_create_user(req).await,
                (&Method::POST, "/auth/users/revoke") => self.handle_auth_revoke_user(req).await,
                (&Method::POST, "/kv") => self.handle_kv_write(req).await,
                (&Method::GET, "/kv") => self.handle_kv_read(&query).await,
                (&Method::GET, "/kv/scan") => self.handle_scan(&query).await,
                (&Method::POST, "/consent/grant") => self.handle_consent_write(req, true).await,
                (&Method::POST, "/consent/withdraw") => self.handle_consent_write(req, false).await,
                (&Method::POST, "/consent/erase") => self.handle_consent_erase(req).await,
                (&Method::GET, "/consent/status") => self.handle_consent_status(&query).await,
                (&Method::GET, "/consent/history") => self.handle_consent_history(&query).await,
                (&Method::GET, "/consent/list") => self.handle_consent_list(&query).await,
                (&Method::GET, "/consent/export") => self.handle_consent_export(&query).await,
                (&Method::POST, "/cluster/add-node") => self.handle_add_node(req).await,
                (&Method::POST, "/cluster/remove-node") => self.handle_remove_node(req).await,
                (&Method::GET, "/status") => self.handle_status().await,
                (&Method::GET, "/healthz") => Ok(json(
                    StatusCode::OK,
                    &serde_json::json!({
                        "status": "alive",
                        "node_id": self.node_id.0,
                        "uptime_secs": self.start_time.elapsed().as_secs(),
                    }),
                )),
                (&Method::GET, "/health") | (&Method::GET, "/readyz") => self.handle_health().await,
                (&Method::GET, "/metrics") => Ok(self.handle_metrics().await),
                _ => Ok(json(StatusCode::NOT_FOUND, &serde_json::json!({"error": "not found"}))),
            },
        };

        result.unwrap_or_else(|e| {
            let status = match &e {
                BlockDBError::AuthError(
                    crate::auth::AuthError::InsufficientPermissions { .. }
                    | crate::auth::AuthError::PermissionDenied { .. },
                ) => StatusCode::FORBIDDEN,
                BlockDBError::AuthError(_) | BlockDBError::Unauthorized(_) => {
                    StatusCode::UNAUTHORIZED
                }
                BlockDBError::DuplicateKey(_) => StatusCode::CONFLICT,
                BlockDBError::InvalidData(_) => StatusCode::BAD_REQUEST,
                BlockDBError::ConsensusError(_) => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            if status == StatusCode::INTERNAL_SERVER_ERROR {
                warn!(error = %e, "cluster request failed");
                json(status, &serde_json::json!({"success": false, "error": "internal server error"}))
            } else {
                json(status, &serde_json::json!({"success": false, "error": e.to_string()}))
            }
        })
    }

    /// Reject inter-node Raft RPCs that don't carry the shared cluster secret.
    fn check_cluster_auth(&self, req: &Request<Incoming>) -> Result<(), BlockDBError> {
        let expected = match &self.security.cluster_secret {
            Some(s) => s,
            None => return Ok(()),
        };
        let presented = req
            .headers()
            .get(CLUSTER_AUTH_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
            Ok(())
        } else {
            Err(BlockDBError::Unauthorized(
                "invalid or missing cluster secret".to_string(),
            ))
        }
    }

    /// Authenticate client KV/consent requests via static API token, internal peer cluster
    /// secret (for follower-to-leader forwarding), or Raft-replicated RBAC Bearer token.
    fn check_client_auth(
        &self,
        req: &Request<Incoming>,
        required: crate::auth::Permission,
    ) -> Result<(), BlockDBError> {
        if self.security.api_token.is_none() && self.auth.is_none() {
            return Ok(());
        }
        // Allow trusted internal peer forwarding authenticated with cluster_secret.
        if let Some(secret) = &self.security.cluster_secret {
            if let Some(presented) = req
                .headers()
                .get(CLUSTER_AUTH_HEADER)
                .and_then(|v| v.to_str().ok())
            {
                if constant_time_eq(presented.as_bytes(), secret.as_bytes()) {
                    return Ok(());
                }
            }
        }
        let presented = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        if let Some(expected) = &self.security.api_token {
            if constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
                return Ok(());
            }
        }
        if let Some(auth) = &self.auth {
            if presented.is_empty() {
                return Err(BlockDBError::Unauthorized("missing bearer token".to_string()));
            }
            let ctx = auth
                .authenticate_with_token(presented)
                .map_err(BlockDBError::AuthError)?;
            if !ctx.has_permission(&required) {
                return Err(BlockDBError::AuthError(
                    crate::auth::AuthError::InsufficientPermissions {
                        user: ctx.user_id,
                        required,
                    },
                ));
            }
            return Ok(());
        }
        Err(BlockDBError::Unauthorized(
            "invalid or missing bearer token".to_string(),
        ))
    }

    async fn replicate_auth_state(&self, auth: &crate::auth::AuthManager) -> Result<(), BlockDBError> {
        if !self.raft.is_leader().await {
            return Err(BlockDBError::ConsensusError(
                "not leader: auth mutations must target the cluster leader".to_string(),
            ));
        }
        let state_bytes = auth
            .export_replicated_state()
            .map_err(BlockDBError::AuthError)?;
        self.raft
            .propose_log_op(LogOperation::AuthSync { state_bytes })
            .await
    }

    async fn handle_auth_login(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        #[derive(Deserialize)]
        struct LoginReq {
            username: String,
            password: String,
        }
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| BlockDBError::InvalidData("cluster RBAC is not enabled".to_string()))?;
        if !self.raft.is_leader().await {
            return Err(BlockDBError::ConsensusError(
                "not leader: send /auth/login to the cluster leader".to_string(),
            ));
        }
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let body: LoginReq = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad login request: {}", e)))?;
        let auth_clone = auth.clone();
        let username = body.username;
        let password = body.password;
        let ctx = tokio::task::spawn_blocking(move || auth_clone.authenticate(&username, &password))
            .await
            .map_err(|e| BlockDBError::ApiError(format!("auth task failed: {}", e)))?
            .map_err(BlockDBError::AuthError)?;
        self.replicate_auth_state(auth).await?;
        Ok(json(
            StatusCode::OK,
            &serde_json::json!({
                "success": true,
                "token": ctx.session_id,
                "user_id": ctx.user_id,
                "expires_at": ctx.expires_at,
            }),
        ))
    }

    async fn handle_auth_logout(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| BlockDBError::InvalidData("cluster RBAC is not enabled".to_string()))?;
        let token = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| BlockDBError::Unauthorized("missing bearer token".to_string()))?;
        auth.logout(token).map_err(BlockDBError::AuthError)?;
        self.replicate_auth_state(auth).await?;
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true})))
    }

    async fn handle_auth_create_user(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        #[derive(Deserialize)]
        struct CreateUserReq {
            username: String,
            password: String,
            permissions: Vec<String>,
        }
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| BlockDBError::InvalidData("cluster RBAC is not enabled".to_string()))?;
        let token = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| BlockDBError::Unauthorized("missing bearer token".to_string()))?;
        let caller = auth
            .authenticate_with_token(token)
            .map_err(BlockDBError::AuthError)?;
        if !caller.has_permission(&crate::auth::Permission::Admin) {
            return Err(BlockDBError::AuthError(
                crate::auth::AuthError::InsufficientPermissions {
                    user: caller.user_id,
                    required: crate::auth::Permission::Admin,
                },
            ));
        }
        if !self.raft.is_leader().await {
            return Err(BlockDBError::ConsensusError(
                "not leader: send /auth/users to the cluster leader".to_string(),
            ));
        }
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let body: CreateUserReq = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad create-user request: {}", e)))?;
        let mut perms = crate::auth::PermissionSet::new();
        for p in &body.permissions {
            match p.to_ascii_lowercase().as_str() {
                "read" => perms.add_permission(crate::auth::Permission::Read),
                "write" => perms.add_permission(crate::auth::Permission::Write),
                "admin" => perms.add_permission(crate::auth::Permission::Admin),
                other => {
                    return Err(BlockDBError::InvalidData(format!(
                        "unknown permission '{}'",
                        other
                    )))
                }
            }
        }
        let auth_clone = auth.clone();
        let username = body.username.clone();
        let password = body.password;
        let created_by = caller.user_id;
        tokio::task::spawn_blocking(move || {
            auth_clone.create_user(username, &password, perms, Some(created_by), 0)
        })
        .await
        .map_err(|e| BlockDBError::ApiError(format!("auth task failed: {}", e)))?
        .map_err(BlockDBError::AuthError)?;
        self.replicate_auth_state(auth).await?;
        Ok(json(
            StatusCode::CREATED,
            &serde_json::json!({"success": true, "username": body.username}),
        ))
    }

    async fn handle_auth_revoke_user(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        #[derive(Deserialize)]
        struct RevokeReq {
            username: String,
            reason: Option<String>,
        }
        let auth = self
            .auth
            .as_ref()
            .ok_or_else(|| BlockDBError::InvalidData("cluster RBAC is not enabled".to_string()))?;
        let token = req
            .headers()
            .get(hyper::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| BlockDBError::Unauthorized("missing bearer token".to_string()))?;
        let caller = auth
            .authenticate_with_token(token)
            .map_err(BlockDBError::AuthError)?;
        if !caller.has_permission(&crate::auth::Permission::Admin) {
            return Err(BlockDBError::AuthError(
                crate::auth::AuthError::InsufficientPermissions {
                    user: caller.user_id,
                    required: crate::auth::Permission::Admin,
                },
            ));
        }
        if !self.raft.is_leader().await {
            return Err(BlockDBError::ConsensusError(
                "not leader: send /auth/users/revoke to the cluster leader".to_string(),
            ));
        }
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let body: RevokeReq = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad revoke request: {}", e)))?;
        auth.revoke_user(&body.username, &caller.user_id, body.reason)
            .map_err(BlockDBError::AuthError)?;
        self.replicate_auth_state(auth).await?;
        Ok(json(
            StatusCode::OK,
            &serde_json::json!({"success": true, "revoked": body.username}),
        ))
    }

    async fn handle_raft_message(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        let bytes = read_bounded_body(req, MAX_RAFT_BODY_BYTES).await?;
        let envelope: RaftEnvelope = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad raft envelope: {}", e)))?;
        self.metrics.raft_messages_total.fetch_add(1, Ordering::Relaxed);
        self.raft.inject(envelope.from, envelope.message);
        Ok(json(StatusCode::OK, &serde_json::json!({"ok": true})))
    }

    async fn handle_kv_write(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let write: KvWriteRequest = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad write request: {}", e)))?;

        self.metrics.kv_writes_total.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = self.put(write.key.as_bytes(), write.value.as_bytes()).await {
            self.metrics.write_errors_total.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        Ok(json(
            StatusCode::OK,
            &KvWriteResponse {
                success: true,
                message: "written".to_string(),
            },
        ))
    }

    async fn handle_kv_read(&self, query: &str) -> Result<Response<RespBody>, BlockDBError> {
        let key = query
            .split('&')
            .find_map(|p| p.strip_prefix("key="))
            .ok_or_else(|| BlockDBError::InvalidData("missing 'key' parameter".to_string()))?;
        let key = urldecode(key);
        let linearizable = query
            .split('&')
            .any(|p| p == "linearizable=true" || p == "linearizable=1");

        self.metrics.kv_reads_total.fetch_add(1, Ordering::Relaxed);
        let value = if linearizable {
            self.get_linearizable(key.as_bytes()).await?
        } else {
            self.get(key.as_bytes()).await?
        };
        Ok(json(
            StatusCode::OK,
            &KvReadResponse {
                success: true,
                found: value.is_some(),
                value: value.map(|v| String::from_utf8_lossy(&v).to_string()),
            },
        ))
    }

    async fn handle_scan(&self, query: &str) -> Result<Response<RespBody>, BlockDBError> {
        let prefix = query_param(query, "prefix").unwrap_or_default();
        let limit = query_param(query, "limit")
            .and_then(|l| l.parse::<usize>().ok())
            .unwrap_or(1000)
            .min(10_000);
        let linearizable = query
            .split('&')
            .any(|p| p == "linearizable=true" || p == "linearizable=1");
        if linearizable {
            if self.raft.is_leader().await {
                self.raft.linearizable_barrier().await?;
            } else {
                return Err(BlockDBError::ConsensusError(
                    "not leader: linearizable scan must target the leader".to_string(),
                ));
            }
        }
        self.metrics.kv_reads_total.fetch_add(1, Ordering::Relaxed);
        let mut entries = self.scan_prefix(prefix.as_bytes()).await?;
        entries.truncate(limit);
        let items: Vec<serde_json::Value> = entries
            .into_iter()
            .map(|(k, v)| {
                serde_json::json!({
                    "key": String::from_utf8_lossy(&k),
                    "value": String::from_utf8_lossy(&v),
                })
            })
            .collect();
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "count": items.len(), "items": items})))
    }

    async fn handle_consent_write(
        &self,
        req: Request<Incoming>,
        grant: bool,
    ) -> Result<Response<RespBody>, BlockDBError> {
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let r: ConsentWriteRequest = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad consent request: {}", e)))?;
        let metadata = r.metadata.unwrap_or_default();
        self.metrics.kv_writes_total.fetch_add(1, Ordering::Relaxed);
        let event = if grant {
            self.consent_grant_with_expiry(&r.subject_id, &r.purpose, metadata, r.expires_at_ms)
                .await
        } else {
            self.consent_withdraw(&r.subject_id, &r.purpose, metadata).await
        };
        match event {
            Ok(ev) => Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "event": ev}))),
            Err(e) => {
                self.metrics.write_errors_total.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    async fn handle_consent_status(&self, query: &str) -> Result<Response<RespBody>, BlockDBError> {
        let subject = query_param(query, "subject")
            .ok_or_else(|| BlockDBError::InvalidData("missing 'subject'".to_string()))?;
        let purpose = query_param(query, "purpose")
            .ok_or_else(|| BlockDBError::InvalidData("missing 'purpose'".to_string()))?;
        let state = self.consent_status(&subject, &purpose).await?;
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "state": state})))
    }

    async fn handle_consent_history(&self, query: &str) -> Result<Response<RespBody>, BlockDBError> {
        let subject = query_param(query, "subject")
            .ok_or_else(|| BlockDBError::InvalidData("missing 'subject'".to_string()))?;
        let purpose = query_param(query, "purpose")
            .ok_or_else(|| BlockDBError::InvalidData("missing 'purpose'".to_string()))?;
        let events = self.consent_history(&subject, &purpose).await?;
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "events": events})))
    }

    async fn handle_consent_list(&self, query: &str) -> Result<Response<RespBody>, BlockDBError> {
        let subject = query_param(query, "subject")
            .ok_or_else(|| BlockDBError::InvalidData("missing 'subject'".to_string()))?;
        let states = self.consent_list(&subject).await?;
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "states": states})))
    }

    async fn handle_add_node(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let r: AddNodeRequest = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad add-node request: {}", e)))?;
        self.add_node(&r.node_id, &r.host, r.port).await?;
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "added": r.node_id})))
    }

    async fn handle_remove_node(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let r: RemoveNodeRequest = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad remove-node request: {}", e)))?;
        self.remove_node(&r.node_id).await?;
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "removed": r.node_id})))
    }

    async fn handle_consent_export(&self, query: &str) -> Result<Response<RespBody>, BlockDBError> {
        let subject = query_param(query, "subject")
            .ok_or_else(|| BlockDBError::InvalidData("missing 'subject'".to_string()))?;
        let export = self.consent_export(&subject).await?;
        Ok(json(StatusCode::OK, &serde_json::json!({"success": true, "export": export})))
    }

    async fn handle_consent_erase(&self, req: Request<Incoming>) -> Result<Response<RespBody>, BlockDBError> {
        #[derive(Deserialize)]
        struct EraseReq {
            subject_id: String,
        }
        let bytes = read_bounded_body(req, MAX_CLIENT_BODY_BYTES).await?;
        let r: EraseReq = serde_json::from_slice(&bytes)
            .map_err(|e| BlockDBError::InvalidData(format!("bad erase request: {}", e)))?;
        let erased = self.consent_erase(&r.subject_id).await?;
        Ok(json(
            StatusCode::OK,
            &serde_json::json!({"success": true, "subject_id": r.subject_id, "erased": erased}),
        ))
    }

    async fn handle_status(&self) -> Result<Response<RespBody>, BlockDBError> {
        let is_leader = self.raft.is_leader().await;
        let leader_id = self.raft.get_leader().await.map(|n| n.0);
        let cluster_size = self.raft.active_peers().await.len() + 1;
        Ok(json(
            StatusCode::OK,
            &ClusterStatus {
                node_id: self.node_id.0.clone(),
                is_leader,
                leader_id,
                cluster_size,
            },
        ))
    }

    /// Readiness probe (`/health` and `/readyz`). Reports ready when the local store
    /// passes its integrity check and the node currently knows a leader. For liveness
    /// (which must not kill pods during leader election), use `/healthz`.
    async fn handle_health(&self) -> Result<Response<RespBody>, BlockDBError> {
        let integrity_ok = self.storage.verify_integrity().await.unwrap_or(false);
        let leader = self.raft.get_leader().await;
        let healthy = integrity_ok && leader.is_some();
        let code = if healthy {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        Ok(json(
            code,
            &serde_json::json!({
                "status": if healthy { "healthy" } else { "degraded" },
                "integrity_verified": integrity_ok,
                "has_leader": leader.is_some(),
                "is_leader": self.raft.is_leader().await,
                "uptime_secs": self.start_time.elapsed().as_secs(),
            }),
        ))
    }

    /// Prometheus text-format metrics. Open (no auth) for scrapers.
    async fn handle_metrics(&self) -> Response<RespBody> {
        let m = &self.metrics;
        let is_leader = if self.raft.is_leader().await { 1 } else { 0 };
        let has_leader = if self.raft.get_leader().await.is_some() { 1 } else { 0 };
        let cluster_size = (self.raft.active_peers().await.len() + 1) as u64;

        let mut out = String::new();
        let mut counter = |name: &str, help: &str, value: u64| {
            out.push_str(&format!(
                "# HELP {n} {h}\n# TYPE {n} counter\n{n} {v}\n",
                n = name,
                h = help,
                v = value
            ));
        };
        counter("blockdb_cluster_requests_total", "HTTP requests received", m.requests_total.load(Ordering::Relaxed));
        counter("blockdb_cluster_kv_writes_total", "KV write requests", m.kv_writes_total.load(Ordering::Relaxed));
        counter("blockdb_cluster_kv_reads_total", "KV read requests", m.kv_reads_total.load(Ordering::Relaxed));
        counter("blockdb_cluster_raft_messages_total", "Raft RPCs received", m.raft_messages_total.load(Ordering::Relaxed));
        counter("blockdb_cluster_forwarded_writes_total", "Writes forwarded to the leader", m.forwarded_writes_total.load(Ordering::Relaxed));
        counter("blockdb_cluster_write_errors_total", "Writes that failed", m.write_errors_total.load(Ordering::Relaxed));
        counter("blockdb_cluster_auth_failures_total", "Rejected unauthenticated requests", m.auth_failures_total.load(Ordering::Relaxed));

        let mut gauge = |name: &str, help: &str, value: u64| {
            out.push_str(&format!(
                "# HELP {n} {h}\n# TYPE {n} gauge\n{n} {v}\n",
                n = name,
                h = help,
                v = value
            ));
        };
        gauge("blockdb_cluster_is_leader", "1 if this node is the Raft leader", is_leader);
        gauge("blockdb_cluster_has_leader", "1 if a leader is currently known", has_leader);
        gauge("blockdb_cluster_size", "Active cluster size", cluster_size);
        gauge("blockdb_cluster_uptime_seconds", "Node uptime", self.start_time.elapsed().as_secs());

        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "text/plain; version=0.0.4")
            .body(Full::new(Bytes::from(out)))
            .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
    }
}

fn resolve_ca_path(tls: &TlsConfig) -> String {
    tls.ca_path
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("BLOCKDB_TLS_CA").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| tls.cert_path.clone())
}

fn load_root_store(ca_path: &str) -> Result<tokio_rustls::rustls::RootCertStore, BlockDBError> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::CertificateDer;
    use tokio_rustls::rustls::RootCertStore;

    let mut roots = RootCertStore::empty();
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(ca_path)
        .map_err(|e| BlockDBError::ApiError(format!("cannot open TLS CA/cert {}: {}", ca_path, e)))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| BlockDBError::ApiError(format!("bad TLS CA/cert PEM: {}", e)))?;
    let (added, _) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err(BlockDBError::ApiError(format!(
            "no valid CA certificates found in {}",
            ca_path
        )));
    }
    Ok(roots)
}

/// Build a rustls `ClientConfig` for outbound inter-node HTTPS (Raft RPCs + leader
/// forwarding). Trusts `tls.ca_path` / `BLOCKDB_TLS_CA` (falling back to `tls.cert_path`).
/// When `tls.require_client_cert` is enabled, also presents this node's certificate and
/// private key for mutual TLS (mTLS) authentication.
fn load_client_tls_config(
    tls: &TlsConfig,
) -> Result<tokio_rustls::rustls::ClientConfig, BlockDBError> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::ClientConfig;

    let ca_path = resolve_ca_path(tls);
    let roots = load_root_store(&ca_path)?;

    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| BlockDBError::ApiError(format!("TLS protocol config error: {}", e)))?
        .with_root_certificates(roots);

    if tls.require_client_cert {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&tls.cert_path)
            .map_err(|e| {
                BlockDBError::ApiError(format!("cannot open mTLS client cert {}: {}", tls.cert_path, e))
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| BlockDBError::ApiError(format!("bad mTLS client cert PEM: {}", e)))?;
        let key = PrivateKeyDer::from_pem_file(&tls.key_path).map_err(|e| {
            BlockDBError::ApiError(format!("cannot load mTLS client key {}: {}", tls.key_path, e))
        })?;
        builder
            .with_client_auth_cert(certs, key)
            .map_err(|e| BlockDBError::ApiError(format!("invalid mTLS client cert/key: {}", e)))
    } else {
        Ok(builder.with_no_client_auth())
    }
}

/// Load a rustls `ServerConfig` from PEM cert-chain and private-key files.
/// Accepts PKCS#8, PKCS#1 (RSA), or SEC1 (EC) private keys. When `tls.require_client_cert`
/// is true, enforces mutual TLS (mTLS) against `tls.ca_path` / `BLOCKDB_TLS_CA`.
fn load_server_tls_config(
    tls: &TlsConfig,
) -> Result<tokio_rustls::rustls::ServerConfig, BlockDBError> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::server::WebPkiClientVerifier;
    use tokio_rustls::rustls::ServerConfig;

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&tls.cert_path)
        .map_err(|e| {
            BlockDBError::ApiError(format!("cannot open TLS cert {}: {}", tls.cert_path, e))
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| BlockDBError::ApiError(format!("bad TLS cert PEM: {}", e)))?;
    if certs.is_empty() {
        return Err(BlockDBError::ApiError(format!(
            "no certificates found in {}",
            tls.cert_path
        )));
    }

    let key = PrivateKeyDer::from_pem_file(&tls.key_path).map_err(|e| {
        BlockDBError::ApiError(format!("cannot load TLS key {}: {}", tls.key_path, e))
    })?;

    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let base = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| BlockDBError::ApiError(format!("TLS protocol config error: {}", e)))?;

    if tls.require_client_cert {
        let ca_path = resolve_ca_path(tls);
        let roots = load_root_store(&ca_path)?;
        let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
            .build()
            .map_err(|e| BlockDBError::ApiError(format!("mTLS client verifier error: {}", e)))?;
        base.with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
            .map_err(|e| BlockDBError::ApiError(format!("invalid mTLS server cert/key: {}", e)))
    } else {
        base.with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| BlockDBError::ApiError(format!("invalid TLS cert/key: {}", e)))
    }
}

/// Percent-encode everything but unreserved URL characters, so arbitrary key bytes
/// survive a round-trip through the `key=` query parameter.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Extract and percent-decode a query parameter value by name.
fn query_param(query: &str, name: &str) -> Option<String> {
    let prefix = format!("{}=", name);
    query
        .split('&')
        .find_map(|p| p.strip_prefix(&prefix))
        .map(urldecode)
}

/// Reverse of `urlencode`. Invalid escapes are passed through unchanged.
fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn json<T: Serialize>(status: StatusCode, body: &T) -> Response<RespBody> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(payload)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

/// Build a `ClusterConfig` from this node's identity and a peer list.
pub fn build_cluster_config(
    node_id: &str,
    host: &str,
    port: u16,
    peers: &[(String, String, u16)],
    heartbeat: Duration,
    election_timeout: Duration,
) -> ClusterConfig {
    let mut config = ClusterConfig::new(
        NodeId::from_string(node_id.to_string()),
        NodeAddress::new(host.to_string(), port),
    );
    config.heartbeat_interval = heartbeat;
    config.election_timeout = election_timeout;
    for (id, phost, pport) in peers {
        if id != node_id {
            config.add_peer(
                NodeId::from_string(id.clone()),
                NodeAddress::new(phost.clone(), *pport),
            );
        }
    }
    if config.peers.is_empty() {
        warn!("cluster configured with no peers; running as a single-node cluster");
    }
    config
}
