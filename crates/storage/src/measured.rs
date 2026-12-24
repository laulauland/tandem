//! The one place where bucket calls are guarded, timed, counted, and logged, and
//! where their errors get the mark [`BucketUnavailable`].

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;

use crate::guard::Guard;
use crate::metrics::Metrics;
use crate::{BucketUnavailable, CasError, ObjectStore};

/// Report every call through the returned store to `metrics`, and as a debug
/// event that also names the repository.
pub(crate) fn wrap(
    inner: Arc<dyn ObjectStore>,
    repository: Option<String>,
    metrics: &Metrics,
    guard: &Guard,
) -> Arc<dyn ObjectStore> {
    Arc::new(MeasuredObjectStore {
        inner,
        repository,
        metrics: metrics.clone(),
        guard: guard.clone(),
    })
}

/// The first segment of a key, limited to the ones that Tandem writes. The
/// limit keeps an unexpected key out of the metric labels.
fn key_class(key: &str) -> &'static str {
    const KNOWN: [&str; 14] = [
        "wal",
        "index",
        "segments",
        "checkpoints",
        "runs",
        "jj-index",
        "manifest",
        "workspaces",
        "shards",
        "checks",
        "mirror",
        "repos",
        "_forge",
        "_tandem",
    ];
    let first = key.split('/').next().unwrap_or("");
    KNOWN
        .into_iter()
        .find(|known| *known == first)
        .unwrap_or("other")
}

/// What one finished call did, as far as the reports need it.
#[derive(Debug, Clone, Copy)]
struct Done {
    outcome: &'static str,
    read_bytes: usize,
    write_bytes: usize,
}

impl Done {
    fn new<T>(result: &Result<T>) -> Self {
        Self {
            outcome: if result.is_ok() { "ok" } else { "error" },
            read_bytes: 0,
            write_bytes: 0,
        }
    }

    fn read(self, read_bytes: usize) -> Self {
        Self { read_bytes, ..self }
    }

    fn wrote(self, write_bytes: usize) -> Self {
        Self {
            write_bytes,
            ..self
        }
    }
}

#[derive(Debug)]
struct MeasuredObjectStore {
    inner: Arc<dyn ObjectStore>,
    repository: Option<String>,
    metrics: Metrics,
    guard: Guard,
}

impl MeasuredObjectStore {
    fn measure<T, E: From<anyhow::Error>>(
        &self,
        operation: &'static str,
        key: &str,
        call: impl FnOnce(&dyn ObjectStore) -> Result<T, E>,
        summarize: impl FnOnce(&Result<T, E>) -> Done,
    ) -> Result<T, E> {
        let started = Instant::now();
        let result = match self.guard.before_call(operation, key) {
            Ok(()) => call(self.inner.as_ref()),
            Err(closed) => Err(anyhow::Error::from(closed).into()),
        };
        let elapsed = started.elapsed();
        let done = summarize(&result);
        let key_class = key_class(key);
        self.metrics
            .bucket_operation(operation, done.outcome, elapsed);
        self.metrics
            .bucket_bytes(key_class, "read", done.read_bytes);
        self.metrics
            .bucket_bytes(key_class, "write", done.write_bytes);
        tracing::debug!(
            bucket_operation = operation,
            bucket_outcome = done.outcome,
            bucket_key_class = key_class,
            bucket_elapsed_us = elapsed.as_micros() as u64,
            bucket_calls = 1_u64,
            bucket_read_bytes = done.read_bytes as u64,
            bucket_write_bytes = done.write_bytes as u64,
            bucket_backend = self.inner.backend_name(),
            repository = self.repository.as_deref().unwrap_or(""),
            "bucket operation"
        );
        result
    }

    fn call<T>(
        &self,
        operation: &'static str,
        key: &str,
        call: impl FnOnce(&dyn ObjectStore) -> Result<T>,
        summarize: impl FnOnce(&Result<T>) -> Done,
    ) -> Result<T> {
        self.measure(operation, key, call, summarize)
            .map_err(|error| error.context(BucketUnavailable))
    }
}

impl ObjectStore for MeasuredObjectStore {
    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    fn describe(&self) -> String {
        self.inner.describe()
    }

    fn put_immutable(&self, key: &str, data: &[u8]) -> Result<bool> {
        let result = self.call(
            "put_immutable",
            key,
            |store| store.put_immutable(key, data),
            |result| Done::new(result).wrote(data.len()),
        );
        // An entry that was already there was counted when it was stored.
        if key_class(key) == "wal" && matches!(result, Ok(true)) {
            self.metrics.wal_entry_stored(data.len());
        }
        result
    }

    fn exists(&self, key: &str) -> Result<bool> {
        self.call("exists", key, |store| store.exists(key), Done::new)
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.call(
            "get",
            key,
            |store| store.get(key),
            |result| Done::new(result).read(found(result).map_or(0, Vec::len)),
        )
    }

    fn get_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        self.call(
            "get_with_etag",
            key,
            |store| store.get_with_etag(key),
            |result| Done::new(result).read(found(result).map_or(0, |(data, _)| data.len())),
        )
    }

    fn put_overwrite(&self, key: &str, data: &[u8]) -> Result<String> {
        self.call(
            "put_overwrite",
            key,
            |store| store.put_overwrite(key, data),
            |result| Done::new(result).wrote(data.len()),
        )
    }

    fn compare_and_put(
        &self,
        key: &str,
        data: &[u8],
        expected: Option<&str>,
    ) -> std::result::Result<String, CasError> {
        self.measure(
            "compare_and_put",
            key,
            |store| store.compare_and_put(key, data, expected),
            |result| Done {
                outcome: match result {
                    Ok(_) => "ok",
                    Err(CasError::Conflict) => "conflict",
                    Err(CasError::Other(_)) => "error",
                },
                read_bytes: 0,
                write_bytes: data.len(),
            },
        )
        .map_err(|error| match error {
            CasError::Conflict => CasError::Conflict,
            CasError::Other(error) => CasError::Other(error.context(BucketUnavailable)),
        })
    }

    fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        self.call(
            "list_prefix",
            prefix,
            |store| store.list_prefix(prefix),
            Done::new,
        )
    }

    fn any_key_after(&self, after: &str) -> Result<Option<String>> {
        self.call(
            "any_key_after",
            after,
            |store| store.any_key_after(after),
            Done::new,
        )
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.call("delete", key, |store| store.delete(key), Done::new)
    }

    fn delete_all(&self, keys: &[String]) -> Result<()> {
        let Some(first) = keys.first() else {
            return Ok(());
        };
        self.call(
            "delete_all",
            first,
            |store| store.delete_all(keys),
            Done::new,
        )
    }
}

fn found<T>(result: &Result<Option<T>>) -> Option<&T> {
    result.as_ref().ok()?.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::HostSample;
    use crate::{check_access, open, open_directory};

    /// The page without the parts that depend on time.
    fn lines(metrics: &Metrics, name: &str) -> Vec<String> {
        metrics
            .render(HostSample::default())
            .lines()
            .filter(|line| line.starts_with(name))
            .map(str::to_string)
            .collect()
    }

    fn calls(metrics: &Metrics) -> Vec<String> {
        lines(metrics, "tandem_bucket_operation_duration_seconds_count")
    }

    /// A refused call counts as a failure of the bucket, so no caller takes it
    /// for damage of its data.
    #[test]
    fn a_closed_guard_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (metrics, guard) = (Metrics::default(), Guard::closed());
        let store = open(dir.path().to_str().unwrap(), &metrics, &guard).unwrap();
        guard.set(Some(
            crate::guard::now() + std::time::Duration::from_secs(60),
        ));
        let etag = store.put_overwrite("kept", b"one").unwrap();
        guard.set(None);
        let refused = |error: anyhow::Error| {
            assert!(error.is::<BucketUnavailable>(), "{error:#}");
            assert!(format!("{error:#}").contains("does not hold the lease"));
        };
        refused(store.get("kept").unwrap_err());
        refused(store.get_with_etag("kept").unwrap_err());
        refused(store.exists("kept").unwrap_err());
        refused(store.list_prefix("").unwrap_err());
        refused(store.put_overwrite("kept", b"two").unwrap_err());
        refused(store.delete("kept").unwrap_err());
        refused(store.delete_all(&["kept".into()]).unwrap_err());
        for expected in [None, Some(etag.as_str())] {
            match store.compare_and_put("kept", b"two", expected) {
                Err(CasError::Other(error)) => refused(error),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(metrics.bucket_failures(), 9);
        assert_eq!(std::fs::read(dir.path().join("kept")).unwrap(), b"one");
    }

    #[test]
    fn calls_are_reported_by_kind_and_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = Metrics::default();
        let store = open(dir.path().to_str().unwrap(), &metrics, &Guard::default()).unwrap();
        let count = |operation: &str, outcome: &str, n: u32| {
            let line = format!(
                "tandem_bucket_operation_duration_seconds_count\
                 {{operation=\"{operation}\",outcome=\"{outcome}\"}} {n}"
            );
            assert!(
                calls(&metrics).contains(&line),
                "{line}: {:?}",
                calls(&metrics)
            );
        };

        let etag = store.put_overwrite("index/head", b"one").unwrap();
        count("put_overwrite", "ok", 1);
        store
            .compare_and_put("index/head", b"three", Some(&etag))
            .unwrap();
        count("compare_and_put", "ok", 1);
        assert!(matches!(
            store.compare_and_put("index/head", b"lost", Some(&etag)),
            Err(CasError::Conflict)
        ));
        count("compare_and_put", "conflict", 1);
        assert_eq!(store.get("index/head").unwrap().unwrap(), b"three");
        assert_eq!(store.get("index/none").unwrap(), None);
        count("get", "ok", 2);
        assert_eq!(
            store.get_with_etag("index/head").unwrap().unwrap().0,
            b"three"
        );
        count("get_with_etag", "ok", 1);
        assert!(store.exists("index/head").unwrap());
        count("exists", "ok", 1);
        assert_eq!(store.list_prefix("index/").unwrap(), ["index/head"]);
        count("list_prefix", "ok", 1);
        let found = store.any_key_after("index/").unwrap();
        assert_eq!(found.as_deref(), Some("index/head"));
        assert_eq!(store.any_key_after("index/head").unwrap(), None);
        count("any_key_after", "ok", 2);
        store.delete("index/head").unwrap();
        count("delete", "ok", 1);
        store.delete_all(&[]).unwrap();
        store.put_overwrite("wal/a", b"").unwrap();
        store.delete_all(&["wal/a".into(), "wal/b".into()]).unwrap();
        count("delete_all", "ok", 1);
        assert_eq!(store.list_prefix("").unwrap(), [""; 0]);
        // A key that escapes the bucket is refused before any I/O.
        assert!(store.get("../outside").is_err());
        count("get", "error", 1);
        assert!(store.compare_and_put("../outside", b"", None).is_err());
        count("compare_and_put", "error", 1);
        assert_eq!(metrics.bucket_failures(), 2);

        let mut bytes = lines(&metrics, "tandem_bucket_bytes_total");
        bytes.sort();
        assert_eq!(
            bytes,
            [
                "tandem_bucket_bytes_total{key_class=\"index\",direction=\"read\"} 10",
                "tandem_bucket_bytes_total{key_class=\"index\",direction=\"write\"} 12",
            ]
        );
    }

    #[test]
    fn a_wal_entry_is_counted_when_it_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = Metrics::default();
        let store = open_directory(dir.path(), &metrics).unwrap();
        assert!(store.put_immutable("wal/a", b"12345").unwrap());
        assert!(!store.put_immutable("wal/a", b"12345").unwrap());
        assert!(store.put_immutable("segments/a", b"123").unwrap());
        assert_eq!(
            lines(&metrics, "tandem_wal_entry_bytes_sum"),
            ["tandem_wal_entry_bytes_sum 5.0"]
        );
        assert_eq!(
            lines(&metrics, "tandem_wal_entry_bytes_count"),
            ["tandem_wal_entry_bytes_count 1"]
        );
    }

    #[test]
    fn a_forge_repository_is_named_in_the_logs() {
        let name = |spec: &str| crate::repository_of(spec);
        assert_eq!(
            name("s3://b/prefix/repos/app?endpoint=http://h").as_deref(),
            Some("app")
        );
        assert_eq!(
            name("/data/repos/x/bucket/repos/app/").as_deref(),
            Some("app")
        );
        assert_eq!(name("s3://b/repos/app@0a1b?x=y").as_deref(), Some("app"));
        assert_eq!(name("/data/bucket"), None);
        assert_eq!(name("/data/repos/"), None);
    }

    #[test]
    fn only_known_key_classes_become_labels() {
        assert_eq!(key_class("wal/0001"), "wal");
        assert_eq!(key_class("manifest"), "manifest");
        assert_eq!(key_class("private-name/x"), "other");
        assert_eq!(key_class(""), "other");
    }

    /// A bucket whose calls always end the same way.
    #[derive(Debug)]
    struct Scripted {
        put_overwrite: fn() -> Result<String>,
        get: fn() -> Result<Option<Vec<u8>>>,
        compare_and_put: fn() -> std::result::Result<String, CasError>,
    }

    impl ObjectStore for Scripted {
        fn backend_name(&self) -> &'static str {
            "scripted"
        }
        fn describe(&self) -> String {
            "scripted".into()
        }
        fn get(&self, _: &str) -> Result<Option<Vec<u8>>> {
            (self.get)()
        }
        fn compare_and_put(
            &self,
            _: &str,
            _: &[u8],
            expected: Option<&str>,
        ) -> std::result::Result<String, CasError> {
            assert!(expected.is_some(), "a check must be conditional");
            (self.compare_and_put)()
        }
        fn put_immutable(&self, _: &str, _: &[u8]) -> Result<bool> {
            unreachable!()
        }
        fn exists(&self, _: &str) -> Result<bool> {
            unreachable!()
        }
        fn get_with_etag(&self, _: &str) -> Result<Option<(Vec<u8>, String)>> {
            unreachable!()
        }
        fn put_overwrite(&self, _: &str, _: &[u8]) -> Result<String> {
            (self.put_overwrite)()
        }
        fn list_prefix(&self, _: &str) -> Result<Vec<String>> {
            unreachable!()
        }
        fn any_key_after(&self, _: &str) -> Result<Option<String>> {
            unreachable!()
        }
        fn delete(&self, _: &str) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn an_access_check_needs_a_write_and_the_same_bytes_back() {
        let refused = || Err(anyhow::anyhow!("refused"));
        let written = || Ok("etag".to_string());
        // Each refused conditional write is a trap: it must not count as proof.
        let check = |put_overwrite, get| {
            check_access(&Scripted {
                put_overwrite,
                get,
                compare_and_put: || Err(CasError::Conflict),
            })
            .map_err(|failure| failure.reason)
        };
        type Get = fn() -> Result<Option<Vec<u8>>>;
        let same: Get = || Ok(Some(b"tandem bucket check\n".to_vec()));
        assert_eq!(check(written, same), Ok(()));
        assert_eq!(check(refused, same), Err("bucket_write_failed"));
        let bad: [Get; 3] = [
            || Err(anyhow::anyhow!("refused")),
            || Ok(None),
            || Ok(Some(b"other".to_vec())),
        ];
        for get in bad {
            assert_eq!(check(written, get), Err("bucket_read_failed"));
        }
    }

    #[test]
    fn an_access_check_of_a_directory_needs_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bucket");
        let store = open_directory(&root, &Metrics::default()).unwrap();
        // A new bucket has no object yet, and that is not a failure.
        check_access(store.as_ref()).unwrap();
        check_access(store.as_ref()).unwrap();
        assert_eq!(store.list_prefix("").unwrap(), ["_tandem/ready"]);

        // A directory in the place of the object: nobody can write it, not even
        // root, while a stale compare-and-swap would still be refused politely.
        let object = root.join("_tandem/ready");
        std::fs::remove_file(&object).unwrap();
        std::fs::create_dir(&object).unwrap();
        let failure = check_access(store.as_ref()).unwrap_err();
        assert_eq!(failure.reason, "bucket_write_failed");

        std::fs::remove_dir_all(&root).unwrap();
        let failure = check_access(store.as_ref()).unwrap_err();
        assert_eq!(failure.reason, "bucket_write_failed");
        assert!(!root.exists(), "a check must not make a new bucket");
    }

    #[test]
    fn the_wrapper_keeps_the_identity_of_the_bucket() {
        let bucket: Arc<dyn ObjectStore> = Arc::new(Scripted {
            put_overwrite: || Ok("etag".into()),
            get: || Ok(None),
            compare_and_put: || Err(CasError::Conflict),
        });
        let store = wrap(bucket, None, &Metrics::default(), &Guard::default());
        assert_eq!(store.backend_name(), "scripted");
        assert_eq!(store.describe(), "scripted");
    }
}
