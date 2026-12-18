# Deployment and recovery

This document owns operator procedures. Use `tandem --help` for current flags,
[ARCHITECTURE.md](../ARCHITECTURE.md) for boundaries, and
[reliability.md](reliability.md) for why the recovery order is safe.
For a new deployment, start with the [self-hosting guide](self-hosting.md): it
covers your own S3 endpoint, a supervised Linux host, agent onboarding, and a
local Docker storage example.

## Production shape

Run one active native host under a service manager. The forge stores its
repository catalog (`_forge/catalog.json`) and published history in the
bucket. Each repository has a disposable colocated jj/Git cache beneath the
host cache root. Repository engines load independently with bounded concurrent
recovery and stay resident up to the configured cap (`64` by default, evicting
idle engines as needed). The host admits at most four concurrent cold opens,
three general decoded request bodies plus one bounded writer control body, and
four active publishes across the host; each repository has one active publish and
up to eight queued. Staged objects stop below 64 MiB per repository to reserve
WAL framing and metadata, and at 512 MiB across the host. An encoded WAL entry
is capped at 64 MiB before its output allocation.

Keep your S3 bucket credentials, Tailscale configuration, and systemd service
definition backed up outside the host. Never run a replacement alongside an
active host: stop or fence the old process first.

Keep a protected deployment record outside the host that identifies the binary
checksum, service definition, bucket and prefix, tailnet hostname, and Tailscale
ACL policy. Do not put secret values in that record or in this repository.

For a host replacement, preserve the reviewed binary, service unit, bucket
configuration, and Tailscale identity/ACLs outside both machines. Fence the
serving machine and verify its listener is absent before provisioning the
replacement. Recover a known repository on the new host first; `/healthz` is
only an availability check. Walk acknowledged operations and compare exact file
bytes before routing tailnet traffic to the replacement. Keep the old machine
fenced and intact until the replacement has accepted and recovered a new
publish. Apply the same readiness gate before rollback.

Before admitting clients:

1. Create and access-test a dedicated S3-compatible bucket or prefix. Do not
   apply object-expiration rules.
2. Run `tandem serve --auth tailscale` on your tailnet host (or `--auth none` for
   isolated local loopback testing).
3. Configure Tailscale ACL grants (`tandem.dev/cap/forge`) before admitting
   agents or CI peers; never expose `--auth none` on an untrusted interface.

The bucket must already exist. A filesystem bucket is useful for development,
but placing it inside the server repo means one disk failure loses both the
materialization and its supposed backup.

## Workspace access

In `--auth tailscale` mode, authentication and authorization are resolved per
request from the peer's Tailscale `WhoIs` record (or trusted `tailscale serve`
headers on loopback) and `tandem.dev/cap/forge` App Capability grants. There are
no workspace bearer tokens or local credential files.

Give each active agent a distinct workspace identity matching its Tailscale
grant (for example `"workspace": "$node"`). See the
[Tailscale grants guide](self-hosting.md#configure-tailscale-capability-grants)
for role configuration.

One workspace identity has one writer lease. Cooperating daemons refuse to
snapshot while another holder owns it. This is coordination, not a publish
authorization lock: the publish endpoint checks peer capability scope via
`crates/repository/src/scope.rs`, not the lease. Use distinct workspace
identities for distinct agents.

`--auth none` disables peer authentication for isolated local development and
testing (`td up` spawns a single-repo background server with `--auth none`). Do
not expose `--auth none` on a shared or untrusted network.

## Observability

- `tandem server status --json` is the machine-readable liveness and startup
  replay surface.
- `tandem server logs --json` streams structured daemon events. Persist service
  logs and apply retention outside Tandem.
- Run the server at normal verbosity and raise the streaming filter during an
  incident. Never enable ad-hoc credential or request-body logging.
- Every object-store operation emits `bucket_calls`, `bucket_read_bytes`, and
  `bucket_write_bytes`. Its operation and backend fields state the coverage;
  forge repository stores also carry the repository name. Catalog and WAL
  events retain separately named detail counters and are not added to the total
  object-store count. Publish events report admission wait and queue depth;
  repository coordination reports lock wait and hold time.
- Alert on repeated publish failures, index conflicts that do not settle,
  writer-lease churn, restart loops, storage errors, disk pressure, and an
  unexpectedly large cold replay.

The local control socket is unauthenticated by design and depends on filesystem
permissions. Do not expose it through a network proxy.

## Backups

Back up or replicate the bucket with versioning where available. A consistent
recovery point needs both the head index and every WAL object reachable from
it. Because publishes write WAL before the index, copying an index before its
referenced entries is unsafe; prefer object-store versioning/snapshots or stop
publishes while taking a manual copy.

Also preserve the server's operational state separately: Git remote
configuration, service definition, Tailscale ACL policy, and S3 bucket
credentials. The server repository itself accelerates restart
but is not the durable backup.

Periodically restore into an isolated empty directory and verify operation-log
walks plus exact file bytes. A backup that has not been replayed is untested.

## Recover a lost server disk

1. Stop or fence the old server so only one process can accept publishes.
2. Preserve logs and identify the exact bucket/prefix and S3 credentials.
3. Start Tandem against an empty directory and the existing bucket. Do not
   initialize a different history into that directory first.
4. Wait for startup replay to finish; do not admit clients during repeated
   startup failures.
5. Verify status and logs, walk the jj operation log, and read known files by
   revision to confirm byte identity.
6. Reconfigure the Git remote and credentials if they were lost with the disk,
   then fetch/push only after comparing the materialized state with upstream.
7. Admit a disposable workspace, publish a uniquely named file, restart once,
   and read those bytes back before reopening normal traffic.

Replay is incremental on a warm disk and reconstructive on an empty one. It is
idempotent, so retrying startup after correcting an external storage or
credential problem is safe.

## Respond to suspected bucket damage

Stop writers first. Do not delete, rename, compact, or overwrite objects while
diagnosing. Snapshot/version the affected prefix and retain server logs and the
local materialization.

- A missing index loses the authoritative current head set even if WAL entries
  remain.
- An index that names a missing or corrupt WAL entry cannot be safely replayed.
- A local repo ahead of an empty bucket is not a supported full-history
  backfill path.

Restore a mutually consistent index and WAL set into a new prefix, then perform
the lost-disk procedure against that prefix. Keep the original evidence until
the recovered repository passes byte-level verification and upstream Git
comparison.

## Routine upgrades and shutdown

Before upgrading the embedded jj engine, test cold recovery from a copy of the
existing bucket with the candidate binary. jj upgrades can change operation
and view identities even when their serialized data remains readable.

The jj 0.48.0 engine cold-recovers WAL written by Tandem's jj 0.45.1 engine,
but cannot replay WAL written by Tandem's former jj 0.38.0 engine. There is no
automatic history migration across incompatible jj versions. When an upgrade
changes identities, keep the existing host and matching clients until history
has been migrated and verified, or deliberately start a separate empty bucket
prefix. A successful start with a warm cache does not establish upgrade
compatibility.

Drain or pause workspace daemons, stop the server gracefully, retain the
current binary and configuration for rollback, deploy the new binary, and
watch startup replay before resuming writers. `tandem down` and service-manager
termination both request graceful shutdown; an unclean death must still
preserve every acknowledged publish.

For cross-machine acceptance and disaster-recovery drills, use the repo-local
`distributed-smoke` skill. For releases, use the `release` skill. Follow their verification and evidence procedures.
