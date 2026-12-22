# Deployment and recovery

Operator procedures for Tandem. Use `tandem --help` for current flags and
[ARCHITECTURE.md](../ARCHITECTURE.md) for system boundaries. For initial setup,
see the [self-hosting guide](self-hosting.md).

## Production shape and host replacement

Run one active native host under a service manager. The forge stores its catalog
and published history in the bucket. Each repository has a disposable local
repository cache plus a bounded local NVMe object cache
(`TANDEM_NVME_CACHE_MAX_BYTES`, default 2 GiB); wiping it costs re-fetches, not
durability. Engines load independently with bounded recovery concurrency and
stay resident up to a configurable cap, evicting idle engines as needed.

The bucket holds compressed immutable segments, an active checkpoint and its
manifest, and newer write-ahead entries. Cold boot loads the checkpoint and
replays only the trailing delta.

Back up S3 credentials, Tailscale config, and the systemd unit outside the host,
plus a protected deployment record naming the binary checksum, service unit,
bucket/prefix, tailnet hostname, and ACL policy (never secrets). Never run two
active hosts against the same bucket:

1. Fence or stop the previous host and verify its listener is absent.
2. Provision the replacement with the reviewed binary, service unit, bucket
   config, and Tailscale identity/ACLs.
3. Recover a known repository before routing traffic; `/healthz` checks only the
   HTTP listener. Walk acknowledged operations and verify exact file bytes.
4. Keep the old host fenced until the replacement accepts and recovers a new
   publish. Apply the same gate before rollback.

Before admitting clients, test access to the dedicated S3 bucket, run the
forge with Tailscale authentication, and configure `tandem.dev/cap/forge`
grants. Keep development filesystem buckets outside the server repo.

## Workspace access

In `--auth tailscale` mode, authentication and authorization resolve per request
from Tailscale peer identity and `tandem.dev/cap/forge` grants. Give each agent
a distinct workspace identity matching its grant (for example `"workspace":
"$node"`); see
[Tailscale capability grants](self-hosting.md#configure-tailscale-capability-grants).

Each workspace identity holds one writer lease so cooperating daemons do not
snapshot concurrently. The lease is coordination, not publish authorization; the
publish endpoint enforces peer capability scope directly. `--auth none` disables
peer auth for isolated local dev/testing (`td up`); never expose it on a shared
or untrusted network.

## Observability

- `tandem server status --json`: machine-readable liveness and startup replay.
- `GET /api/storage` (`td repo status`): backend, `checkpointId`,
  `checkpointLoaded`, `replayedEntries`, segment/object counts, and NVMe cache
  capacity, usage, hits, misses, and evictions. A clean checkpoint cold boot
  reports `checkpointLoaded: true` with only the WAL delta in `replayedEntries`.
- `tandem server logs --json`: structured daemon events. Persist and retain logs
  outside Tandem; raise verbosity only during incidents and never log
  credentials or request bodies.
- Object-store events emit `bucket_calls`, `bucket_read_bytes`, and
  `bucket_write_bytes` (with operation, backend, and repo fields; catalog/WAL
  detail counters are separate). Publish events report admission wait and queue
  depth; coordination reports lock wait and hold time.
- Alert on repeated publish failures, unsettled index conflicts, lease churn,
  restart loops, storage errors, disk pressure, unexpectedly large cold replay,
  and checkpoint boots with high `replayedEntries`.

The local control socket is unauthenticated and protected by filesystem
permissions; do not proxy it over a network.

## Storage administration

Check `td repo status` or `GET /api/storage` before and after maintenance. Tune
the NVMe cache via `TANDEM_NVME_CACHE_MAX_BYTES` (bytes, default 2 GiB) in the
service environment with headroom for other disk users.

By default the forge checks hourly (3600 seconds) for repositories with new
publishes, WAL entries, or unpacked shards and runs compaction with garbage
collection (GC) where needed. Set `TANDEM_COMPACT_INTERVAL_SECS` or
`--compact-interval-secs` to change the interval in seconds. Set it to `0` to
disable automatic maintenance. Restart the service after changing its environment.

For manual maintenance, run `td repo compact` (admin) or `POST /api/compact`
to pack reachable objects into a compressed segment, write a checkpoint, and
update the checkpoint manifest. Add `--gc` (`{"gc": true}`) to sweep superseded
checkpoints and covered WAL entries after the new manifest is durable.
Compaction is safe while serving. Prefer a low-traffic window and verify
`checkpointLoaded` and `replayedEntries` on the next cold restart.
Never delete bucket objects or apply lifecycle rules outside this protocol.

- `td repo import`: uploads a local Git bundle by default (`--server-local` for
  a Git directory on the server host), or imports a GitHub repository via
  `github:<owner>/<repo>` (add `--mirror` to enable one-way push mirroring).
- `td repo export`: downloads a Git bundle (`GET /api/export/git-bundle`) and
  unpacks bookmarks (or `--rev` into `--branch`), or saves `--bundle`.
- `td repo delete`: removes the repo from the catalog and deletes the host cache
  (`--purge` / `?purge=true` also deletes `repos/<name>/`).
- `td repo mirror status` / `td repo mirror sync`: inspects or triggers
  one-way GitHub push mirroring (admin access required to configure, sync, or
  remove a mirror).
- `td github status`: inspects whether the host-side GitHub App is configured
  and its source (`/var/lib/tandem` or `TANDEM_GITHUB_APP_*` env override).

## Backups

Replicate or version the bucket. A consistent recovery point requires the head
index, checkpoint manifest with its active checkpoint, live segments, newer WAL
entries, and workspace shard metadata/bundles together. Because WAL writes
precede index updates, prefer versioning or snapshots. For manual copies,
stop the forge to pause publishes and automatic compaction. Mark-before-sweep
GC removes stale objects only after publishing the new manifest, keeping older
versioned snapshots consistent.

Back up `/etc/tandem/host.env`, `/var/lib/tandem` (`github-app.pem` and
`github-app.json`, or `/etc/tandem/github-app.pem` if using the env override),
Git remote config, service unit, Tailscale ACL policy, and S3 credentials
outside the host—never in the bucket or repository. Periodically restore into
an isolated empty directory and run history checks and exact byte verification.

## Recover a lost server disk

1. Stop or fence the old server so only one process accepts publishes.
2. Preserve logs and confirm the exact bucket, prefix, and S3 credentials.
3. Start Tandem against an empty directory and the existing bucket without
   initializing a new history there first.
4. Wait for startup replay; keep clients out during repeated startup failures.
5. Verify status, logs, history checks, and exact file bytes by revision.
6. Reconfigure the Git remote and credentials if lost, then fetch/push only
   after comparing materialized state with upstream.
7. Admit a disposable workspace, publish a uniquely named file, restart once,
   and read those bytes back before reopening traffic.

Replay is incremental on a warm disk, reconstructive on an empty disk (loading
the active checkpoint plus trailing WAL delta, or full history without a
checkpoint), and idempotent. Confirm with `GET /api/storage`.

## Respond to suspected bucket damage

Stop the forge and all other writers first. Do not delete, rename, compact,
or overwrite objects while diagnosing. Snapshot or version the affected prefix and keep server logs and
the local materialization.

- A missing index loses the authoritative head set even if WAL entries remain.
- An index naming a missing or corrupt WAL entry cannot be safely replayed.
- A manifest naming a missing/corrupt checkpoint or segment, or a workspace
  pointer naming a missing shard bundle, cannot be safely replayed.
- A local repo ahead of an empty bucket is not a supported backfill path.

Restore a mutually consistent index, manifest, checkpoint, segment, and WAL set
into a new prefix, then run lost-disk recovery against it. Keep original
evidence until byte-level verification and upstream Git comparison pass.

## Routine upgrades and shutdown

Before upgrading, test cold recovery on a copy of the existing bucket with the
candidate binary; a warm-cache start does not verify compatibility. Drain or
pause workspace daemons, stop gracefully (`tandem down` or service manager),
retain the prior binary and config for rollback, and watch startup replay
before resuming writers.

Use the repo-local `distributed-smoke` skill for cross-machine recovery drills
and the `release` skill for releases.
