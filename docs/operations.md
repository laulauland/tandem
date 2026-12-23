# Deployment and recovery

Operator procedures for Tandem. Use `tandem --help` for current flags and
[ARCHITECTURE.md](../ARCHITECTURE.md) for system boundaries. For initial setup,
see the [self-hosting guide](self-hosting.md).

## Production shape and host replacement

Run the native host under a service manager, with a
[standby](#run-a-standby) if a lost host must not stop the service. The forge stores its catalog
and published history in the bucket. Each repository has a disposable local
repository cache plus bounded local NVMe caches
(`TANDEM_NVME_CACHE_MAX_BYTES`, default 2 GiB: one half for objects that the host
wrote, one half for segments of the bucket); wiping them costs re-fetches, not
durability. Engines load independently with bounded recovery concurrency and
stay resident up to a configurable cap, evicting idle engines as needed.

The bucket holds a checkpoint, which is a manifest and the immutable files that it
names, and newer write-ahead entries. Cold boot loads the checkpoint and
replays only the trailing delta.

Back up S3 credentials, Tailscale config, and the systemd unit outside the host,
plus a protected deployment record naming the binary checksum, service unit,
bucket/prefix, tailnet hostname, and ACL policy (never secrets). To replace a host:

1. Provision the replacement with the reviewed binary, service unit, bucket
   config, and Tailscale identity/ACLs. Start it. It waits as a standby.
2. Stop the previous host, and wait until `/readyz` of the replacement answers
   `200`.
3. Walk acknowledged operations of a known repository and verify exact file bytes
   before you route traffic. Apply the same gate before rollback.

Two servers with different bucket settings, such as another prefix, do not see the
lease of each other. A server of v0.5.0 or older has no lease: stop it before you
start a newer one on its bucket.

Before admitting clients, test access to the dedicated S3 bucket, run the
forge with Tailscale authentication, and configure `tandem.dev/cap/forge`
grants. Keep development filesystem buckets outside the server repo.

## Run a standby

Start a second server on another machine with the same bucket, its own data
directory, and the same configuration. There is no flag: the first server that
gets the lease is active, and each other one waits. Send clients only to the server
whose `/readyz` answers `200`; all others answer `503` with `Retry-After`.

| Event | Time without service |
| --- | --- |
| Clean stop (`SIGTERM`, `tandem down`) | About 1 second, after the open requests ended |
| Crash, and the service manager starts the same server again | The start of the process |
| Lost or frozen machine | 10 to 12 seconds |
| Bucket out of reach for more than 8 seconds | Until the bucket answers, and 1 to 12 seconds more |

Add the time that your load balancer needs, and the first read of each repository
from the bucket. Clients try again by themselves; an event stream connects again.

- A server that lost the lease starts itself again as a standby within 5 seconds, with
  the same process id, also when a call hangs or the bucket does not answer. It logs one line for each change of its role, with the cause.
- If the bucket is a directory and its disk goes away, the server does not make a new
  bucket. It waits until the old one, with its `_forge/lease.json`, is back. If you
  want an empty bucket in its place, restart the server.
- If the bucket is a directory, a process that is frozen while it holds the lock of the
  bucket (`.tandem-bucket-lock`) also stops all writes of the other servers. The
  takeover then waits until the process goes on or ends: kill it. A bucket on S3 has
  no such lock.
- Only one server can [use a data directory](#caches-after-a-hard-stop). Never start a server on a copy of the
  data directory of another one: `.tandem-host/server-id` says that they are the same
  server, and the copy then takes the lease without a wait. If you must copy, delete
  that file from the copy.
- Give GitHub App credentials to both servers through the environment. Credentials
  that `td` stored on one host are not on the other one.
- Each call to the bucket must take less than 3 seconds. A server that waits confirms
  this with a write before it becomes active. While the bucket is slower, no server
  is active, and each one logs `the bucket is too slow to keep the lease`.
- The lease costs the active server 1,200 writes an hour, and each standby 3,600
  reads.

To update without a long break: update the standby, wait until its log says that it
waits, then restart the active server. The updated one takes over.

## Kubernetes

Adapt the [Kustomize base](../deploy/kubernetes/base) with your image and a
dedicated bucket prefix. Supply the two AWS credential variables from
[storage setup](self-hosting.md#use-your-own-s3-service) in the `tandem-s3`
Secret. Use nodes where UID 10001 can query the mounted Tailscale socket,
preserve the client's tailnet source address, and restrict the unauthenticated
ops port to probes and trusted scrapers.

The base runs two pods: one is active and one is a [standby](#run-a-standby). A
standby is healthy but not ready, so the Service does not use it.

- An update replaces only the standby, and then waits for you. So an image that
  cannot be pulled, or a release that cannot start, never stops the active pod.
  `0/1 Running` is not sufficient to finish the update: such a pod can still fail its
  check of the bucket. Scale the old replica set down only when the new pod passed
  its startup probe and stands by:

  ```sh
  kubectl get pods -l app=tandem         # NEW is the youngest pod
  kubectl wait pod/NEW --for=jsonpath='{.status.containerStatuses[0].started}'=true
  kubectl logs NEW | grep 'standing by'  # no line: do not go on
  kubectl get replicasets -l app=tandem  # the old one shows 1 under READY
  kubectl scale replicaset OLD --replicas=0
  ```

  The old pod gives the lease to the new one, and Kubernetes starts the second new
  pod. Do not delete the old pod instead: Kubernetes would start the old image again,
  and that pod could take the lease. To go back, use
  `kubectl rollout undo deployment/tandem` and finish it in the same way.
- Kubernetes counts one of two pods as available. `kubectl rollout status` therefore
  never ends, and the Deployment reports `ProgressDeadlineExceeded`.
- Do not add a disruption budget that requires one available pod: it blocks each
  drain of the node with the active pod.
- An unreachable node needs no action. Its pod can do nothing after its lease ended.

To rehearse recovery on Linux, build the release binary, then run
`uv run python testing/kubernetes/bench.py` from the repository root with
kubectl, mise and Docker with platform-specific image export. Have the node
and MinIO images named in the [bench](../testing/kubernetes/bench.py) available
locally. It packages the binary and runtime libraries, then runs the
[kind overlay](../deploy/kubernetes/kind) with authentication disabled. Use
only on an isolated machine. The bench removes the test image and cluster by
default. If you keep the cluster, use the printed kubeconfig to inspect it
and delete it when finished.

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

## Client object cache

All workspaces of one OS user share one object cache on the client machine, so
the second agent on a machine does not download what the first one has. Set its
location with `TANDEM_CACHE_DIR` and its size limit with
`TANDEM_CACHE_MAX_BYTES`; `tandem --help` gives the defaults. The least recently
used objects go first. It is safe to delete the directory at any time.

- Objects are kept apart by server URL, which includes the repository name.
  One repository never answers for another, even when both hold the same bytes.
- Content is checked when it arrives; see
  [architecture](../ARCHITECTURE.md) for what the client can check. Every entry
  is checked against its own checksum on each read; a damaged entry is removed
  and downloaded again.
- The cache is private to the OS user. Do not point it at a directory that a
  different user can read or write, and do not share it between OS users with
  different repository grants.
- If you revoke a grant, the server refuses new reads immediately, but objects
  that were already downloaded stay on the client, as do its workspaces.
- Releases up to v0.5.0 wrote entries outside `objects-v2`. Tandem does not read
  or remove them. Delete them when no older client uses the directory.

## Monitoring

| Endpoint | Meaning | Who can read it |
| --- | --- | --- |
| `GET /healthz` | The process answers. Use it for liveness. | Anybody |
| `GET /readyz` | The host is active, wrote to the bucket, and read it back recently: `200`, or `503` with `reasons`. Use it for readiness and load balancers. | Anybody |
| `GET /metrics` | Prometheus text. Its labels name repositories. | Admin on `*` |

`reasons` of a server that is not active says `role_standby` (it waits for the lease),
`role_opening` (it has the lease and opens its repositories), or `role_fenced` (it lost the lease and starts again).

`/readyz` does not call the bucket. Every 15 seconds a background task writes one
small object (`_tandem/ready`) and reads the same bytes back, with a limit of 10
seconds. The host is ready if and only if the last success started less than 45
seconds ago. One failed probe therefore changes nothing. But a bucket that fails or
hangs also stops the renewal of the lease, and that takes the host out of service
after 8 seconds. The log names the error of each failed probe;
`/readyz` contains fixed words only. The probe does not detect a full local disk;
monitor that on the host.

`/readyz` says nothing about one repository. A repository that is
[behind the bucket](../ARCHITECTURE.md#object-storage-and-recovery) refuses its
own writes with `503`, and the others stay in service.
`tandem_repositories_behind{state}` counts them: `behind` is normal for a moment
during a publish, `blocked` could not apply the index of the bucket, and
`poisoned` had a panic and needs a restart. After each successful probe the host
tries to repair them, for 10 seconds at most, and the log names each repository
that it could not repair, with the cause.

In Kubernetes, use `/readyz` for `readinessProbe` with `periodSeconds: 1` and
`failureThreshold: 1`: each second of the period makes a takeover longer. Use `/healthz` for `livenessProbe`, never `/readyz`:
a restart does not repair a bucket, and it empties the host's warm state.

With `--auth tailscale`, a Prometheus server on the tailnet needs a
`tandem.dev/cap/forge` grant with role `admin` on `*`. For a scraper without a
tailnet identity, start a second listener with `--ops-listen 127.0.0.1:9464`
(`TANDEM_OPS_LISTEN`). It serves only these three endpoints and has **no
authentication**: everybody who can connect can read the repository names. It
is off by default. Bind it to loopback or to a private monitoring network.

```yaml
scrape_configs:
  - job_name: tandem
    scrape_interval: 15s
    static_configs:
      - targets: ["127.0.0.1:9464"]
```

Metrics that matter, and when to alert:

| Metric | Alert when |
| --- | --- |
| `tandem_ready` | `sum(tandem_ready) < 1` over all servers of one bucket for 1 minute: nobody serves. |
| `tandem_lease_active` | `sum(tandem_lease_active) > 1` for 1 minute: two servers do not share one lease, so their bucket settings differ. `count(tandem_lease_active) < 2` for 10 minutes: there is no standby. |
| `tandem_lease_epoch` | `changes(max(tandem_lease_epoch)[1h:]) > 3`: takeovers. An update makes one. The log has the cause of each. |
| `tandem_lease_seconds_left` | Less than 3 on the active server: the next slow renewal ends the lease. Normal is 5 to 8. |
| `tandem_lease_renewal_failures_total` | `increase(...[10m]) > 3`: the bucket is slow or fails for small writes. |
| `tandem_lease_takeover_seconds` | It is more than 15: how long the last takeover of this server took. |
| `tandem_repositories_behind{state}` | `state=~"blocked\|poisoned"` is more than 0 for 2 minutes: these repositories take no writes. The log names them. |
| `tandem_damaged_caches` | It is more than 0: see [Damaged host caches](#damaged-host-caches). |
| `tandem_untrusted_caches_total` | It increases while the host did not restart. Each one is a cold start of a repository: see [Caches after a hard stop](#caches-after-a-hard-stop). |
| `tandem_http_requests_total{route,method,status}` | The share of `5xx` is more than 1% for 10 minutes. |
| `tandem_publish_rejected_total{repository,reason}` | `rate(...[5m]) > 0` for 10 minutes: publishers get `503`, or `500` for `closed`. `queue_full` and `peer_full` are too much load, for the repository or from one identity. `host_full`: too many publishes wait on this host, and this repository has its share. `outage` is the bucket. |
| `tandem_publish_lane_closed{repository}` | It is more than 0: a publish had a panic, and the server needs a restart. |
| `tandem_publish_group_age_seconds{repository}` | It is more than 30: the publishes of this repository wait for a step that hangs. It is 0 when no group is in progress. |
| `tandem_publish_wait_seconds` | p95 is more than 5 seconds. See below for the cause. |
| `tandem_body_admission_wait_seconds` | p95 is more than 1 second: the uploads of this host wait for memory. |
| `tandem_object_streams_rejected_total` | `rate(...[5m]) > 0` for 10 minutes: clones and updates come back later, because `tandem_object_streams_active` is at `tandem_object_streams_limit`. A high `tandem_object_stream_hold_seconds` means slow readers or slow reads. |
| `tandem_history_streams_rejected_total` | The same for the operations that clients read before a save or a command. These streams have places of their own. While they are refused, saves are slow. |
| `tandem_bucket_operation_duration_seconds{operation,outcome}` | `outcome="error"` increases, or p99 leaves its normal range. `conflict` is a lost compare-and-swap: some are normal. |
| `tandem_land_duration_seconds{outcome}` | `outcome="error"` increases. |
| `tandem_actor_errors_total{actor}` | It increases for 3 intervals, for example `actor="compaction"`. |
| `tandem_uncompacted_entries`, `tandem_uncompacted_bytes` | More than 1,000 entries or 512 MiB for 15 minutes: compactions fail or are too slow, and each cold start reads all of these entries. A compaction is due at 128 entries or 64 MiB. |
| `tandem_compaction_duration_seconds_count{outcome="error"}` | It increases for 3 intervals. The log names the repository and the error. One error is normal if another host compacted at the same time. |
| `tandem_compaction_last_duration_seconds` | It is more than half of the compaction interval. |
| `tandem_repository_lock_hold_seconds{operation="compact"}` | p99 is more than 0.1 seconds: publishes wait for this part of a compaction. |
| `tandem_staged_bytes / tandem_staged_bytes_limit` | More than 0.8: publishes and landings get `503` at 1. |
| `tandem_resident_engines / tandem_resident_engines_limit` | 1 together with `503` answers: too many repositories are busy. |

The publishes of one repository wait in one queue and go to the bucket in groups:
[how a group works](../ARCHITECTURE.md#publish-lane). How to see what is wrong:

- **Overload:** `tandem_publish_queued` does not get to 0. A group takes 32 at
  most. At 256 new publishes get `queue_full`. The queue can still grow to 287,
  because a failed group goes back to it.
- **Greedy peer:** `reason="peer_full"`: one identity has 128 publishes in the
  queue. The log line `publishes are refused` names the largest identity.
- **Hanging step:** `tandem_publish_group_age_seconds` grows. The log line
  `a step of a publish group is slow` names the repository and the step after 10
  to 30 seconds, once for each step.
- **Slow bucket:** `tandem_publish_phase_seconds` is high for `store`, `write` or
  `read`.
- **Slow disk:** the same metric is high for `plan` or `apply`. They
  read the host cache and write to it, but do not sync it. If all phases are short
  and the wait is long, see the lock time of `compact`.
- **Closed lane:** `tandem_publish_lane_closed` is 1. The log has the panic. The
  publishes get `500`, because only a restart helps.
- **Slow uploads:** all request bodies of one repository take two thirds of the
  body memory of the host at most. A body that sends nothing for 30 seconds ends
  with `408`.

A `503` always has `Retry-After`. A client can repeat the same publish: if it
already arrived, it changes no head. The exception is the delete of a bookmark: when the
first one worked, the repeat gets `404`, and its text says so.

Use `tandem_wal_entry_bytes`, `tandem_bucket_bytes_total{key_class,direction}`,
`tandem_object_stream_bytes_total`, `tandem_history_stream_bytes_total`,
`tandem_cache_{hits,misses,evictions}_total`, `tandem_cache_used_bytes`, and
`tandem_event_subscribers` to find a cause or to plan capacity.

- `route` is a template such as `/api/files/{*path}`, without the
  `/repos/<name>` prefix. Request time ends at the response headers, so an open
  event stream does not distort it.
- Only the publish metrics have a `repository` label. The first 100
  repositories that a process opens have their own series until it stops; later
  ones share `_other`. `--single-repo` uses `single`.
- The cache metrics are about the cache of the host. The
  [client object cache](#client-object-cache) is in another process, on another
  machine, and reports only to the debug log of the client.
- A miss is one download of a segment. A hit is one read of a cached object, or
  of a segment, that needed no download. So `hits / (hits + misses)` is the part
  of these reads that needed no download. Evictions count objects and segments.
- The `uncompacted` metrics show the open repository that has the most. A
  repository counts from its first publish after it was opened.
- Counters are per process. Use `rate()` or `increase()`.

Other sources:

- `tandem server status --json`: machine-readable liveness and startup replay.
- `GET /api/storage` (`td repo status`): backend, `checkpointId`,
  `checkpointLoaded`, `replayedEntries`, segment/object counts, and NVMe cache
  capacity, usage, hits, misses, and evictions. A clean checkpoint cold boot
  reports `checkpointLoaded: true` with only the WAL delta in `replayedEntries`.
- `tandem server logs --json`: structured daemon events. Persist and retain logs
  outside Tandem; raise verbosity only during incidents and never log
  credentials or request bodies.
- Debug events name the repository of each bucket call, which the metrics do
  not. Publish events report admission wait and queue
  depth; coordination reports lock wait and hold time.
- Also alert on restart loops, lease churn, disk pressure, and checkpoint boots
  with high `replayedEntries`.

The local control socket is unauthenticated and protected by filesystem
permissions; do not proxy it over a network.

## Storage administration

Check `td repo status` or `GET /api/storage` before and after maintenance. Tune
the NVMe cache via `TANDEM_NVME_CACHE_MAX_BYTES` (bytes, default 2 GiB) in the
service environment with headroom for other disk users. The limit is for each
repository.

One half of the limit is for segments. Make that half larger than the packed data
(`segments/`) of your largest repository. If it is smaller, a client that reads all
files goes from segment to segment, and each file can cost the download of one
segment, up to 16 MiB or one larger object. The forge logs one warning for each
opened repository when a segment has to come again for want of room.

The forge compacts a repository, with garbage collection (GC), when 128 WAL
entries or 64 MiB are not compacted. By default it also checks hourly (3600
seconds) for repositories with new publishes, WAL entries, or unpacked shards.
It runs one automatic compaction at a time. Set `TANDEM_COMPACT_INTERVAL_SECS` or
`--compact-interval-secs` to change the interval in seconds. Set it to `0` to
disable all automatic compaction. Restart the service after changing its environment.

For manual maintenance, run `td repo compact` (admin) or `POST /api/compact`
to pack new objects into a compressed segment and to replace the checkpoint.
Add `--gc` (`{"gc": true}`) to sweep superseded checkpoint files and covered WAL
entries after the new manifest is durable. Compaction is safe while serving, and
publishes go on. Only the first compaction of a bucket that v0.5.0 or older wrote
reads all history: do it at a time with few users. Verify `checkpointLoaded` and `replayedEntries` on the next cold restart.
Never delete bucket objects or apply lifecycle rules outside this protocol.

- `td repo import`: uploads a local Git bundle by default (`--server-local` for
  a Git directory on the server host), or imports a GitHub repository via
  `github:<owner>/<repo>` (add `--mirror` to enable one-way push mirroring).
- `td repo export`: downloads a Git bundle (`GET /api/export/git-bundle`) and
  unpacks bookmarks (or `--rev` into `--branch`), or saves `--bundle`.
- `td repo delete`: removes the repo from the catalog. Its data in the bucket and
  its host cache stay, and a new repository with the same name gets the old data
  back. `--purge` / `?purge=true` deletes both, also the damaged caches.
  The data is under `repos/<directory>/`. The directory is `<name>@<id>`, and
  `<name>` for a repository that a release up to v0.5.0 created;
  `_forge/catalog.json` has it as `storage`.
- `td repo mirror status` / `td repo mirror sync`: inspects or triggers
  one-way GitHub push mirroring (admin access required to configure, sync, or
  remove a mirror).
- `td github status`: inspects whether the host-side GitHub App is configured
  and its source (`/var/lib/tandem` or `TANDEM_GITHUB_APP_*` env override).

The host cache of a repository also keeps uploads whose publish never came.
Nothing removes them automatically. To get this space back, run a compaction,
stop the forge, move `repos/<directory>` out of its cache directory (the name is
the same as in the bucket), and start the forge: it restores the repository from the bucket. Delete the moved directory
only after an exact byte check. Uploads without a publish are lost, and their
clients must run the command again.

### Damaged host caches

When the forge cannot open the host cache of a repository, it moves the cache to
`damaged/<directory>/<number>` in its cache directory and builds a new one from the
bucket. Before the move, the log names the error and the directory. The old
cache can have the only copy of an object that a release up to v0.5.0 did not store. Read some
files of the repository, then delete the directory. The forge deletes it only when
you purge the repository, so it uses disk space until then.

An error of the bucket does not move a cache. An error of the operating system,
such as too many open files, a full disk, or a missing permission, does not
either: correct the cause, and the next request opens the repository again.

To use the old cache again, stop the forge, delete `repos/<name>`, move the old
cache to that place, delete its file `.tandem-cache`, and start the forge. That
file says who wrote to the cache last. With it, the forge can refuse the cache
again. Without it, the forge uses the cache, and never deletes it.

### Caches after a hard stop

The forge does not sync the files of the host cache to the disk, because the
bucket has all data before a client gets an answer. After a power loss or a
kernel crash, a cache can thus have empty or old files. The forge does not trust
such a cache and builds it again from the bucket at the first use. The log gives
the reason, and `tandem_untrusted_caches_total` counts them.

- A clean stop (`SIGTERM`) on Linux keeps the caches, also for the next boot. A
  killed process keeps them on the same boot and mount.
- A clean stop gives the lease away first. Only then it flushes the file system of
  the cache and notes that the caches are complete. The flush also waits for the
  data of other programs, so on a busy disk it can take a minute. A standby does
  not wait for it, but a restart on the same directory does.
- `terminationGracePeriodSeconds` of Kubernetes and `TimeoutStopSec` of systemd can
  end the stop during the flush. No data is lost: the caches have no note, and the
  forge treats them as after any other kill.
- A killed container loses them, because its volume gets a new mount. On a kernel
  older than 6.8 and on macOS, each hard stop costs the caches. On macOS, a clean
  stop does also.
- The old cache is in `replaced/<name>` until the new one is ready. Then the
  forge deletes it. There is one exception: a cache that a release up to v0.5.0
  made goes to `damaged/`, as above.
- v0.5.0 does not know the file `.tandem-cache` and does not change it. If you go
  back to v0.5.0, delete this file in each `repos/<name>` before you start this
  version again. Without that, the forge can delete the only copy of an object
  that v0.5.0 did not store.

One server uses a data directory at a time, in each mode. It holds a lock on
`.tandem-host/.tandem-lock` until its process ends. A second server does not start
and names the directory.

The cache can be on a `tmpfs` if the memory is sufficient: each boot is then a
cold start. First make sure that no cache of a release up to v0.5.0 is necessary.
Do not put a filesystem bucket on a `tmpfs`, because it is the only copy.

With `--single-repo`, the directory is also a jj workspace. The server syncs its
files as jj does, and does not build it again.

## Backups

Replicate or version the bucket. A consistent recovery point requires the head
index, checkpoint manifest, all files that it names (segments, runs, and commit
index), newer WAL entries, and workspace shard metadata/bundles together. Because WAL writes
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

A running standby does this alone; go on at step 4.

1. Preserve logs and confirm the exact bucket, prefix, and S3 credentials.
2. The lease keeps the old server out. Stop it only if it is older than the lease,
   v0.5.0 or before.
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
- A manifest naming a missing/corrupt run, index file, or segment, or a workspace
  pointer naming a missing shard bundle, cannot be safely replayed.
- A segment can be intact and hold the bytes of another object, which an older
  release packed from a damaged disk. The server logs `a segment has other bytes
  for this object, so it counts as lost`, with the segment and the ID, and
  requests for that object fail.
- A local repo ahead of an empty bucket is not a supported backfill path.

A damaged file in the local materialization is not bucket damage. A publish that
needs the object fails, and the error names the object, the file, and the repair:
delete that file, and the server takes the object from the bucket again.

Restore a mutually consistent set of the index, the manifest, the files that it
names, and the WAL into a new prefix, then run lost-disk recovery against it. Keep original
evidence until byte-level verification and upstream Git comparison pass.

## Routine upgrades and shutdown

There is no way back to v0.5.0 after the first compaction of a repository:
v0.5.0 refuses to open it, and changes nothing. There is also no way back for a
repository that has trees with old file
modes (`100664`), such as an import of old Git history: this version stores
their original bytes, and v0.5.0 cannot read them. The first publish after the
upgrade also writes the originals of the trees that v0.5.0 stored.

Before upgrading, test cold recovery on a copy of the existing bucket with the
candidate binary; a warm-cache start does not verify compatibility. Drain or
pause workspace daemons, stop gracefully (`tandem down` or service manager), or
[update the standby first](#run-a-standby),
retain the prior binary and config for rollback, and watch startup replay
before resuming writers.

Use the repo-local `distributed-smoke` skill for cross-machine recovery drills
and the `release` skill for releases.
