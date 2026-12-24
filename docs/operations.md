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
stay resident up to a fixed cap (`tandem_resident_engines_limit`); idle engines go first.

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
3. [Check the exact bytes](#check-the-exact-bytes) of a known repository before you
   route traffic.

Two servers with different bucket settings, such as another prefix, do not see the
lease of each other. A server of v0.5.0 or older has no lease: stop it before you
start a newer one on its bucket.

Before admitting clients, test access to the dedicated S3 bucket, run the
forge with Tailscale authentication, and configure `tandem.dev/cap/forge`
grants. Keep development filesystem buckets outside the server repo.

### Check the exact bytes

A server can be ready before it opened a repository: it opens each one at the first
request. So read files that you know, from a new clone. An old workspace can give
the bytes from its own disk.

```sh
export TANDEM_CACHE_DIR=$(mktemp -d)   # not the object cache of this machine
td clone --workspace check <url>/<name> check && cd check
td file show -r <revision> <file> | sha256sum
```

`<revision>` can be a bookmark, a commit, or the last save of a workspace,
`<workspace>@`. Compare the hash with one that you noted before. At the end, run
`td workspace forget check` in the clone, and delete both directories.

## Run a standby

Start a second server on another machine with the same bucket, its own data
directory, and the same configuration. There is no flag: the first server that
gets the lease is active, and each other one waits. Send clients only to the server
whose `/readyz` answers `200`; all others answer `503` with `Retry-After`.

| Event | Time without service |
| --- | --- |
| Clean stop (`SIGTERM`, `tandem down`) | About 1 second, after the open requests ended |
| Crash, and the service manager starts the same server again | The start of the process |
| Lost or frozen machine, or a killed process that nobody starts again | 8 to 12 seconds |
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
  or remove them, and you can delete them.

## Monitoring

| Endpoint | Meaning | Who can read it |
| --- | --- | --- |
| `GET /healthz` | The process answers. Use it for liveness. | Anybody |
| `GET /readyz` | The host is active, wrote to the bucket, and read it back recently: `200`, or `503` with `reasons`. Use it for readiness and load balancers. | Anybody |
| `GET /metrics` | Prometheus text. Its labels name repositories. | Admin on `*` |

### Set it up

1. Give Prometheus access to `/metrics` of each server. With `--auth tailscale`, a
   Prometheus server on the tailnet needs a `tandem.dev/cap/forge` grant with role
   `admin` on `*`. For a scraper without a tailnet identity, start `tandem serve`
   with a second listener, `--ops-listen 127.0.0.1:9464` (`TANDEM_OPS_LISTEN`). It
   serves only the three endpoints and has **no authentication**: everybody who can
   connect can read the repository names. Bind it to loopback or to a private
   monitoring network.
2. Scrape all servers of one bucket, active and standby, with one job. The name of
   the job must start with `tandem`. Another bucket gets a job of its own, such as
   `tandem-staging`: the alerts compare the servers of one job with each other.
3. Load the [alert rules](../deploy/prometheus/tandem.rules.yml). `severity: page`
   needs a person now. `severity: ticket` can wait for the next work day.

```yaml
rule_files: [tandem.rules.yml]
scrape_configs:
  - job_name: tandem
    scrape_interval: 15s
    static_configs:
      - targets: ["active.example.net:9464", "standby.example.net:9464"]
```

Prometheus cannot report its own loss. Ask `/readyz` through your load balancer from
another place also. Keep the logs of the servers outside of their machines: most
alerts tell you to read them.

### What to watch

| Metric | What is normal |
| --- | --- |
| `tandem_ready` | 1 on one server of each bucket, 0 on its standby. |
| `tandem_lease_epoch` | The number of the last takeover. Each takeover adds one, also a planned one. |
| `tandem_http_requests_total` | The load, and the errors by `route` and `status`. A standby answers `503` to all. |
| `tandem_http_request_duration_seconds` | The time to the response headers. The saves are `POST` to `/api/heads` and `/api/publish`. |
| `tandem_publish_queued` | It goes to 0 again and again. |
| `tandem_repositories_behind` | 0. `state="behind"` is 1 for a moment during a publish. |
| `tandem_bucket_operation_duration_seconds` | Your provider sets it. `outcome="error"` is almost 0. A lost compare-and-swap is a conflict, not an error: some are normal. |
| `tandem_uncompacted_entries` | It goes up to about 128, and then back to almost 0. |
| `tandem_lost_objects_total` | 0. |
| `tandem_disk_free_bytes` | More than 10% of `tandem_disk_bytes`. |

Two gauges look like a problem, but are none: `tandem_cache_used_bytes` stays at the
[limit of the cache](#storage-administration) on a busy host, because the oldest
entries go first, and `tandem_resident_engines` stays at its limit, because idle
repositories are closed.

### Alerts

Each alert has the same name here and in the rules. Do the first check before the
action, also when the cause seems clear.

#### TandemNotServing

- **Meaning:** No server of the bucket is ready. Nobody can save or read.
- **First check:** `reasons` in `/readyz` of each server. No answer: the process or
  its machine. `role_standby` on all of them: nobody gets the lease; the log says why.
  `role_opening`: it starts. `role_fenced`: it lost the lease and starts again. A
  reason that starts with `bucket_`: the bucket.
- **Action:** Start a server that does not run. If the bucket does not answer, or
  answers slower than 3 seconds, repair it: the server then goes on by itself, and a
  restart does not help. If the disk of a directory bucket is away, mount it again.

#### TandemTwoActiveServers

- **Meaning:** Two servers of one job do not share one lease. Their bucket settings
  differ, or one job has servers of two buckets.
- **First check:** `td server status --control-socket <socket>` on each host: the
  `Bucket` line must be the same.
- **Action:** If the buckets differ, stop the server with the wrong one, and keep that
  bucket until you know which saves it has. If two jobs are mixed, correct the scrape
  configuration.

#### TandemServerDown

- **Meaning:** One server does not answer the scrape. If another one is ready, clients
  see nothing, but there is no second server for the next fault.
- **First check:** The service manager and the log of that host. Then the network
  between Prometheus and the host.
- **Action:** Start it again, or [replace the host](#production-shape-and-host-replacement).

#### TandemLeaseUnstable

- **Meaning:** The active server renews its lease too late, or the lease goes from
  server to server. Each takeover is an interruption of some seconds.
- **First check:** The log has one line with a `cause` for each change of the role.
  Compare with `tandem_bucket_operation_duration_seconds` for
  `operation="compare_and_put"`.
- **Action:** For a slow bucket, see [TandemBucketUnhealthy](#tandembucketunhealthy).
  For a host that stops for seconds, look for a full memory, a full CPU, or a machine
  that is suspended. For a process that restarts, its log has the error.

#### TandemRequestsFail

- **Meaning:** More than 1% of the requests get a `5xx`. Clients try a `503` again by
  themselves. A `500` is an error that a person must look at.
- **First check:** `tandem_http_requests_total` by `route` and `status`, then the
  log for `forge request failed`: it has the error.
- **Action:** Other alerts at the same time name the cause; start there. If only one
  repository fails, look for [bucket damage](#respond-to-suspected-bucket-damage).

#### TandemPublishSlow

- **Meaning:** One of 20 saves takes more than 5 seconds.
- **First check:** `tandem_publish_phase_seconds` by `phase`.
- **Action:** Find the phase in [Slow or refused publishes](#slow-or-refused-publishes).

#### TandemOverloaded

- **Meaning:** The server refuses work with `503`, because a queue, the memory, or the
  places for downloads are full. Clients come back later, so all of them are slow.
- **First check:** `tandem_publish_rejected_total` by `repository` and `reason`,
  `tandem_object_streams_rejected_total`, `tandem_history_streams_rejected_total`, and
  `tandem_staged_bytes`.
- **Action:** `reason="peer_full"` is one identity: the log line `publishes are
  refused` names it; stop or slow it. `reason="queue_full"` is one repository, and
  `reason="host_full"` is all of them: see
  [Slow or refused publishes](#slow-or-refused-publishes). For streams, see if many
  machines clone at the same time; a high `tandem_object_stream_hold_seconds` means
  slow readers or slow reads. If the load is normal, use a larger host.

#### TandemRepositoryReadOnly

- **Meaning:** One repository takes no saves. The others stay in service.
- **First check:** The log names the repository and the cause. Then see which metric
  it is: `tandem_repositories_behind`, `tandem_publish_lane_closed`, or
  `tandem_publish_group_age_seconds`.
- **Action:** `state="blocked"`: this host cannot apply the index of the bucket. It
  tries again every 15 seconds; repair the cause that the log gives. `the bucket has
  lost its index` or a damaged object is
  [bucket damage](#respond-to-suspected-bucket-damage). `state="poisoned"` or a closed
  lane is a panic: keep the log, and restart the server. A group that is older than 30
  seconds hangs in one step: the log line `a step of a publish group is slow` names it.

#### TandemBucketUnhealthy

- **Meaning:** More than 1% of the calls of one kind fail, or the small conditional
  writes take more than 1 second. At 3 seconds the server loses its lease.
- **First check:** The log has the error of the bucket. Compare it with the status
  page of the provider.
- **Action:** `403`: the credentials or their rights. `429` or `503`: the
  limits of the provider. Timeouts: the network. For a directory bucket: a full disk or
  wrong permissions. The server goes on by itself.

#### TandemCompactionBehind

- **Meaning:** Compactions fail, are too slow, or cannot delete garbage. Nothing is
  lost and saves go on, but a cold start reads all entries that are not compacted,
  and the bucket grows.
- **First check:** The log names the repository and the error. If it has no error, see
  `tandem_compaction_duration_seconds`, and look if automatic compaction is off
  (`TANDEM_COMPACT_INTERVAL_SECS=0`).
- **Action:** Repair the cause, then run `td repo compact --server <url>` for the
  repository. If it names a missing or damaged object, see
  [bucket damage](#respond-to-suspected-bucket-damage).

#### TandemObjectLost

- **Meaning:** The bucket does not have an object that it must have, or its bytes are
  wrong. The server counts it when it needs the object. The alert ends after an
  hour, also when nobody repaired anything.
- **First check:** The log has the key, and the repository or the workspace.
- **Action:** Go to [bucket damage](#respond-to-suspected-bucket-damage). Do it before
  you restart a server or delete a cache: the local disk can have the last copy.

#### TandemDamagedCache

- **Meaning:** The server could not open the cache of a repository, and built it again
  from the bucket. The old one waits for you, because it can have the only copy
  of something.
- **First check and action:** [Damaged host caches](#damaged-host-caches).

#### TandemDiskAlmostFull

- **Meaning:** The disk with the data directory has less than 10% free space. A full
  disk stops all saves. A server that never was active reports no disk: monitor
  that one with the tools of the machine.
- **First check:** The size of `repos/`, `damaged/`, and the object cache in the data
  directory, and of what other programs have on the disk.
- **Action:** Delete [damaged caches](#damaged-host-caches) that you do not need, make
  the [object cache smaller](#storage-administration), or
  [build a large repository cache again](#give-disk-space-back).

### Slow or refused publishes

The publishes of one repository wait in one queue and go to the bucket in groups:
[how a group works](../ARCHITECTURE.md#publish-lane).

| What you see | Cause |
| --- | --- |
| `tandem_publish_queued` does not get to 0 | Overload. A group takes 32 at most. At 256 new publishes get `reason="queue_full"`. |
| `reason="peer_full"` | One identity has 128 publishes in the queue of one repository. |
| `reason="host_full"` | Too many publishes wait on this host, and this repository has its share. |
| `reason="outage"` | The bucket fails. |
| `reason="closed"` | A publish had a panic. The clients get `500` until a restart. |
| `phase="plan"` or `phase="apply"` is long | A slow local disk. |
| Another phase is long, such as `phase="store"` or `phase="write"` | A slow bucket. |
| All phases are short, but `tandem_publish_wait_seconds` is long | Another step has the lock: see `tandem_repository_lock_hold_seconds` by `operation`. |
| `tandem_body_admission_wait_seconds` is long | The uploads of this host wait for memory. One repository gets two thirds of it at most. |

A `503` always has `Retry-After`. A client can repeat the same publish: if it
already arrived, it changes no head. The exception is the delete of a bookmark: when the
first one worked, the repeat gets `404`, and its text says so. A body that sends nothing
for 30 seconds ends with `408`.

### How the server decides that it is ready

`/readyz` does not call the bucket. Every 15 seconds a background task writes one
small object (`_tandem/ready`) and reads the same bytes back, with a limit of 10
seconds. The host is ready if and only if the last success started less than 45
seconds ago. One failed probe therefore changes nothing. But a bucket that fails or
hangs also stops the renewal of the lease, and that takes the host out of service
after 8 seconds. The log names the error of each failed probe;
`/readyz` contains fixed words only.

`/readyz` says nothing about one repository. A repository that is
[behind the bucket](../ARCHITECTURE.md#object-storage-and-recovery) refuses its
own writes with `503`, and the others stay in service. After each successful probe the
host tries to repair them, for 10 seconds at most.

In Kubernetes, use `/readyz` for `readinessProbe` with `periodSeconds: 1` and
`failureThreshold: 1`: each second of the period makes a takeover longer. Use `/healthz` for `livenessProbe`, never `/readyz`:
a restart does not repair a bucket, and it empties the host's warm state.

### About the metrics

- `route` is a template such as `/api/files/{*path}`, without the
  `/repos/<name>` prefix. Request time ends at the response headers, so an open
  event stream does not distort it.
- Only the publish metrics have a `repository` label. The first 100
  repositories that a process opens have their own series until it stops; later
  ones share `_other`. `--single-repo` uses `single`.
- The cache metrics are about the cache of the host. The
  [client object cache](#client-object-cache) is in another process, on another
  machine, and reports only to the debug log of the client.
- A cache miss is one download of a segment. A hit is one read of a cached object,
  or of a segment, that needed no download. So `hits / (hits + misses)` is the part
  of these reads that needed no download. Evictions count objects and segments.
- `tandem_uncompacted_entries` and `tandem_uncompacted_bytes` show the open repository
  that has the most. A repository counts from its first publish after it was opened.
- `tandem_untrusted_caches_total` counts the caches that were built again
  [after a hard stop](#caches-after-a-hard-stop).
- Counters are per process. Use `rate()` or `increase()`.

### Other sources

- `td server status` on the host: the role, the bucket, and the version. A server that
  a service manager runs needs `--control-socket` with the path from its service unit.
- `td repo status --server <url>/<name>` (`GET /repos/<name>/api/storage`): the
  checkpoint, the entries that the last open replayed, and the use of the cache.
- `td server logs --json`, also with `--control-socket`: the events from now on. The
  service manager has the older ones. More detail (`--level debug`) names the
  repository of each bucket call. Do not log credentials or request bodies.

The local control socket is unauthenticated and protected by filesystem
permissions; do not proxy it over a network.

## Storage administration

Check `td repo status` before and after maintenance. Tune the object cache of the
host via `TANDEM_NVME_CACHE_MAX_BYTES` (bytes, default 2 GiB) in the service
environment with headroom for other disk users. The limit is for each repository.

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
Add `--gc` (`{"gc": true}`) to also delete the checkpoint files and WAL entries that
the new manifest replaces, after it is durable. Compaction is safe while serving, and
publishes go on. Only the first compaction of a bucket that v0.5.0 or older wrote
reads all history: do it at a time with few users.
Never delete bucket objects or apply lifecycle rules outside this protocol.

- `td repo import`: uploads a local Git bundle by default (`--server-local` for
  a Git directory on the server host), or imports a GitHub repository via
  `github:<owner>/<repo>` (add `--mirror` to enable one-way push mirroring).
- `td repo export`: downloads a Git bundle (`GET /api/export/git-bundle`) and
  unpacks bookmarks (or `--rev` into `--branch`), or saves `--bundle`.
- `td repo delete`: removes the repo from the catalog. Its data in the bucket and
  its host cache stay, and a new repository with the same name gets the old data
  back. `--purge` / `?purge=true` deletes both, also the damaged caches. In a
  directory bucket, empty directories stay.
  The data is under `repos/<directory>/`. The directory is `<name>@<id>`, and
  `<name>` for a repository that a release up to v0.5.0 created;
  `_forge/catalog.json` has it as `storage`.
- `td repo mirror status` / `td repo mirror sync`: inspects or triggers
  one-way GitHub push mirroring (admin access required to configure, sync, or
  remove a mirror).
- `td github status`: inspects whether the host-side GitHub App is configured
  and its source (`/var/lib/tandem` or `TANDEM_GITHUB_APP_*` env override).

### Give disk space back

The host cache of a repository also keeps uploads whose publish never came.
Nothing removes them automatically. To get this space back:

1. Run `td repo compact` for the repository, then stop the server.
2. Move `repos/<directory>` out of the data directory. The name is the same as in the
   bucket.
3. Start the server. It builds the cache again from the bucket at the first request.
4. [Check the exact bytes](#check-the-exact-bytes), then delete the moved directory.

Uploads without a publish are lost, and their clients must run the command again.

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

To use the old cache again, stop the forge, delete `repos/<directory>`, move the old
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
- The old cache is in `replaced/<directory>` until the new one is ready. Then the
  forge deletes it. There is one exception: a cache that a release up to v0.5.0
  made goes to `damaged/`, as above.
- v0.5.0 does not know the file `.tandem-cache` and does not change it. If you go
  back to v0.5.0, delete this file in each `repos/<directory>` before you start this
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

The bucket is all that you must back up of the repositories. A copy is good only if all
its parts are from the same time: the head index, the checkpoint manifest and the files
that it names, the newer WAL entries, the workspace metadata, and `_forge/`. A copy of a
bucket that changes during the copy is not good.

- **S3:** switch versioning on. It also helps after a delete by mistake. To go back to a
  time, copy the versions of that time to a new prefix.
- **Directory, with snapshots of the file system:** take one snapshot of the whole
  bucket. The server can run.
- **Directory, without snapshots:** stop the active server and all its standbys, copy
  the directory with `cp -a`, and start them again.

The cache directory of a host needs no backup, with one exception: before you upgrade
from v0.5.0, it can have the [only copy of an object](#damaged-host-caches).

Also keep these outside of the host, and never in the bucket or in a repository:
`/etc/tandem/host.env`, `/var/lib/tandem` (or `/etc/tandem/github-app.pem`), the service
unit, the Tailscale policy, and the S3 credentials.

### Restore, and test the backup

Do this from time to time, and before each upgrade.

1. Copy the backup to a new directory or prefix. Never start a server on the backup.
2. Start a server on another port with this copy and an empty data directory:
   `tandem serve --auth none --listen 127.0.0.1:13014 --repo <empty> --bucket <copy>`. If the
   backup is from a running server, it waits up to 12 seconds for the old lease.
3. [Check the exact bytes](#check-the-exact-bytes) of the last save that the backup must
   have. Save a file, restart the server, and read this file also.
4. For a test, stop the server and delete the copy. For a real restore, first make sure
   that no server uses the old bucket. Then change `TANDEM_BUCKET` of all servers to the
   copy, and start them.

All saves after the backup are missing. A workspace that made some of them still has its
files, but its next save fails with `the server does not have operation`. Make a new clone,
and copy the files to it.

## Recover a lost server disk

A running standby does this alone; go on at step 4.

1. Keep the logs, and note the exact bucket, prefix, and S3 credentials.
2. The lease keeps the old server out. Stop it only if it is v0.5.0 or older.
3. Start Tandem with an empty data directory and the same bucket settings.
4. Wait until `/readyz` answers `200`. Then
   [check the exact bytes](#check-the-exact-bytes) of each important repository: the first
   request to each one reads its checkpoint and the newer entries.
5. If `/var/lib/tandem` is lost too, restore it from the backup, or connect the
   [GitHub App](self-hosting.md#mirror-repositories-to-github) again.
6. Save a file in a new workspace, restart the server, and read the file. Then send the
   clients to it.

## Respond to suspected bucket damage

Stop the forge and all other writers first. Do not delete, rename, compact,
or overwrite objects while diagnosing. Snapshot or version the affected prefix and keep server logs and
the local materialization.

- A missing index (`index/heads.json`) loses the only record of the acknowledged heads.
  The server does not open that repository, and writes no index for it. The other
  repositories work. The error says `the repository in <bucket and prefix> has lost
  index/heads.json`, with [TandemObjectLost](#tandemobjectlost). Restore the **newest**
  `index/heads.json` of that prefix from an old version of the object, if the bucket keeps
  versions. Then the repository opens at the next request. If you must use a backup,
  restore the whole set, as below: the saves after the backup are lost.
  - If the local disk has all operations that the bucket has, the server writes the index
    again from that disk and opens the repository. The log line is `the bucket has lost
    the index of this repository; writing the heads of this disk`. Thus try the server
    with the most recent data directory before you use a backup.
  - v0.5.0 could stop during the creation of a repository and leave a WAL entry without an
    index. No save was acknowledged there. It opens with the data directory of that
    server. Without that directory, delete the repository with its data and create it again.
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

## Upgrades and shutdown

`SIGTERM` stops a server cleanly: use the service manager. `td down` does the same for a
server that `td up` started, or for the one at `--control-socket`.

To upgrade, keep the old binary and its configuration, [test the new binary with a copy of
the bucket](#restore-and-test-the-backup), and then
[update the standby first](#run-a-standby). Without a standby, stop the server, replace the
binary, and start it. In both cases [check the exact bytes](#check-the-exact-bytes) at the
end. Upgrade the clients at the same time: if the protocol versions differ, the client stops
with `repo compatibility mismatch`.

### From v0.5.0

v0.5.0 has no lease, so it does not wait and a new server does not see it.

1. Stop the v0.5.0 server, and make sure that no other one runs.
2. Make a [backup](#backups) of the bucket. Copy the data directory also, because it can
   have the only copy of an object. Test the new binary with a copy of the bucket.
3. Set `TANDEM_COMPACT_INTERVAL_SECS=0`. An automatic compaction can start in the first
   hour, and after it there is no way back.
4. Start the new version with the **same data directory**.
   [Check the exact bytes](#check-the-exact-bytes) of each important repository, and look
   for [TandemObjectLost](#tandemobjectlost) and
   [TandemDamagedCache](#tandemdamagedcache).
5. When you are satisfied, remove the setting, restart, and start the standby. The first
   compaction of each repository reads all its history, one time.

To go back before the first compaction, stop the new server and start v0.5.0 with the same
bucket and data directory. Read [this note](#caches-after-a-hard-stop) before you start the
new version again. After the first compaction of a repository, v0.5.0 refuses to open it.
There is also no way back for a repository that has trees with old file modes (`100664`),
such as an import of old Git history: this version stores their original bytes, and v0.5.0
cannot read them. The first publish after the upgrade also writes the originals of the
trees that v0.5.0 stored.
