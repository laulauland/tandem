//! The list of repositories of a forge: one object that changes only by
//! compare-and-swap.
//!
//! [`Catalog`] is a value with pure edits. [`CatalogStore`] reads it from the
//! bucket and writes it back. Only the active server writes it, so that server
//! knows the present version without a read.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{bail, Context, Result};
use jj_tandem_storage::guard::Guard;
use jj_tandem_storage::{CasError, ObjectStore};
use serde::{Deserialize, Serialize};

pub const CATALOG_KEY: &str = "_forge/catalog.json";
const REPOSITORIES: &str = "repos/";
const MAX_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RepoState {
    Provisioning,
    Ready,
    Deleting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CatalogRepo {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub created_at: u64,
    pub state: RepoState,
    /// The create or delete that owns this record until it is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisioning_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_purge: bool,
    /// The directory name of the data, in the bucket and in the local cache.
    /// `None`: the same as the name. Only a repository of v0.5.0 has that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    storage: Option<String>,
}

impl CatalogRepo {
    /// A new reservation with a directory that no other repository ever had. So
    /// a late write or delete for an older one with this name cannot touch it.
    pub fn reserve(name: &str, description: Option<String>, created_at: u64, id: String) -> Self {
        Self {
            name: name.to_string(),
            description,
            created_at,
            state: RepoState::Provisioning,
            storage: Some(format!("{name}@{id}")),
            provisioning_id: Some(id),
            delete_purge: false,
        }
    }

    pub fn storage(&self) -> &str {
        self.storage.as_deref().unwrap_or(&self.name)
    }

    pub fn bucket_prefix(&self) -> String {
        format!("{REPOSITORIES}{}/", self.storage())
    }

    /// If `self` and `other` are the same step in the life of one repository.
    pub fn is_same_step(&self, other: &Self) -> bool {
        self.state == other.state && self.provisioning_id == other.provisioning_id
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Catalog {
    #[serde(default)]
    pub repos: BTreeMap<String, CatalogRepo>,
    /// Name to directory of each deleted repository that kept its data.
    #[serde(default)]
    pub retained: BTreeMap<String, String>,
    /// Grows with each write, so no two versions have the same bytes.
    #[serde(default)]
    revision: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reservation {
    /// The stored record. It has the old directory if the name kept its data.
    Reserved(CatalogRepo),
    AlreadyExists,
    Retained,
}

/// What a new repository does with the data of a deleted one with its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retained {
    Reopen,
    Refuse,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeleteStart {
    Started(CatalogRepo),
    NotFound,
    Provisioning,
}

// The bucket client can repeat a write that worked, and then reports a conflict
// with itself. So each edit accepts its own earlier result.
impl Catalog {
    pub fn ready(&self, name: &str) -> Option<&CatalogRepo> {
        self.repos
            .get(name)
            .filter(|record| record.state == RepoState::Ready)
    }

    pub fn insert_provisioning(&mut self, new: &CatalogRepo, retained: Retained) -> Reservation {
        match self.repos.get(&new.name) {
            Some(present) if present.is_same_step(new) => {
                return Reservation::Reserved(present.clone());
            }
            Some(_) => return Reservation::AlreadyExists,
            None => {}
        }
        let mut record = new.clone();
        if let Some(storage) = self.retained.get(&new.name) {
            if retained == Retained::Refuse {
                return Reservation::Retained;
            }
            record.storage = Some(storage.clone());
        }
        self.repos.insert(record.name.clone(), record.clone());
        Reservation::Reserved(record)
    }

    /// False if the reservation `id` does not own the name now.
    pub fn mark_ready(&mut self, name: &str, id: &str) -> bool {
        let Some(record) = self
            .repos
            .get_mut(name)
            .filter(|record| record.provisioning_id.as_deref() == Some(id))
        else {
            return false;
        };
        record.state = RepoState::Ready;
        self.retained.remove(name);
        true
    }

    pub fn start_deleting(&mut self, name: &str, purge: bool, id: &str) -> DeleteStart {
        let Some(record) = self.repos.get_mut(name) else {
            return DeleteStart::NotFound;
        };
        if record.state == RepoState::Provisioning {
            return DeleteStart::Provisioning;
        }
        // `delete_purge` is false in a ready record. A second delete does not
        // take back the purge of the first one.
        record.delete_purge |= purge;
        record.state = RepoState::Deleting;
        record.provisioning_id = Some(id.to_string());
        DeleteStart::Started(record.clone())
    }

    /// If the data of this unfinished `record` must go together with it.
    pub fn purges(&self, record: &CatalogRepo) -> bool {
        match record.state {
            RepoState::Provisioning => !self.retained.contains_key(&record.name),
            RepoState::Deleting => record.delete_purge,
            RepoState::Ready => false,
        }
    }

    /// Remove an unfinished `record`. False if it is not the present one.
    pub fn remove(&mut self, record: &CatalogRepo) -> bool {
        if record.state == RepoState::Ready
            || !self
                .repos
                .get(&record.name)
                .is_some_and(|present| present.is_same_step(record))
        {
            return false;
        }
        if !self.purges(record) {
            self.retained
                .insert(record.name.clone(), record.storage().to_string());
        }
        self.repos.remove(&record.name);
        true
    }
}

pub(crate) struct CatalogStore {
    bucket: Arc<dyn ObjectStore>,
    /// No other server writes the catalog while this one is open.
    guard: Guard,
    writing: Mutex<()>,
    /// The version in the bucket. `None` while the bucket can still apply a
    /// write that this server does not know the result of: one of an earlier
    /// server at the start, or one of our own that failed. Such a write could,
    /// for example, delete a repository that got publishes since then. A new
    /// version of the object ends that, so the store makes one before it trusts
    /// what it reads.
    known: RwLock<Option<Version>>,
}

#[derive(Clone)]
struct Version {
    catalog: Arc<Catalog>,
    etag: String,
}

impl CatalogStore {
    /// `guard` is the one of `bucket`.
    pub fn new(bucket: Arc<dyn ObjectStore>, guard: Guard) -> Self {
        Self {
            bucket,
            guard,
            writing: Mutex::new(()),
            known: RwLock::new(None),
        }
    }

    /// This needs the bucket only after a start or a write that failed.
    pub fn read(&self) -> Result<Arc<Catalog>> {
        if let Some(version) = self.known() {
            self.guard.check()?;
            return Ok(version.catalog);
        }
        Ok(self.write(|_| ())?.1)
    }

    /// Apply `edit` to the present catalog. It runs again after a conflict.
    pub fn update<T>(&self, edit: impl FnMut(&mut Catalog) -> T) -> Result<T> {
        Ok(self.write(edit)?.0)
    }

    fn write<T>(&self, mut edit: impl FnMut(&mut Catalog) -> T) -> Result<(T, Arc<Catalog>)> {
        let _writing = self
            .writing
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for _ in 0..MAX_ATTEMPTS {
            let known = self.known();
            let is_known = known.is_some();
            let (present, etag) = match known {
                Some(version) => (version.catalog, Some(version.etag)),
                None => self.load()?,
            };
            let mut next = Catalog::clone(&present);
            if present.revision == 0 {
                next.retained = self.find_retained(&present)?;
            }
            let answer = edit(&mut next);
            if is_known && next == *present {
                self.guard.check()?;
                return Ok((answer, present));
            }
            next.revision += 1;
            let bytes = serde_json::to_vec(&next).context("encode forge catalog")?;
            let written = self
                .bucket
                .compare_and_put(CATALOG_KEY, &bytes, etag.as_deref());
            let catalog = Arc::new(next);
            let version = written.as_ref().ok().map(|etag| Version {
                catalog: Arc::clone(&catalog),
                etag: etag.clone(),
            });
            *self.known.write().unwrap_or_else(|e| e.into_inner()) = version;
            match written {
                Ok(_) => return Ok((answer, catalog)),
                Err(CasError::Conflict) => {}
                Err(CasError::Other(error)) => return Err(error.context("write forge catalog")),
            }
        }
        bail!("forge catalog update conflicted repeatedly")
    }

    fn known(&self) -> Option<Version> {
        self.known.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn load(&self) -> Result<(Arc<Catalog>, Option<String>)> {
        let Some((bytes, etag)) = self.bucket.get_with_etag(CATALOG_KEY)? else {
            return Ok((Arc::default(), None));
        };
        let catalog = serde_json::from_slice(&bytes).context("decode forge catalog")?;
        Ok((Arc::new(catalog), Some(etag)))
    }

    /// A catalog of v0.5.0 does not say which deleted repositories kept their
    /// data. This looks only once: later, a directory without a record can also
    /// be the rest of a purge.
    fn find_retained(&self, catalog: &Catalog) -> Result<BTreeMap<String, String>> {
        let keys = self.bucket.list_prefix(REPOSITORIES)?;
        let names: BTreeSet<&str> = keys
            .iter()
            .filter_map(|key| key.strip_prefix(REPOSITORIES)?.split('/').next())
            .collect();
        Ok(names
            .into_iter()
            // An unfinished create may have started on retained data.
            .filter(|name| match catalog.repos.get(*name) {
                None => true,
                Some(record) => record.state == RepoState::Provisioning,
            })
            .map(|name| (name.to_string(), name.to_string()))
            .collect())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::VecDeque;

    use jj_tandem_storage::FsObjectStore;

    use super::*;

    /// A bucket whose writes can arrive after the client gave up.
    #[derive(Debug)]
    pub(crate) struct SlowBucket {
        inner: FsObjectStore,
        /// For the next writes. The others are in time.
        replies: Mutex<VecDeque<Reply>>,
        on_its_way: Mutex<Vec<(Vec<u8>, Option<String>)>>,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Reply {
        InTime,
        /// The write is applied, and the client sees a timeout.
        Lost,
        /// The client sees a timeout. The write is applied by `arrive`.
        Never,
        /// The client repeated a write that worked.
        ConflictWithItself,
    }

    impl SlowBucket {
        fn next_reply(&self, reply: Reply) {
            self.replies.lock().unwrap().push_back(reply);
        }

        pub(crate) fn lose_replies(&self, count: usize) {
            (0..count).for_each(|_| self.next_reply(Reply::Lost));
        }

        fn arrive(&self) {
            for (data, expected) in self.on_its_way.lock().unwrap().drain(..) {
                // A conflict is the good result.
                let _ = self
                    .inner
                    .compare_and_put(CATALOG_KEY, &data, expected.as_deref());
            }
        }
    }

    impl ObjectStore for SlowBucket {
        fn backend_name(&self) -> &'static str {
            "slow"
        }
        fn describe(&self) -> String {
            "slow".into()
        }
        fn put_immutable(&self, key: &str, data: &[u8]) -> Result<bool> {
            self.inner.put_immutable(key, data)
        }
        fn exists(&self, key: &str) -> Result<bool> {
            self.inner.exists(key)
        }
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(key)
        }
        fn get_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
            self.inner.get_with_etag(key)
        }
        fn put_overwrite(&self, _: &str, _: &[u8]) -> Result<String> {
            unreachable!("the catalog has no unconditional write")
        }
        fn compare_and_put(
            &self,
            key: &str,
            data: &[u8],
            expected: Option<&str>,
        ) -> std::result::Result<String, CasError> {
            let reply = self.replies.lock().unwrap().pop_front();
            match reply.unwrap_or(Reply::InTime) {
                Reply::InTime => self.inner.compare_and_put(key, data, expected),
                Reply::Lost => {
                    self.inner.compare_and_put(key, data, expected)?;
                    Err(CasError::Other(anyhow::anyhow!("timeout")))
                }
                Reply::Never => {
                    let write = (data.to_vec(), expected.map(str::to_string));
                    self.on_its_way.lock().unwrap().push(write);
                    Err(CasError::Other(anyhow::anyhow!("timeout")))
                }
                Reply::ConflictWithItself => {
                    self.inner.compare_and_put(key, data, expected)?;
                    Err(CasError::Conflict)
                }
            }
        }
        fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
            self.inner.list_prefix(prefix)
        }
        fn any_key_after(&self, after: &str) -> Result<Option<String>> {
            self.inner.any_key_after(after)
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.inner.delete(key)
        }
    }

    fn bucket() -> (tempfile::TempDir, Arc<SlowBucket>) {
        let dir = tempfile::tempdir().unwrap();
        let bucket = SlowBucket {
            inner: FsObjectStore::open(dir.path()).unwrap(),
            replies: Mutex::default(),
            on_its_way: Mutex::default(),
        };
        (dir, Arc::new(bucket))
    }

    pub(crate) fn a_slow_catalog() -> (tempfile::TempDir, CatalogStore, Arc<SlowBucket>) {
        let (dir, bucket) = bucket();
        (
            dir,
            CatalogStore::new(bucket.clone(), Guard::default()),
            bucket,
        )
    }

    fn new_record(name: &str, id: &str) -> CatalogRepo {
        CatalogRepo::reserve(name, None, 7, id.to_string())
    }

    fn create(store: &CatalogStore, name: &str, id: &str) -> Result<bool> {
        let new = new_record(name, id);
        store.update(|catalog| catalog.insert_provisioning(&new, Retained::Reopen))?;
        store.update(|catalog| catalog.mark_ready(name, id))
    }

    /// If the delete could still arrive, the next start would finish it and
    /// purge the publishes that came after the error.
    #[test]
    fn a_delete_that_failed_for_the_client_does_not_arrive_later() {
        let (_dir, bucket) = bucket();
        let store = CatalogStore::new(bucket.clone(), Guard::default());
        assert!(create(&store, "app", "1").unwrap());

        bucket.next_reply(Reply::Never);
        let delete = store.update(|catalog| catalog.start_deleting("app", true, "2"));
        assert!(delete.is_err());
        // A request looks if the repository is ready, and then publishes.
        assert!(store.read().unwrap().ready("app").is_some());
        bucket.arrive();
        assert!(store.read().unwrap().ready("app").is_some());
    }

    /// A cached read could hide that the late write arrived.
    #[test]
    fn the_first_read_of_a_server_ends_the_writes_of_the_one_before() {
        let (_dir, bucket) = bucket();
        let old = CatalogStore::new(bucket.clone(), Guard::default());
        assert!(create(&old, "app", "1").unwrap());
        bucket.next_reply(Reply::Never);
        let delete = old.update(|catalog| catalog.start_deleting("app", true, "2"));
        assert!(delete.is_err());
        let next = CatalogStore::new(bucket.clone(), Guard::default());
        assert!(next.read().unwrap().ready("app").is_some());
        bucket.arrive();
        assert!(next.load().unwrap().0.ready("app").is_some());
    }

    #[test]
    fn a_write_of_an_earlier_server_does_not_arrive_later() {
        for has_catalog in [false, true] {
            let (_dir, bucket) = bucket();
            let old = CatalogStore::new(bucket.clone(), Guard::default());
            if has_catalog {
                create(&old, "app", "1").unwrap();
            }
            let new_repository = new_record("late", "2");
            old.read().unwrap();
            if !has_catalog {
                bucket.inner.delete(CATALOG_KEY).unwrap();
            }
            bucket.next_reply(Reply::Never);
            let insert = |catalog: &mut Catalog| {
                catalog.insert_provisioning(&new_repository, Retained::Reopen)
            };
            assert!(old.update(insert).is_err());

            let new = CatalogStore::new(bucket.clone(), Guard::default());
            let seen = new.read().unwrap();
            bucket.arrive();
            assert_eq!(new.read().unwrap().repos, seen.repos, "{has_catalog}");
        }
    }

    #[test]
    fn an_edit_accepts_its_own_earlier_result() {
        let (_dir, bucket) = bucket();
        let store = CatalogStore::new(bucket.clone(), Guard::default());
        let new = new_record("app", "1");
        store.read().unwrap();

        bucket.next_reply(Reply::ConflictWithItself);
        let inserted = store.update(|catalog| catalog.insert_provisioning(&new, Retained::Reopen));
        assert_eq!(inserted.unwrap(), Reservation::Reserved(new.clone()));
        bucket.next_reply(Reply::ConflictWithItself);
        assert!(store
            .update(|catalog| catalog.mark_ready("app", "1"))
            .unwrap());
        bucket.next_reply(Reply::ConflictWithItself);
        let deleting = store.update(|catalog| catalog.start_deleting("app", true, "2"));
        let DeleteStart::Started(record) = deleting.unwrap() else {
            panic!("the delete did not start");
        };
        assert!(record.delete_purge && record.provisioning_id.as_deref() == Some("2"));
    }

    #[test]
    fn only_the_lease_makes_a_known_catalog_valid() {
        let (_dir, bucket) = bucket();
        let guard = Guard::closed();
        guard.set(Some(std::time::Duration::MAX));
        let store = CatalogStore::new(bucket.clone(), guard.clone());
        assert!(create(&store, "app", "1").unwrap());

        // The bucket is not needed for this.
        bucket.inner.delete(CATALOG_KEY).unwrap();
        assert!(store.read().unwrap().ready("app").is_some());
        assert!(!store
            .update(|catalog| catalog.mark_ready("app", "2"))
            .unwrap());
        guard.set(None);
        assert!(store.read().is_err());
        assert!(store
            .update(|catalog| catalog.mark_ready("app", "2"))
            .is_err());
    }

    #[test]
    fn a_step_of_somebody_else_is_refused() {
        let mut catalog = Catalog::default();
        let first = new_record("app", "1");
        let second = new_record("app", "2");
        let insert = |catalog: &mut Catalog, record: &CatalogRepo| {
            catalog.insert_provisioning(record, Retained::Reopen)
        };
        insert(&mut catalog, &first);
        assert_eq!(insert(&mut catalog, &second), Reservation::AlreadyExists);
        assert!(!catalog.mark_ready("app", "2"));
        assert!(!catalog.remove(&second));
        assert_eq!(
            catalog.start_deleting("app", true, "3"),
            DeleteStart::Provisioning
        );
        assert!(catalog.mark_ready("app", "1"));
        assert!(!catalog.remove(&first));
        let ready = catalog.repos["app"].clone();
        assert!(!catalog.remove(&ready));
        assert_eq!(
            catalog.start_deleting("other", true, "3"),
            DeleteStart::NotFound
        );
        // The second delete asks for less than the first one.
        catalog.start_deleting("app", true, "3");
        let DeleteStart::Started(record) = catalog.start_deleting("app", false, "4") else {
            panic!("the delete did not start");
        };
        assert!(catalog.purges(&record));
        assert!(catalog.remove(&record));
        assert_eq!(catalog.retained, BTreeMap::new());
    }

    /// v0.5.0 forgot the name of a deleted repository and kept its data under
    /// that name. A repository with this name must find it, also after a purge
    /// of another repository left something behind.
    #[test]
    fn a_catalog_of_v0_5_0_keeps_all_its_data() {
        let (_dir, bucket) = bucket();
        let old = serde_json::json!({"repos": {
            "ready": {"name": "ready", "description": null, "createdAt": 1, "state": "ready",
                      "provisioningId": "a"},
            "half": {"name": "half", "description": "x", "createdAt": 2,
                     "state": "provisioning", "provisioningId": "b"},
        }});
        bucket
            .inner
            .put_immutable(CATALOG_KEY, old.to_string().as_bytes())
            .unwrap();
        for name in ["ready", "half", "deleted"] {
            let key = format!("repos/{name}/index/heads.json");
            bucket.inner.put_immutable(&key, b"data").unwrap();
        }

        let store = CatalogStore::new(bucket.clone(), Guard::default());
        let catalog = store.read().unwrap();
        assert_eq!(catalog.ready("ready").unwrap().storage(), "ready");
        let half = catalog.repos["half"].clone();
        assert!(!catalog.purges(&half));
        assert!(store.update(|catalog| catalog.remove(&half)).unwrap());
        for name in ["half", "deleted"] {
            assert!(create(&store, name, "9").unwrap());
            let record = store.read().unwrap().repos[name].clone();
            assert_eq!(record.bucket_prefix(), format!("repos/{name}/"));
        }

        // Only a v0.5.0 catalog has directories that it does not know.
        let late = "repos/purged@1/late";
        bucket.inner.put_immutable(late, b"late").unwrap();
        let again = CatalogStore::new(bucket.clone(), Guard::default());
        assert!(create(&again, "purged", "2").unwrap());
        let record = again.read().unwrap().repos["purged"].clone();
        assert_eq!(record.storage(), "purged@2");
    }

    #[test]
    fn an_import_can_refuse_the_data_of_a_deleted_repository() {
        let mut catalog = Catalog::default();
        catalog.retained.insert("app".into(), "app@0".into());
        let new = new_record("app", "1");
        let refused = catalog.insert_provisioning(&new, Retained::Refuse);
        assert_eq!(refused, Reservation::Retained);
        assert!(catalog.repos.is_empty());
        let other = new_record("other", "1");
        let reserved = catalog.insert_provisioning(&other, Retained::Refuse);
        assert_eq!(reserved, Reservation::Reserved(other));
    }
}
