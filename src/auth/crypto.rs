use crate::auth::{AuthError, PrivateKey, PublicKey, Signature};
use base64::Engine;
use ed25519_dalek::{Signature as Ed25519Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyPair {
    pub public_key: PublicKey,
    pub private_key: PrivateKey,
}

impl KeyPair {
    pub fn generate() -> Result<Self, AuthError> {
        let mut seed = [0u8; 32];
        OsRng.fill_bytes(&mut seed);

        let signing_key = SigningKey::from_bytes(&seed);
        let verifying_key = signing_key.verifying_key();

        Ok(Self {
            public_key: verifying_key.to_bytes().to_vec(),
            private_key: signing_key.to_bytes().to_vec(),
        })
    }

    pub fn from_private_key(private_key: &[u8]) -> Result<Self, AuthError> {
        let seed: [u8; 32] = private_key.try_into().map_err(|_| {
            AuthError::CryptographicError("Private key must be 32 bytes".to_string())
        })?;

        let signing_key = SigningKey::from_bytes(&seed);
        let verifying_key = signing_key.verifying_key();

        Ok(Self {
            public_key: verifying_key.to_bytes().to_vec(),
            private_key: signing_key.to_bytes().to_vec(),
        })
    }
}

pub struct CryptoUtils;

impl CryptoUtils {
    pub fn sign_data(data: &[u8], private_key: &PrivateKey) -> Result<Signature, AuthError> {
        let seed: [u8; 32] = private_key.as_slice().try_into().map_err(|_| {
            AuthError::CryptographicError("Private key must be 32 bytes".to_string())
        })?;

        let signing_key = SigningKey::from_bytes(&seed);
        let signature = signing_key.sign(data);
        Ok(signature.to_bytes().to_vec())
    }

    pub fn verify_signature(
        data: &[u8],
        signature: &[u8],
        public_key: &PublicKey,
    ) -> Result<bool, AuthError> {
        let pk_bytes: [u8; 32] = public_key.as_slice().try_into().map_err(|_| {
            AuthError::CryptographicError("Public key must be 32 bytes".to_string())
        })?;

        let sig_bytes: [u8; 64] = signature.try_into().map_err(|_| {
            AuthError::CryptographicError("Signature must be 64 bytes".to_string())
        })?;

        let verifying_key = VerifyingKey::from_bytes(&pk_bytes)
            .map_err(|e| AuthError::CryptographicError(e.to_string()))?;

        let sig = Ed25519Signature::from_bytes(&sig_bytes);

        Ok(verifying_key.verify(data, &sig).is_ok())
    }

    pub fn hash_data(data: &[u8]) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher.finalize().to_vec()
    }

    /// Constant-time byte-slice equality (resistant to timing side-channels).
    pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        let len_diff = a.len() ^ b.len();
        let max_len = a.len().max(b.len());
        let mut diff: u8 = if len_diff == 0 { 0 } else { 1 };
        for i in 0..max_len {
            let x = a.get(i).copied().unwrap_or(0);
            let y = b.get(i).copied().unwrap_or(0);
            diff |= x ^ y;
        }
        diff == 0
    }

    /// Hash a password with Argon2id (memory-hard), salted. Always derives a fixed
    /// 16-byte salt via SHA-256 if the caller provides fewer than 16 bytes so Argon2id
    /// never falls back to a weaker hash.
    pub fn hash_password(password: &str, salt: &[u8]) -> Vec<u8> {
        use argon2::password_hash::SaltString;
        use argon2::{Argon2, PasswordHasher};

        let mut salt16 = [0u8; 16];
        if salt.len() >= 16 {
            salt16.copy_from_slice(&salt[..16]);
        } else {
            let digest = Sha256::digest(salt);
            salt16.copy_from_slice(&digest[..16]);
        }

        let salt_b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(salt16);
        let salt_string =
            SaltString::from_b64(&salt_b64).expect("16-byte base64 salt is always valid");
        let argon2 = Argon2::default();
        let hash = argon2
            .hash_password(password.as_bytes(), &salt_string)
            .expect("Argon2id default parameters always succeed");
        hash.hash
            .expect("Argon2id output always contains a hash")
            .as_bytes()
            .to_vec()
    }

    pub fn generate_salt() -> [u8; 32] {
        let mut salt = [0u8; 32];
        OsRng.fill_bytes(&mut salt);
        salt
    }

    pub fn create_operation_hash(
        operation: &crate::transaction::Operation,
        user_id: &str,
        nonce: u64,
        timestamp: u64,
    ) -> Vec<u8> {
        let mut hasher = Sha256::new();

        // Length-prefix variable-length fields to prevent concatenation collisions.
        match operation {
            crate::transaction::Operation::Put { key, value } => {
                hasher.update(b"PUT\0");
                hasher.update((key.len() as u64).to_be_bytes());
                hasher.update(key);
                hasher.update((value.len() as u64).to_be_bytes());
                hasher.update(value);
            }
            crate::transaction::Operation::Get { key } => {
                hasher.update(b"GET\0");
                hasher.update((key.len() as u64).to_be_bytes());
                hasher.update(key);
            }
            crate::transaction::Operation::Delete { key } => {
                hasher.update(b"DELETE\0");
                hasher.update((key.len() as u64).to_be_bytes());
                hasher.update(key);
            }
        }

        // Add authentication context
        hasher.update((user_id.len() as u64).to_be_bytes());
        hasher.update(user_id.as_bytes());
        hasher.update(nonce.to_le_bytes());
        hasher.update(timestamp.to_le_bytes());

        hasher.finalize().to_vec()
    }
}