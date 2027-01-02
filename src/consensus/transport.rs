//! Network transport for Raft consensus messages.
//!
//! Raft is a message-passing protocol: nodes exchange RequestVote / AppendEntries
//! messages (and their responses). This module abstracts *how* those messages travel
//! so the core state machine in `raft.rs` stays transport-agnostic and testable.
//!
//! The production transport is HTTP: each message is POSTed as JSON to the target
//! node's `/raft/message` endpoint (served by the cluster server). Delivery is
//! best-effort and fire-and-forget with a short timeout — Raft is designed to
//! tolerate dropped, delayed, and reordered messages, so a failed send simply means
//! the sender will retry on the next heartbeat/election tick.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use tokio::time::timeout;

use crate::consensus::{ConsensusMessage, NodeAddress, NodeId};

/// Pooled HTTP/HTTPS client type shared by Raft transport and cluster leader forwarding.
pub type ClusterHttpClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// Wire envelope: identifies the sender so the receiver knows where to reply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RaftEnvelope {
    pub from: NodeId,
    pub message: ConsensusMessage,
}

/// Abstraction over the medium used to deliver Raft messages to peers.
#[async_trait::async_trait]
pub trait RaftTransport: Send + Sync {
    async fn send(&self, target: &NodeAddress, from: NodeId, message: ConsensusMessage);
}

/// A transport that drops everything. Used for single-node/local setups and tests
/// that don't exercise networking.
pub struct NoopTransport;

#[async_trait::async_trait]
impl RaftTransport for NoopTransport {
    async fn send(&self, _target: &NodeAddress, _from: NodeId, _message: ConsensusMessage) {}
}

/// Header carrying the pre-shared cluster secret on inter-node Raft RPCs.
pub const CLUSTER_AUTH_HEADER: &str = "x-cluster-auth";

/// HTTP/HTTPS transport: POSTs each message to `http(s)://<host>:<port>/raft/message`.
pub struct HttpRaftTransport {
    timeout: Duration,
    /// Pre-shared secret attached to every outbound Raft RPC so peers can reject
    /// forged consensus messages. `None` = unauthenticated (dev/single-node).
    cluster_secret: Option<String>,
    /// When true, outbound Raft RPCs use `https://`.
    use_tls: bool,
    /// A single pooled HTTP/HTTPS client reused for every peer, so Raft RPCs ride on
    /// kept-alive connections instead of a fresh TCP+TLS handshake per heartbeat.
    client: ClusterHttpClient,
}

/// Build a pooled HTTP/HTTPS client. When `tls_config` is provided, uses it for HTTPS
/// connections (allowing custom/self-signed cluster CAs); otherwise uses webpki roots.
pub fn build_cluster_http_client(
    tls_config: Option<tokio_rustls::rustls::ClientConfig>,
) -> ClusterHttpClient {
    let connector = match tls_config {
        Some(cfg) => HttpsConnectorBuilder::new()
            .with_tls_config(cfg)
            .https_or_http()
            .enable_http1()
            .build(),
        None => {
            #[allow(deprecated)]
            let provider = tokio_rustls::rustls::crypto::ring::default_provider();
            HttpsConnectorBuilder::new()
                .with_provider_and_webpki_roots(provider)
                .expect("ring default provider with webpki roots")
                .https_or_http()
                .enable_http1()
                .build()
        }
    };
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(8)
        .build(connector)
}

impl HttpRaftTransport {
    pub fn new() -> Self {
        HttpRaftTransport {
            timeout: Duration::from_millis(500),
            cluster_secret: None,
            use_tls: false,
            client: build_cluster_http_client(None),
        }
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        HttpRaftTransport {
            timeout,
            cluster_secret: None,
            use_tls: false,
            client: build_cluster_http_client(None),
        }
    }

    /// Transport that signs every outbound Raft RPC with `cluster_secret`.
    pub fn with_secret(timeout: Duration, cluster_secret: Option<String>) -> Self {
        HttpRaftTransport {
            timeout,
            cluster_secret,
            use_tls: false,
            client: build_cluster_http_client(None),
        }
    }

    /// Transport supporting both `cluster_secret` and outbound TLS (`https://`).
    pub fn with_secret_and_tls(
        timeout: Duration,
        cluster_secret: Option<String>,
        tls_config: Option<tokio_rustls::rustls::ClientConfig>,
    ) -> Self {
        let use_tls = tls_config.is_some();
        HttpRaftTransport {
            timeout,
            cluster_secret,
            use_tls,
            client: build_cluster_http_client(tls_config),
        }
    }
}

impl Default for HttpRaftTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl RaftTransport for HttpRaftTransport {
    async fn send(&self, target: &NodeAddress, from: NodeId, message: ConsensusMessage) {
        let envelope = RaftEnvelope { from, message };
        let body = match serde_json::to_vec(&envelope) {
            Ok(b) => b,
            Err(_) => return,
        };
        let scheme = if self.use_tls { "https" } else { "http" };
        let uri = format!("{}://{}:{}/raft/message", scheme, target.host, target.port);
        let mut builder = Request::post(&uri).header("content-type", "application/json");
        if let Some(secret) = &self.cluster_secret {
            builder = builder.header(CLUSTER_AUTH_HEADER, secret);
        }
        let req = match builder.body(Full::new(Bytes::from(body))) {
            Ok(r) => r,
            Err(_) => return,
        };

        // Best-effort: a timeout or connection error is fine — Raft retries.
        // Drain the response body so Hyper returns the TCP/TLS connection to the pool.
        match timeout(self.timeout, self.client.request(req)).await {
            Ok(Ok(resp)) => {
                let _ = timeout(Duration::from_millis(200), resp.into_body().collect()).await;
            }
            Ok(Err(e)) => {
                tracing::debug!(%uri, error = %e, "raft transport send failed");
            }
            Err(_) => {
                tracing::debug!(%uri, "raft transport send timed out");
            }
        }
    }
}
