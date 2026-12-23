//! How the server plans an operation of its own: a land or a bookmark change.

use anyhow::{anyhow, Result};
use jj_lib::repo::ReadonlyRepo;
use jj_lib::transaction::Transaction;
use std::sync::Arc;

use super::group::Draft;
use super::Repository;

impl Repository {
    /// The repository at the heads of the draft.
    pub(super) fn load_draft(&self, draft: &mut Draft) -> Result<Arc<ReadonlyRepo>> {
        if let Some(repo) = &draft.repo {
            return Ok(repo.clone());
        }
        let repo = self.load_repo_at_heads(draft.heads())?;
        draft.repo = Some(repo.clone());
        Ok(repo)
    }

    /// Put `tx`, which started from [`Self::load_draft`], on top of the draft.
    pub(super) fn plan_transaction(
        &self,
        tx: Transaction,
        description: &str,
        draft: &mut Draft,
    ) -> Result<()> {
        let repo = pollster::block_on(tx.write(description.to_string()))
            .map_err(|e| anyhow!("write transaction: {e}"))?
            .leave_unpublished();
        draft.replace(repo);
        Ok(())
    }
}
