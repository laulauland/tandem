//! What two trees have in common, and where one has conflicts.

use anyhow::{anyhow, Result};
use futures::StreamExt as _;
use jj_lib::backend::TreeValue;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use std::collections::HashMap;

/// Whether two trees have the same files. The same conflict may have its sides
/// in another order, and then the tree IDs differ.
pub(super) fn same_files(one: &MergedTree, other: &MergedTree) -> Result<bool> {
    fn sides(value: &Merge<Option<TreeValue>>) -> HashMap<&Option<TreeValue>, i32> {
        let mut sides = HashMap::new();
        for side in value.adds() {
            *sides.entry(side).or_default() += 1;
        }
        for base in value.removes() {
            *sides.entry(base).or_default() -= 1;
        }
        sides.retain(|_, count| *count != 0);
        sides
    }
    if one.tree_ids() == other.tree_ids() {
        return Ok(true);
    }
    pollster::block_on(async {
        let mut differences = one.diff(other, &EverythingMatcher);
        while let Some(entry) = differences.next().await {
            let values = entry
                .values
                .map_err(|e| anyhow!("compare landed files: {e}"))?;
            if sides(&values.before) != sides(&values.after) {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

/// The paths with a conflict, sorted.
pub(super) fn conflicted_paths(tree: &MergedTree) -> Result<Vec<String>> {
    pollster::block_on(async {
        let mut conflicts = tree.conflicts();
        let mut paths = Vec::new();
        while let Some((path, value)) = conflicts.next().await {
            value.map_err(|e| anyhow!("read conflict path: {e}"))?;
            paths.push(path.as_internal_file_string().to_string());
        }
        paths.sort();
        Ok(paths)
    })
}
