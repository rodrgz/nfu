use super::{GitCliAdapter, GitError, GitWorkspacePort};
use crate::shared::fs_atomic::file_hash;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseSnapshot {
    head_sha: String,
    flake_lock_hash: Option<blake3::Hash>,
    nfu_lock_hash: Option<blake3::Hash>,
}

impl BaseSnapshot {
    pub fn capture(repository: &GitCliAdapter, lock_file: &str) -> Result<Self, GitError> {
        Ok(Self {
            head_sha: repository.head_sha()?,
            flake_lock_hash: file_hash(&repository.root().join("flake.lock"))
                .map_err(GitError::from)?,
            nfu_lock_hash: file_hash(&repository.root().join(lock_file)).map_err(GitError::from)?,
        })
    }

    pub fn verify_intact(
        &self,
        repository: &GitCliAdapter,
        lock_file: &str,
    ) -> Result<(), GitError> {
        repository.ensure_index_clean()?;
        let current = Self::capture(repository, lock_file)?;
        if current.head_sha != self.head_sha {
            return Err(GitError::Message(format!(
                "base repository HEAD changed concurrently ({} -> {}); aborting promotion to avoid overwriting changes",
                &self.head_sha[..self.head_sha.len().min(8)],
                &current.head_sha[..current.head_sha.len().min(8)]
            )));
        }
        if current.flake_lock_hash != self.flake_lock_hash {
            return Err(GitError::Message(
                "flake.lock changed concurrently while validating; aborting promotion".to_owned(),
            ));
        }
        if current.nfu_lock_hash != self.nfu_lock_hash {
            return Err(GitError::Message(format!(
                "{lock_file} changed concurrently while validating; aborting promotion"
            )));
        }
        Ok(())
    }

    pub fn head(&self) -> &str {
        &self.head_sha
    }
}
