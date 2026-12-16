use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Mutex};
use uuid::Uuid;

use crate::error::{RuntimeError, RuntimeResult};

const MAX_APPROVAL_NONCE_BYTES: usize = 256;

/// Durable, process-independent one-time consumption of human approvals.
/// Records are deliberately retained after expiry: deleting them would permit
/// an old signed approval to become replayable.
pub trait ApprovalNonceStore: Send + Sync {
    fn consume(&self, approval_id: Uuid, nonce: &str, expires_at_ms: i64, now_ms: i64) -> RuntimeResult<()>;
}

pub struct SqliteApprovalNonceStore {
    connection: Mutex<Connection>,
}

impl SqliteApprovalNonceStore {
    pub fn open(path: impl AsRef<Path>) -> RuntimeResult<Self> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS consumed_approvals (
                approval_id TEXT PRIMARY KEY NOT NULL,
                nonce_digest TEXT NOT NULL UNIQUE,
                consumed_at_ms INTEGER NOT NULL,
                expires_at_ms INTEGER NOT NULL
            );"
        )?;
        Ok(Self { connection: Mutex::new(connection) })
    }
}

impl ApprovalNonceStore for SqliteApprovalNonceStore {
    fn consume(&self, approval_id: Uuid, nonce: &str, expires_at_ms: i64, now_ms: i64) -> RuntimeResult<()> {
        if approval_id.is_nil()
            || nonce.trim().is_empty()
            || nonce.len() > MAX_APPROVAL_NONCE_BYTES
            || expires_at_ms <= now_ms
        {
            return Err(RuntimeError::InvalidProof);
        }
        let digest = hex::encode(Sha256::digest(nonce.as_bytes()));
        let mut connection = self.connection.lock()
            .map_err(|_| RuntimeError::Integrity("approval nonce mutex poisoned".into()))?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT INTO consumed_approvals(approval_id,nonce_digest,consumed_at_ms,expires_at_ms)
             VALUES(?1,?2,?3,?4) ON CONFLICT DO NOTHING",
            params![approval_id.to_string(), digest, now_ms, expires_at_ms],
        )?;
        if inserted != 1 {
            return Err(RuntimeError::InvalidProof);
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn refuses_database_symlink_substitution() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.sqlite");
        let link = dir.path().join("linked.sqlite");
        std::fs::write(&target, b"not a database").unwrap();
        symlink(&target, &link).unwrap();
        assert!(SqliteApprovalNonceStore::open(&link).is_err());
    }

    #[test]
    fn approval_id_and_nonce_are_each_single_use_across_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.sqlite");
        let first = SqliteApprovalNonceStore::open(&path).unwrap();
        let second = SqliteApprovalNonceStore::open(&path).unwrap();
        assert!(matches!(first.consume(Uuid::nil(), "nonce-nil", 500, 100), Err(RuntimeError::InvalidProof)));
        let approval_id = Uuid::new_v4();
        first.consume(approval_id, "nonce-a", 500, 100).unwrap();
        assert!(matches!(second.consume(approval_id, "nonce-a", 500, 101), Err(RuntimeError::InvalidProof)));
        assert!(matches!(second.consume(Uuid::new_v4(), "nonce-a", 500, 101), Err(RuntimeError::InvalidProof)));
        assert!(matches!(second.consume(Uuid::new_v4(), "nonce-b", 101, 101), Err(RuntimeError::InvalidProof)));
        assert!(matches!(second.consume(Uuid::new_v4(), &"x".repeat(MAX_APPROVAL_NONCE_BYTES + 1), 500, 101), Err(RuntimeError::InvalidProof)));
        second.consume(Uuid::new_v4(), "nonce-c", 500, 101).unwrap();

        drop(first);
        drop(second);
        let after_restart = SqliteApprovalNonceStore::open(&path).unwrap();
        assert!(matches!(
            after_restart.consume(approval_id, "nonce-a", 500, 102),
            Err(RuntimeError::InvalidProof)
        ));
    }
}
