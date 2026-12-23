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

Tandem runs as one active Rust forge host per bucket prefix. Host disk is
disposable; a replacement fences the previous host and rebuilds from the bucket.

## Where state lives

| State | Authority | Notes |
| --- | --- | --- |
| Repositories & history | S3-compatible bucket | Catalog, commits, workspace saves, checkpoints, and CI checks |
| Local working files | Workspace disk | Owned by one active agent writer; saved snapshots are recoverable |
| Client object cache | Disposable client disk | Shared by all workspaces of one OS user; see [client object cache](docs/operations.md#client-object-cache) |
| Host cache | Disposable local disk | Per-repository cache plus bounded NVMe LRU object cache |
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

An operation that the server makes itself, such as a land, publishes only the
objects it collected; a failed one leaves nothing behind. Client uploads wait in
a separate buffer for their publish.

On a cold start with an empty disk, the forge installs the latest checkpoint
and replays only newer entries (or full history without a checkpoint).
[Automatic maintenance](docs/operations.md#storage-administration) runs hourly
by default. Like a manual `td repo compact --gc`, it packs reachable data into
fresh segments and makes the checkpoint manifest durable before sweeping
unreferenced entries.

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

- Single active host per bucket prefix; no automatic failover or active-active mode.
- External TLS termination (e.g. `tailscale serve` or reverse proxy).
- Only Tandem GC may reclaim bucket space. External bucket expiration and
  lifecycle rules can remove live objects.
- Conflicts are surfaced for resolution rather than silently auto-merged.
