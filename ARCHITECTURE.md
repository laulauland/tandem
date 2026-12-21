# Architecture

Canonical overview of Tandem's architecture. See the
[self-hosting guide](docs/self-hosting.md) for setup and
[docs/operations.md](docs/operations.md) for deployment and recovery.

## Deployment shape

```mermaid
flowchart LR
    A["Agent A · Tailscale peer<br/>Local jj workspace"] --> T["Tailscale / HTTPS"]
    B["Agent B · Tailscale peer<br/>Local jj workspace"] --> T
    T --> H["Self-hosted Rust forge<br/>Tailscale identity · capability auth · catalog · queries · checks · repo API"]
    H --- C["Host disk<br/>Disposable per-repository jj caches · bounded NVMe object cache"]
    H --> S["S3-compatible bucket<br/>Catalog · objects · WAL · head index · segments · checkpoints"]
    K["Protected configuration<br/>Bucket credentials · systemd unit"] -.-> H
```

Tandem runs as a self-hosted Rust forge on a tailnet host backed by an
S3-compatible bucket. One active host serves a catalog; host disk is disposable,
and replacement fences the previous host before recovering from the bucket.

## State and authority

| State | Authority | Other copies |
| --- | --- | --- |
| Repository catalog | Bucket `_forge/catalog.json` | Host memory is disposable |
| Published history & checkpoints | Bucket WAL, compacted zstd segments, and checkpoint manifest/checkpoints committed by the head index | Server repo and NVMe cache are disposable |
| Live operation heads | Server's jj op-heads store | Bucket `index/heads.json` is the durable commit point |
| Workspace files | Workspace local disk and active writer | Published snapshots are recoverable history |
| Sharded workspace state | Bucket `workspaces/<name>.json` and immutable `shards/<commit_hex>` entries | Private saves avoid global `index/heads.json`; local metadata sidecar is a cache |
| CI checks | Bucket `checks/<change_id_hex>.json` updated by CAS | Check events are wake-ups only |
| Git interop | Server-side colocated Git repo and configured remote | External Git remote is optional |

This split keeps the server disk disposable and prevents Tandem metadata from
becoming a second jj head authority.

## Core components

### Local jj client and workspace daemon

Tandem registers remote backend, operation, and operation-head stores in stock
jj with a real local working copy and content-addressed read cache. Tandem-owned
commands handle `td clone --sparse`, zero-write `td checkout`, remote
`td search`, workspace daemons, event streams, and local server lifecycle; all
other commands run through embedded jj (`tandem --help` lists current commands).

Snapshots submit graph, view, operation, and head proposal together; only
acknowledged graphs enter the client cache. On CAS contention, the op-heads
adapter refreshes the version and retries the same operation, preserving
concurrent heads for jj to converge instead of last-writer-wins. The workspace
daemon debounces filesystem events into snapshots, holds a cooperating writer
lease (coordination, not authorization), coalesces head wake-ups, and may mark a
workspace stale without moving files under an active writer.

### Multi-repo forge server

The forge tracks repositories in `_forge/catalog.json` via CAS and opens
per-repository engines on demand up to a configurable resident cap, with idle
eviction and bounded concurrency so slow repositories leave capacity for others.
Each engine embeds jj-lib over a colocated jj/Git repo and exposes HTTP APIs
(`/api/whoami`, `/api/repos`, `/repos/{name}/api/...`), writer leases, SSE
wake-ups, and `/api/openapi.json` (mirrored in `packages/sdk-ts`).

Server-evaluated queries (tree listing, log, diff, search, batched prefetches)
serve sparse, ephemeral, and read-only clients; searches cover the full
revision. Workspace intents (`snapshot`, `new`, `describe`, `squash`, `rebase`)
write immutable `shards/<commit_hex>` bundles before CAS-updating
`workspaces/<name>.json`, avoiding global `index/heads.json` contention.
Repository-level operations (`td land`, bookmark updates) merge onto a target
bookmark, check conflicts and scope, and publish through the durable index path.

CI checks persist at `checks/<change_id_hex>.json` keyed by jj Change ID so
check history survives commit-ID rewrites (`td checks`). Head reads never
reconcile or publish; reconciliation runs only after the durable bucket commit.
Git credentials and remotes stay on the server; agents do not push with Git.

### Compacted object storage

The bucket (local directory in dev, S3-compatible store in production) holds
immutable publish records, zstd CAS segments (`segments/<id>.seg`), the head
index (`index/heads.json`), and a checkpoint manifest naming the active zstd
checkpoint (`checkpoints/<id>.chk`) and live segments. A bounded local NVMe LRU
cache accelerates segment reads without holding authority.

Cold recovery installs the active checkpoint and replays only post-checkpoint
WAL entries (falling back to full WAL ancestry when no checkpoint exists).
Content-addressed records make replay idempotent. Compaction packs reachable
objects and writes a new checkpoint before optional mark-before-sweep GC
removes entries unreferenced by durable roots (heads, workspace shards,
bookmarks, and manifests).

## Security model

Under `--auth tailscale` (default), peers authenticate via Tailscale identity
and authorize through `tandem.dev/cap/forge` grants or zero-config tag defaults:

- **`admin`:** Full forge control (create, import, delete) and unrestricted publishing.
- **`workspace`:** Add commits, move its assigned workspace (`$node` expands to
  the Tailscale node name), and update bookmarks in its own namespace.
- **`readonly`:** Read repos, objects, queries, prefetches, storage stats, and
  SSE events; mutations return HTTP 403.
- **`statusWrite` / `tag:ci`:** Report CI checks without publish authority.
  Zero-config `tag:ci` peers resolve as `readonly` with `statusWrite: true` for
  `td checkout` and `td checks report`.

Unmatched requests fail closed (HTTP 401/403). `--auth none` is for isolated
local development only and optionally accepts `X-Tandem-As` (`admin`,
`readonly`, `workspace:<name>`). Transport encryption comes from Tailscale
WireGuard or `tailscale serve` HTTPS.

## Current limits

- Single active host per catalog; no automatic failover or active-active mode.
- External TLS termination (e.g. `tailscale serve` or reverse proxy).
- Reclaim bucket space only with `td repo compact --gc`; do not apply external
  bucket lifecycle or expiration rules.
- Conflicts and divergence are resolved via ordinary jj commands, not auto-merged.
