use serde::{Deserialize, Serialize};

/// Replicated / signed database operation.
///
/// Multi-key transactions are intentionally not implemented on the replicated path;
/// every write is an independent linearizable Raft operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Operation {
    Put { key: Vec<u8>, value: Vec<u8> },
    Get { key: Vec<u8> },
    Delete { key: Vec<u8> }, // Reserved; append-only storage rejects deletes.
}

impl Operation {
    pub fn get_key(&self) -> &[u8] {
        match self {
            Operation::Put { key, .. } => key,
            Operation::Get { key } => key,
            Operation::Delete { key } => key,
        }
    }

    pub fn is_write_operation(&self) -> bool {
        matches!(self, Operation::Put { .. } | Operation::Delete { .. })
    }
}