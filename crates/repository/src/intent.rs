//! How the server publishes an operation of its own: a land or a bookmark
//! change.

use anyhow::{anyhow, Result};
use jj_lib::op_store::OperationId;
use jj_lib::transaction::Transaction;

use super::Repository;

impl Repository {
    /// Publish `tx` in place of the heads that `load_heads` gave with its base.
    /// The caller has held the repository lock since before that. Returns the new
    /// heads version once the bucket has committed it.
    pub(super) fn publish_transaction_sync(
        &self,
        tx: Transaction,
        description: &str,
        replaced: &[OperationId],
    ) -> Result<u64> {
        let operation = pollster::block_on(tx.write(description.to_string()))
            .map_err(|e| anyhow!("write transaction: {e}"))?
            .leave_unpublished()
            .operation()
            .clone();
        let metadata = self.read_heads_metadata()?;
        let workspace_heads = metadata.workspace_heads.clone();
        let result = self.commit_operation(metadata, replaced, operation.id(), workspace_heads)?;
        anyhow::ensure!(
            result.ok,
            "bucket index changed concurrently while publishing forge intent; retry"
        );
        Ok(result.version)
    }
}
