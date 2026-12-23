//! What a publish and a land cost as the repository grows.
//!
//! The repository runs in this process on a filesystem bucket, so the numbers
//! show local work and the bytes sent to the bucket, not a network.

use std::path::Path;
use std::time::Instant;

use anyhow::{ensure, Result};
use base64::Engine as _;
use jj_lib::backend::{CopyId, FileId, Tree, TreeId, TreeValue};
use jj_lib::repo_path::RepoPathComponentBuf;
use jj_lib::settings::UserSettings;
use jj_tandem_jj::{proto_convert, protos};
use jj_tandem_protocol::forge::{FileChange, FileChangeAction, LandRequest, SnapshotRequest};
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_repository::{PublishAuthority, Repository};
use prost::Message as _;

const FILES_PER_DIRECTORY: usize = 100;
const ROUNDS: usize = 40;
const HISTORY: usize = 1_000;
const ADMIN: PublishAuthority = PublishAuthority::Admin;

/// A client that edits one file and uploads only what changed.
struct Client {
    directories: Vec<Vec<Vec<u8>>>,
    directory_ids: Vec<Vec<u8>>,
    commit: Vec<u8>,
    /// The first commit. It has no parent, so nothing below it can tell which
    /// of its files are not new.
    first: protos::simple_store::Commit,
    operation: Vec<u8>,
}

fn tree(repo: &Repository, entries: Vec<(String, TreeValue)>) -> Result<Vec<u8>> {
    let entries = entries
        .into_iter()
        .map(|(name, value)| Ok((RepoPathComponentBuf::new(name)?, value)))
        .collect::<Result<_>>()?;
    let tree = proto_convert::tree_to_proto(&Tree::from_sorted_entries(entries));
    Ok(repo.put_object_sync("tree", &tree.encode_to_vec())?.0)
}

fn directory(repo: &Repository, files: &[Vec<u8>]) -> Result<Vec<u8>> {
    let entry = |(number, id): (usize, &Vec<u8>)| {
        let value = TreeValue::File {
            id: FileId::new(id.clone()),
            executable: false,
            copy_id: CopyId::placeholder(),
        };
        (format!("f{number:03}"), value)
    };
    tree(repo, files.iter().enumerate().map(entry).collect())
}

fn content(file: usize, round: usize) -> String {
    format!("file {file}\n{}{round:04}\n", "some text\n".repeat(100))
}

impl Client {
    fn start(repo: &Repository, files: usize) -> Result<Self> {
        let ids = (0..files)
            .map(|file| Ok(repo.put_object_sync("file", content(file, 0).as_bytes())?.0))
            .collect::<Result<Vec<_>>>()?;
        let directories: Vec<_> = ids
            .chunks(FILES_PER_DIRECTORY)
            .map(<[Vec<u8>]>::to_vec)
            .collect();
        let directory_ids = directories
            .iter()
            .map(|files| directory(repo, files))
            .collect::<Result<_>>()?;
        let mut client = Self {
            directories,
            directory_ids,
            commit: vec![0; 20],
            first: Default::default(),
            operation: from_hex(&repo.get_heads_sync()?.heads[0])?,
        };
        client.publish(repo, 0)?;
        let first = repo.get_object_sync("commit", &client.commit)?;
        client.first = protos::simple_store::Commit::decode(first.as_slice())?;
        Ok(client)
    }

    fn edit(&mut self, repo: &Repository, round: usize) -> Result<()> {
        let file = round * 37 % (self.directories.len() * FILES_PER_DIRECTORY);
        let (at, name) = (file / FILES_PER_DIRECTORY, file % FILES_PER_DIRECTORY);
        self.directories[at][name] = repo
            .put_object_sync("file", content(file, round).as_bytes())?
            .0;
        self.directory_ids[at] = directory(repo, &self.directories[at])?;
        Ok(())
    }

    /// Upload the commit and its operation, publish, and return the publish time.
    fn publish(&mut self, repo: &Repository, round: usize) -> Result<f64> {
        let entry = |(number, id): (usize, &Vec<u8>)| {
            (
                format!("d{number:03}"),
                TreeValue::Tree(TreeId::new(id.clone())),
            )
        };
        let root = tree(
            repo,
            self.directory_ids.iter().enumerate().map(entry).collect(),
        )?;
        let commit = protos::simple_store::Commit {
            parents: vec![self.commit.clone()],
            root_tree: vec![root],
            change_id: (round as u128 + 1).to_be_bytes().to_vec(),
            description: format!("round {round}"),
            ..Default::default()
        };
        self.commit = repo.put_object_sync("commit", &commit.encode_to_vec())?.0;
        self.publish_head(repo, self.commit.clone())
    }

    /// Give the first commit another description, as `jj describe` does, and
    /// return the publish time.
    fn describe_first(&mut self, repo: &Repository, description: &str) -> Result<f64> {
        self.first.description = description.to_owned();
        let commit = repo
            .put_object_sync("commit", &self.first.encode_to_vec())?
            .0;
        self.publish_head(repo, commit)
    }

    fn publish_head(&mut self, repo: &Repository, commit: Vec<u8>) -> Result<f64> {
        let view = protos::simple_op_store::View {
            head_ids: vec![commit],
            ..Default::default()
        };
        let operation = protos::simple_op_store::Operation {
            view_id: repo.put_view_sync(&view.encode_to_vec())?,
            parents: vec![self.operation.clone()],
            ..Default::default()
        };
        let operation = repo.put_operation_sync(&operation.encode_to_vec())?;
        let version = repo.get_heads_sync()?.version;
        self.operation = operation.clone();
        let start = Instant::now();
        let result = repo.update_op_heads_sync(operation, version, None, &ADMIN)?;
        let elapsed = milliseconds(start);
        ensure!(result.ok, "publish was not acknowledged");
        Ok(elapsed)
    }
}

fn land(repo: &Repository, base: &str, round: usize) -> Result<f64> {
    let workspace = format!("agent-{round}");
    let request = SnapshotRequest {
        expected_version: None,
        base_rev: Some(if round == 0 { base } else { "main" }.to_owned()),
        description: Some(format!("land {round}")),
        sparse_paths: None,
        changes: vec![FileChange {
            path: "d000/f000".to_owned(),
            action: FileChangeAction::Upsert,
            content_base64: Some(
                base64::engine::general_purpose::STANDARD.encode(content(0, 5_000 + round)),
            ),
            file_id: None,
            executable: None,
            symlink_target: None,
        }],
    };
    let commit = repo
        .snapshot_workspace_sync(&workspace, &request, &ADMIN)?
        .commit_id;
    let request = LandRequest {
        source: commit,
        target_bookmark: None,
        allow_conflicts: None,
        message: None,
    };
    let start = Instant::now();
    let landed = repo.land_sync(request, &ADMIN)?;
    let elapsed = milliseconds(start);
    let unedited = "d000/f001";
    ensure!(repo.read_file_sync(&landed.landed_commit_id, unedited)?.3 == content(1, 0).as_bytes());
    Ok(elapsed)
}

fn milliseconds(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn percentiles(mut samples: Vec<f64>) -> String {
    samples.sort_by(f64::total_cmp);
    let at = |percent: usize| samples[(samples.len() - 1) * percent / 100];
    format!("p50 {:7.2} ms  p95 {:7.2} ms", at(50), at(95))
}

fn wal_bytes(bucket: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(bucket.join("wal"))? {
        total += entry?.metadata()?.len();
    }
    Ok(total)
}

fn main() -> Result<()> {
    let settings = UserSettings::from_config_and_home_dir(
        jj_lib::config::StackedConfig::with_defaults(),
        None,
    )?;
    let root = tempfile::tempdir()?;
    let open = |name: &str| {
        let bucket = root.path().join(format!("{name}-bucket"));
        std::fs::create_dir_all(&bucket)?;
        let disk = root.path().join(format!("{name}-disk"));
        let repo = Repository::new(&settings, disk, Some(&bucket.to_string_lossy()))?;
        anyhow::Ok((repo, bucket))
    };

    for files in [100, 1_000, 5_000] {
        let name = files.to_string();
        let (repo, bucket) = open(&name)?;
        let mut client = Client::start(&repo, files)?;
        let before = wal_bytes(&bucket)?;
        let samples = (1..=ROUNDS)
            .map(|round| {
                client.edit(&repo, round)?;
                client.publish(&repo, round)
            })
            .collect::<Result<_>>()?;
        let bytes = (wal_bytes(&bucket)? - before) / ROUNDS as u64;
        println!(
            "publish {files:5} files  {}  {bytes:8} WAL bytes",
            percentiles(samples)
        );

        let before = wal_bytes(&bucket)?;
        let base = to_hex(&client.commit);
        let samples = (0..ROUNDS)
            .map(|round| land(&repo, &base, round))
            .collect::<Result<_>>()?;
        let bytes = (wal_bytes(&bucket)? - before) / ROUNDS as u64;
        println!(
            "land    {files:5} files  {}  {bytes:8} WAL bytes",
            percentiles(samples)
        );
    }

    // What a publish learns once is worth nothing after an open or a compaction,
    // so the first one after these shows if the cost follows the change.
    for files in [100, 5_000, 50_000] {
        let name = format!("first-{files}");
        let (repo, _) = open(&name)?;
        let mut client = Client::start(&repo, files)?;
        drop(repo);
        let (repo, _) = open(&name)?;
        let restarted = client.describe_first(&repo, "restart")?;
        let warm = client.describe_first(&repo, "warm")?;
        repo.compact_sync(true)?;
        let compacted = client.describe_first(&repo, "compaction")?;
        repo.compact_sync(true)?;
        drop(repo);
        let (repo, _) = open(&name)?;
        let both = client.describe_first(&repo, "compaction and restart")?;
        println!(
            "describe {files:6} files  first publish after: restart {restarted:8.2} ms, \
             compaction {compacted:8.2} ms, compaction and restart {both:8.2} ms; \
             later {warm:6.2} ms"
        );
    }

    let (repo, _) = open("history")?;
    let mut client = Client::start(&repo, 1_000)?;
    for round in 1..=HISTORY {
        client.edit(&repo, round)?;
        client.publish(&repo, round)?;
    }
    drop(repo);
    let start = Instant::now();
    let (repo, _) = open("history")?;
    let opened = milliseconds(start);
    client.edit(&repo, HISTORY + 1)?;
    let first = client.publish(&repo, HISTORY + 1)?;
    client.edit(&repo, HISTORY + 2)?;
    let second = client.publish(&repo, HISTORY + 2)?;
    println!(
        "restart with {HISTORY} operations after the checkpoint: open {opened:.1} ms, \
         first publish {first:.1} ms, second publish {second:.1} ms"
    );
    Ok(())
}
