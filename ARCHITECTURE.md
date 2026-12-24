# Architecture

System overview for Tandem. See [docs/self-hosting.md](docs/self-hosting.md) for
setup and [docs/operations.md](docs/operations.md) for deployment and recovery.

## Deployment shape

```mermaid
flowchart LR
    A["Agents & CI<br/>Local workspaces"] --> T["Tailscale / HTTPS"]
    T --> H["Tandem Forge<br/>Auth · catalog · queries · checks"]
    H --- C["Disposable NVMe Cache<br/>Local host disk"]
    H --> S["S3 / R2 Bucket<br/>Repositories · history · checkpoints"]
    H -.-> G["GitHub (optional)<br/>One-way mirror"]
```

One Rust forge host is active per bucket prefix, and others can wait as standbys.
The active host holds a [lease](#one-active-server) in the bucket. Host disk is
disposable: a standby builds its state from the bucket.

## Where state lives

| State | Authority | Notes |
| --- | --- | --- |
| Repositories & history | S3-compatible bucket | Catalog, commits, workspace saves, checkpoints, and CI checks |
| Local working files | Workspace disk | Owned by one active agent writer; saved snapshots are recoverable |
| Client object cache | Disposable client disk | Shared by all workspaces of one OS user; see [client object cache](docs/operations.md#client-object-cache) |
| Host cache | Disposable local disk | Per-repository cache plus bounded NVMe LRU caches of objects and segments |
| Host secrets & GitHub App key | `/etc/tandem` and `/var/lib/tandem` | Mode `0600` on host; never stored in the bucket |
| Optional GitHub mirror | Tandem server | One-way push using host-side credentials |

## Workspaces and clients

Tandem builds on [Jujutsu](https://jj-vcs.github.io/jj/latest/) for concurrent,
conflict-tolerant commits while giving agents real local files, builds, and
tests. Clients use `td` (or `tandem`) for sparse clones, ephemeral CI
checkouts, server-side search, workspace landing, and daemon lifecycle.

The daemon debounces local file changes into snapshots and syncs them to the
forge, keeping private work isolated without overwriting concurrent edits. A
writer lease prevents cooperating daemons from snapshotting the same workspace
at once; if the checked-out commit moves elsewhere, local files stay untouched
until explicitly updated.

A clone, a CI checkout, and an update of a stale workspace walk from the root
tree and ask for the objects that the client does not hold, one tree level at a
time, in bounded batches. The server keeps no state between batches. One host
sends a fixed number of batches at a time, over all repositories, and turns more
away before it reads them; the client comes back later. A batch has a deadline
that grows with the bytes sent, so a slow reader cannot keep its place; the
client keeps what arrived and asks for the rest. If a batch transfer makes no
progress several times in a row, single-object reads continue from there.

Before jj loads new operation heads, the client asks for the operations that it
does not hold, with their views and the commits that they wrote or that are new
in their views. The server walks from the heads back to the operations that the
client names as known, and the answer goes into the client cache under the same
bounds as an object batch.
This only fills the cache: jj still loads the operations and resolves concurrent
heads itself, and it reads one by one what is missing.

The client checks files, symlinks, trees, operations, and views against their
content ids before it uses or caches them. There are two limits:

- It does not check commits. The wire form of a commit has no Git bytes to hash.
- A tree from an old Git repository can have file modes that jj normalizes, such
  as 100664, so its wire form cannot hash to its id. The server checks the Git
  tree and marks its answer. After compaction and a cold start the Git tree is
  gone, and the server relies on the segment checksum and the checkpoint catalog.

Git submodules are not supported: the server refuses a tree that has one.

## Forge server

The forge manages a multi-repository catalog and opens repositories on demand
with idle eviction and bounded concurrency so slow repos do not stall others.
It exposes HTTP APIs (`/api/whoami`, `/api/repos`, `/repos/{name}/api/...`),
server-sent wake-ups, and `/api/openapi.json` (mirrored in
[packages/sdk-ts](packages/sdk-ts/README.md)).
It also answers `/healthz`, `/readyz`, and `/metrics`; see
[Monitoring](docs/operations.md#monitoring). Metrics belong to one host, and
observe the bucket through a wrapper around the object store.

Tree, log, diff, and search queries run server-side for sparse, read-only, and
CI clients. Workspace saves stay isolated from shared bookmarks; `td land`
rebases every commit that the target bookmark lacks onto it as `jj rebase` does,
with conflict and scope checks on the result. A rebased commit names the commit
it came from as a predecessor, so landing that one again changes nothing. The ID
is only a record: the commit behind it may be gone. A workspace save over HTTP
amends the commit of the workspace. If that commit is published, the save starts
a new change on top of it, so the next land adds only what is new. A commit is
published when an operation shows it, the commit that it landed as, or anything
on top of it. CI checks survive commit rewrites, and optional GitHub mirroring
pushes configured bookmarks one way from the server.

## Object storage and recovery

The bucket stores compressed history segments, periodic checkpoints, and
trailing write-ahead entries. Changes are persisted to the bucket before being
acknowledged; the bounded local NVMe cache only accelerates reads.

A request can arrive at the bucket long after its server gave up on it, so no
write may do harm when it is late:

- An object is created once, or replaced by compare-and-swap. There is no
  unconditional write of data, and the server does not start on a bucket that
  ignores the conditions.
- Each repository has a directory that no other one ever had, also if an earlier
  repository had the same name.
- The catalog (`crates/server/src/catalog.rs`) has a revision that grows with each
  write. At the start, and after a write without a clear answer, the server writes
  a new revision before it trusts what it reads. A catalog write that is still on
  its way can then not arrive. After that the server knows the present version
  while it holds the lease, so a request does not read the catalog from the bucket.
- A forced GitHub push replaces only the value that the server saw just before.

### One active server

A server is active only while it holds the lease, the object `_forge/lease.json`
(`crates/server/src/lease.rs`). It creates and renews the object by
compare-and-swap.

- The holder renews every 3 seconds. A confirmed renewal is good for 8 seconds from
  the moment it was sent. A standby takes over when it saw no change of the object
  for 10 seconds. So the clocks of the machines do not have to agree, but their
  speeds may differ by 10% at most. The clock also counts while a machine is
  suspended.
- One guard enforces this in one place: the wrapper around the object store checks
  the time immediately before each call, and gives up a call at the deadline. The
  door of the API (`crates/server/src/gate.rs`) checks it before and after each
  request, and before each part of an answer. Handlers do not know about the lease.
- A server can stop between the check and the call, and the call then arrives late.
  This is harmless because of the rules for late writes above.
  `testing/simulation/tests/late_calls.rs` makes each bucket call of a server the
  late one.
- A server becomes active only after a write that was answered within 3 seconds, so
  there is time for the first renewal. If the write that takes the lease is slower,
  the server confirms it with a second one. If that is slow too, it gives the lease
  back.
- A server that loses the lease ends its Git commands, and starts itself again as a
  standby, with empty memory. It waits 5 seconds at most for what hangs. The new
  process waits for the bucket that had the lease, and never makes a new one.
- A server that stops gives the lease away, so a standby takes over at its next
  look, after 1 second at most. A server that starts on the data directory of the
  holder does not wait: the lock of that directory proves that the holder is dead.

One rule protects every publish: before the index names a head, the bucket holds
every object that the head reaches. Uploads, saves, imports, lands, merges, and
bookmark changes all go through the same step
(`crates/repository/src/restorable.rs`), and `publish_index` accepts only its
result.

- The step walks from the new operations to the commits that the bucket is known
  to hold, and writes the difference. Each operation gets one entry with the
  objects that the bucket does not have, so it can depend on the entries of its
  ancestors and of the other indexed heads.
- "Known to hold" means the checkpoint, or the entries of operations that the
  index names. A file on the local disk or an entry that no indexed operation
  reaches is not evidence. After opening, the first publish reads the entries
  after the checkpoint once.
- Data goes to the bucket and does not leave it. A compaction removes only
  entries whose contents are in a segment. `jj op abandon` makes operations
  invisible, but does not remove their data.
- An upload is not durable. It waits on the local disk for its publish. If an
  object of a publish cannot be found, the publish fails with HTTP 422, names
  the object, and changes no head. The same command uploads it again.
- Objects that do not fit in one entry continue in further operations with the
  same view, on top of the published one. The last one becomes the head. One
  object that does not fit in an entry is refused.
- An object is stored in a form that comes back with the same ID. For a Git
  commit or tree that jj would write differently, for example with headers or
  old file modes that jj does not keep, that is its raw bytes. An object that
  could only come back under another ID is refused, and so is a tree with a
  submodule or with the same name twice.
- One check decides if a stored record is good: it replays to its ID
  (`crates/repository/src/record.rs`). Publishes, shards, compactions and cold
  starts all use it. A record that fails it counts as absent. If the local disk
  has the object, the next publish writes it again in a new entry. A cold start
  uses a good record from any later entry or segment.
- A workspace snapshot is a commit that no operation names. Before its pointer
  is written, it and each commit below it that the bucket cannot restore yet have
  a shard in the bucket (`crates/repository/src/shards.rs`), or the snapshot
  fails with HTTP 422. A shard holds only the objects that the parents of the
  commit and the published history do not have. No code deletes a shard, except
  with its complete repository. A shard with a bad or an absent record is written
  again. A workspace whose shards are lost or damaged fails alone: the server
  logs an error, opens the repository, and compacts it without that workspace.
  A shard is not a second copy of published objects. If one of these is lost, the
  next publish or snapshot writes it again from the local disk. If the disk does
  not have it, a snapshot that needs it is refused.
- Buckets that a release up to v0.5.0 wrote stay readable, but are looser. An
  entry holds whatever was uploaded since the previous publish, so an object can
  be in the entry of an unrelated operation, or in none. Checkpoints do not say
  which objects are incomplete. Objects of indexed operations can thus
  be missing: the next publish writes those that the local disk still has. For
  the others the server logs a warning, and refuses only new commits that need
  them. A compaction goes on without them, and tries again for them each time.
- Those releases also stored trees with old file modes, and some Git commits, in
  jj's form. jj can read such a record, but it does not replay to its ID.
  "Packed" is thus not enough: a checkpoint lists these objects, and a checkpoint
  without the list is scanned once. The next publish or snapshot writes the
  originals that the local disk still has. If nobody has the original, commits
  can still use the tree. Only what cannot replay without it is refused: a
  conflicted commit that has the tree as its first side, and a commit in Git's
  form above such a commit.

A second rule protects the heads: no publish starts from local heads that are
behind the bucket (`crates/repository/src/publish.rs`). From each index write
until its result is applied here, the repository counts as behind. If a local
step fails, or the index write gives no answer, the caller gets an error although
the publish may be committed. The next publish of any kind, compaction, or a
background repair then applies the index of the bucket again, with the newest
checkpoint if another host has compacted. While that is not possible, this
repository answers reads and refuses writes with HTTP 503; other repositories are
not affected. An index that has gone back to an older version blocks writes until
the server opens the repository again: after a restart, or after it closed the
repository because nobody used it.

The first object of a new repository is an index that names only the root
operation of jj. So a bucket with objects of a repository and no index has lost
it, and is never taken for a new one (`crates/repository/src/first_index.rs`). Only
a disk that knows all operations in the bucket may write the index again when the
repository opens. In all other cases this repository does not open.

A head goes away only in favour of its child: a publish replaces the parents of
its operation, whatever the client asks. A repeated publish of an operation below
the heads changes nothing and gets the present heads.

### Publish lane

Each repository has one lane for its publishes, lands, and bookmark changes. The
callers wait in a bounded queue, and take turns. A repository can also take only a
part of the places that the host has for waiting publishes, and who waits holds no
memory for a request body. What waits becomes one group:

1. **Plan.** Each member applies to the result of the one before it. A land or a
   bookmark change therefore reads the target at its turn and does not lose a
   race inside the server. The heads that remain are merged with the merge of jj.
2. **Store.** The entries of all members go to the bucket at the same time.
3. **Write.** One compare-and-swap of the index makes the group durable: all of it
   or nothing. It advances the version by one.
4. **Apply** locally, and then answer each member.

A write without a clear answer is decided by a read of the index. If the index
did not change, the server repeats the write; if another host changed it, the
server plans the group again. Both have a limit. When one member makes a group
fail, each member is tried alone, so it gets only its own error.

After a panic the lane takes nothing until a restart. The members of the group get
an answer that says what is known: not published, published, or unknown.

`crates/repository/src/lane.rs` decides all of this without I/O, and
`crates/repository/src/group.rs` does the work.

The version in a publish does not have to be the current one. An operation
replaces only its own parents, so a publish from an older version is one more
head beside the others, and the server merges it in the same group. Only a version
that the repository never had is refused, with HTTP 412.

Workspace snapshots over HTTP do not use the lane, because they change no head.

On a cold start with an empty disk, the forge installs the latest checkpoint
and replays only newer entries (or full history without a checkpoint). It gives
all operations of the checkpoint one common jj index, so that a later operation
does not read history again that an old release may have lost.

### Compaction

A checkpoint is the manifest (`crates/repository/src/checkpoint.rs`): a list of
immutable files. The segments hold the objects, the runs
(`crates/storage/src/runs.rs`) say where each object is and which records do not
replay, and the index files are jj's commit index. A new checkpoint names the
files of the previous one again and adds what is new.

- A compaction (`crates/repository/src/compaction.rs`) takes the repository lock
  two times: to fix the heads that it covers, and to replace the manifest.
  Between them it reads only the entries, operations and commits that the
  previous checkpoint does not cover, and publishes go on.
- A record goes into a segment only if its content gives its ID: the Git object
  ID for a file, symlink, tree or commit (or the ID that jj gives it), and jj's
  hash of the decoded content for a view or operation. In the place of a damaged
  local copy, the compaction packs the copy of a WAL entry or an older segment,
  and repairs the disk. If there is no good copy, the operation is marked as
  unfinished: its entry stays, and each compaction tries again.
  A compaction fails, and changes nothing, only if a head or a commit that jj's
  index needs has no good copy at all.
- The new run takes in all older runs up to the last one that is not larger than
  what is newer than it. With n objects there are thus at most log2(n) + 1 runs,
  and an object is written into a run at most log2(n) + 1 times. Segments are not
  merged.
- A segment is full at 16 MiB of contents or 50,000 objects. A compaction keeps
  one segment and at most 4 decoded WAL entries in memory, and a small record for
  each new object.
- The manifest is replaced by compare-and-swap. If another host was first, the
  compaction fails and changes nothing that a checkpoint names. The next one
  continues from the new checkpoint. Without news, nothing is written.
- GC deletes the entries of operations that the installed checkpoint holds, and
  keeps those of its heads. An entry that no indexed operation reaches stays: its
  publish can be in progress. Files that only the previous checkpoint needed are
  named in the manifest and go at the next compaction with GC, so a host that
  still opens the previous checkpoint finds them. A failed delete does not fail the
  compaction: the garbage stays for the next one, and the answer has `sweepError`.
- A host downloads a segment as a whole, one time for all readers, and reads
  single objects from its local copy (`crates/storage/src/segment_cache.rs`).
  Nobody syncs the copy, so its hash must give the segment ID when it arrives and
  when a later process opens it, and the checksum of an object must be right at
  each read. A copy that fails is deleted and downloaded again. For each
  repository, at most 8 downloads and 8 reads of a whole file run at the same
  time, each with one segment in memory. The open indexes name at most 1,000,000
  objects (about 100 MB). The newest index stays open whatever its
  size, and a segment that the disk limit has no room for stays in memory until
  the next one like it.
- A right hash does not say that the writer of the segment packed the right
  bytes. So the first read of an object, while the index of its segment is open,
  also checks that the bytes give the object ID. If they do not, the object is as
  lost as one that no segment has. There is one limit: a checkpoint of v0.5.0 does
  not say which trees and commits it holds as jj read them, without the Git
  original. The server serves such a record if jj can decode it.
- When 128 entries or 64 MiB are not compacted, the repository asks its host for
  a compaction (`crates/repository/src/compaction_turns.rs`). The host does one
  at a time, and a timer finds the rest.
- The first compaction of a bucket that a release up to v0.5.0 wrote reads all
  history once and writes the new form. After it, v0.5.0 refuses to open the
  repository, before it changes anything.

## Security model

Under `--auth tailscale` (default), peers authenticate via Tailscale identity
and authorize through `tandem.dev/cap/forge` grants or zero-config tag defaults:

- **`admin`:** Create, import, delete, compact, mirror, and publish across repos.
- **`workspace`:** Save within its assigned workspace (`$node` expands to the
  Tailscale node name) and own bookmark namespace.
- **`readonly`:** Read repos, queries, and events; mutations return HTTP 403.
- **`statusWrite` / `tag:ci`:** Report CI checks without publish access;
  zero-config `tag:ci` peers get `readonly` plus `statusWrite: true`.

Unmatched requests fail closed (HTTP 401/403). `--auth none` is for isolated
local development only and accepts optional `X-Tandem-As` (`admin`, `readonly`,
`workspace:<name>`). Transport encryption comes from Tailscale WireGuard or
`tailscale serve` HTTPS.

## Current limits

- One active host per bucket prefix. A standby takes over, but does not share load.
- External TLS termination (e.g. `tailscale serve` or reverse proxy).
- Only Tandem GC may reclaim bucket space. External bucket expiration and
  lifecycle rules can remove live objects.
- Conflicts are surfaced for resolution rather than silently auto-merged.
