//! Looking into the client's disk cache from outside.

use std::path::{Path, PathBuf};

use super::bucket_harness::read_dir_names;

/// The directory of each repository that has something in the cache at `root`.
pub fn cache_scopes(root: &Path) -> Vec<PathBuf> {
    let layout = root.join("objects-v2");
    read_dir_names(&layout)
        .into_iter()
        .map(|name| layout.join(name))
        .filter(|path| path.is_dir())
        .collect()
}

/// What kinds of things the only repository in the cache at `root` holds.
pub fn cached_namespaces(root: &Path) -> Vec<String> {
    let scopes = cache_scopes(root);
    assert_eq!(scopes.len(), 1, "one repository in {}", root.display());
    read_dir_names(&scopes[0])
}
