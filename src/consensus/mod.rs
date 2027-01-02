use std::collections::HashMap;
use std::time::Duration;
use serde::{Serialize, Deserialize};
use uuid::Uuid;

pub mod raft;
pub mod log_entry;
pub mod transport;
pub mod persistence;

/// A replicated state machine that applies committed Raft log entries.
///
/// The Raft layer guarantees each committed entry is applied exactly once, in log
/// order, on every node — giving all nodes an identical, consistent view of the data.
#[async_trait::async_trait]
pub trait StateMachine: Send + Sync {
    async fn apply(&self, entry: &log_entry::LogEntry) -> Result<(), crate::error::BlockDBError>;

    /// Serialize the full committed state, for transfer to a follower that has fallen
    /// too far behind to catch up from the log (InstallSnapshot). Default: empty — a
    /// state machine that opts out of snapshot transfer.
    async fn snapshot(&self) -> Result<Vec<u8>, crate::error::BlockDBError> {
        Ok(Vec::new())
    }

    /// Install a snapshot produced by `snapshot()` on this node, replacing/merging into
    /// local state. Default: no-op.
    async fn restore(&self, _data: &[u8]) -> Result<(), crate::error::BlockDBError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeId(pub String);

impl NodeId {
    pub fn new() -> Self {
        NodeId(Uuid::new_v4().to_string())
    }
    
    pub fn from_string(s: String) -> Self {
        NodeId(s)
    }
}

impl Default for NodeId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeAddress {
    pub host: String,
    pub port: u16,
}

impl NodeAddress {
    pub fn new(host: String, port: u16) -> Self {
        NodeAddress { host, port }
    }
    
    pub fn to_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterConfig {
    pub node_id: NodeId,
    pub address: NodeAddress,
    pub peers: HashMap<NodeId, NodeAddress>,
    pub heartbeat_interval: Duration,
    pub election_timeout: Duration,
    /// How many applied log entries to retain before compacting older ones. A follower
    /// that falls further behind than this is caught up via InstallSnapshot.
    pub compaction_retention: u64,
}

impl ClusterConfig {
    pub fn new(node_id: NodeId, address: NodeAddress) -> Self {
        ClusterConfig {
            node_id,
            address,
            peers: HashMap::new(),
            heartbeat_interval: Duration::from_millis(150),
            election_timeout: Duration::from_millis(300),
            compaction_retention: 10_000,
        }
    }
    
    pub fn add_peer(&mut self, node_id: NodeId, address: NodeAddress) {
        self.peers.insert(node_id, address);
    }
    
    pub fn cluster_size(&self) -> usize {
        self.peers.len() + 1 // +1 for this node
    }
    
    pub fn majority(&self) -> usize {
        (self.cluster_size() / 2) + 1
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RaftState {
    Follower,
    Candidate,
    Leader,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Term(pub u64);

impl Term {
    pub fn new() -> Self {
        Term(0)
    }
    
    pub fn increment(&mut self) {
        self.0 += 1;
    }
    
    pub fn update(&mut self, other: &Term) -> bool {
        if other.0 > self.0 {
            self.0 = other.0;
            true
        } else {
            false
        }
    }
}

impl Default for Term {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConsensusMessage {
    RequestVote {
        term: Term,
        candidate_id: NodeId,
        last_log_index: u64,
        last_log_term: Term,
    },
    RequestVoteResponse {
        term: Term,
        vote_granted: bool,
    },
    AppendEntries {
        term: Term,
        leader_id: NodeId,
        prev_log_index: u64,
        prev_log_term: Term,
        entries: Vec<log_entry::LogEntry>,
        leader_commit: u64,
    },
    AppendEntriesResponse {
        term: Term,
        success: bool,
        match_index: u64,
    },
    InstallSnapshot {
        term: Term,
        leader_id: NodeId,
        last_included_index: u64,
        last_included_term: Term,
        /// Cluster membership as of the snapshot point.
        membership: Vec<(String, String, u16)>,
        /// Serialized state-machine snapshot.
        data: Vec<u8>,
    },
    InstallSnapshotResponse {
        term: Term,
        /// The follower's last index after installing (so the leader can advance it).
        last_index: u64,
    },
    ClientRequest {
        operation: crate::transaction::Operation,
        request_id: Uuid,
    },
    ClientResponse {
        request_id: Uuid,
        success: bool,
        error: Option<String>,
    },
}

#[async_trait::async_trait]
pub trait ConsensusEngine: Send + Sync {
    async fn propose(&self, operation: crate::transaction::Operation) -> Result<(), crate::error::BlockDBError>;
    async fn is_leader(&self) -> bool;
    async fn get_leader(&self) -> Option<NodeId>;
    async fn add_node(&self, node_id: NodeId, address: NodeAddress) -> Result<(), crate::error::BlockDBError>;
    async fn remove_node(&self, node_id: &NodeId) -> Result<(), crate::error::BlockDBError>;
    fn as_any(&self) -> &dyn std::any::Any;
}

#[derive(Debug)]
pub struct ConsensusState {
    pub state: RaftState,
    pub current_term: Term,
    pub voted_for: Option<NodeId>,
    pub last_heartbeat: std::time::Instant,
    pub leader_id: Option<NodeId>,
}

impl ConsensusState {
    pub fn new() -> Self {
        ConsensusState {
            state: RaftState::Follower,
            current_term: Term::new(),
            voted_for: None,
            last_heartbeat: std::time::Instant::now(),
            leader_id: None,
        }
    }
    
    pub fn become_follower(&mut self, term: Term, leader_id: Option<NodeId>) {
        self.state = RaftState::Follower;
        self.current_term = term;
        self.voted_for = None;
        self.leader_id = leader_id;
        self.last_heartbeat = std::time::Instant::now();
    }
    
    pub fn become_candidate(&mut self) {
        self.state = RaftState::Candidate;
        self.current_term.increment();
        self.voted_for = None;
        self.leader_id = None;
        self.last_heartbeat = std::time::Instant::now();
    }
    
    pub fn become_leader(&mut self, node_id: NodeId) {
        self.state = RaftState::Leader;
        self.leader_id = Some(node_id.clone());
        // Raft safety: NEVER clear voted_for when becoming leader in the current term.
        // Keeping voted_for = Some(self) guarantees a leader can never grant a second
        // vote to a rival candidate in the same term.
        if self.voted_for.is_none() {
            self.voted_for = Some(node_id);
        }
        self.last_heartbeat = std::time::Instant::now();
    }
    
    pub fn is_election_timeout(&self, timeout: Duration) -> bool {
        self.last_heartbeat.elapsed() > timeout
    }
}

impl Default for ConsensusState {
    fn default() -> Self {
        Self::new()
    }
}