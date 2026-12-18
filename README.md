# Tandem

Tandem is a self-hosted, Jujutsu-backed version control forge for agent swarms.
Each agent keeps real local files, builds, and tests in its own workspace;
published changes become visible to every other workspace through shared history.

The `td` and `tandem` commands are the same binary. It embeds
[Jujutsu](https://jj-vcs.github.io/jj/latest/), backed by a Tailscale-authenticated
forge server and S3-compatible object storage. Ordinary jj commands remain
ordinary jj commands.

## Quick start (self-hosted + Tailscale)

Build the `tandem` binary (GNU/Linux `x86_64` / `ARM64` or Apple Silicon macOS):

```bash
cargo build --locked --release -p jj-tandem --bin tandem
```

Start the forge on your tailnet host (see [the self-hosting guide](docs/self-hosting.md)
for S3 bucket setup, systemd unit, and Tailscale ACL grants; pass `--auth none`
only on an isolated loopback network during local testing):

```bash
td serve --auth tailscale --listen 0.0.0.0:13013 \
  --repo /var/cache/tandem \
  --bucket s3://your-bucket/tandem
```

Check your peer identity and create or import a repository:

```bash
td whoami --server https://forge.tailnet.ts.net
td repo create --server https://forge.tailnet.ts.net my-project
# Or import an existing local Git repository:
td repo import --server https://forge.tailnet.ts.net /path/to/repo my-project
```

Clone a workspace for Agent A and run the workspace daemon:

```bash
td clone https://forge.tailnet.ts.net/my-project my-project --workspace agent-a
cd my-project
td daemon .
```

Keep the daemon running. In another terminal in that workspace:

```bash
printf 'hello from agent-a\n' > hello.txt
td diff
td describe -m 'Add a greeting'
td log
td bookmark create agent-a/greeting -r @
```

On a second tailnet peer (such as an agent sandbox or CI node), clone with its
workspace name—no bearer tokens or credential files required:

```bash
td clone https://forge.tailnet.ts.net/my-project my-project --workspace agent-b
cd my-project
td file show --ignore-working-copy -r 'agent-a@' hello.txt
td daemon .
```

For pre-built `tandem` usage and current command reference, run `tandem --help`.

## Forge v2 capabilities

- **Sparse workspaces:** `td clone --sparse <path>` materializes only selected
  paths while history and server-side queries still cover the full revision.
- **Ephemeral CI checkouts:** `td checkout` writes a revision without creating
  `.jj`, workspace metadata, or head writes; use it on zero-write CI nodes.
- **Server-side queries:** `td search` queries the whole revision, including
  paths outside a sparse checkout, through `/api/log`, `/api/diff`, `/api/tree`,
  and the search endpoint.
- **Server-executed workspace intents:** snapshots and edits use sharded
  per-workspace state (`workspaces/*.json` plus immutable `shards/<commit_hex>`),
  so private workspace saves avoid global `heads.json` contention. `td land`
  merges a workspace onto a target bookmark with conflict checks.
- **Change-ID CI checks:** `td checks` reports and lists results keyed by jj
  Change ID, so checks survive rewrites that change only the commit ID.
  Tailscale `tag:ci` peers, or grants with `statusWrite`, can report checks
  without publish access.
- **OpenAPI and TypeScript SDK:** the forge serves its OpenAPI 3.1 document at
  `/api/openapi.json`; [packages/sdk-ts](packages/sdk-ts/README.md) provides a
  zero-dependency TypeScript client for the forge and repository API.
- **Storage v2:** zstd-compressed WAL frames, immutable zstd CAS segments, a
  bounded local NVMe LRU cache, and O(1) cold-boot index checkpoints.
  `td repo compact [--gc]` writes a checkpoint and compacts or sweeps storage
  through a mark-before-sweep protocol.

## Architecture

```mermaid
flowchart TB
    A["Agent A · Tailscale peer<br/>Local jj workspace · files, builds, tests"] --> T["Tailscale / HTTPS"]
    B["Agent B · Tailscale peer<br/>Local jj workspace · files, builds, tests"] --> T
    T --> H["Self-hosted Rust Tandem forge<br/>Tailscale WhoIs + capability auth · repo catalog"]
    H --- C["Local disk<br/>Disposable jj caches · bounded NVMe object cache"]
    H --> S["S3-compatible storage<br/>Repo catalog · WAL + durable head index · Storage v2 segments and checkpoints"]
```

The daemon prepares snapshots through jj and publishes each graph in one
combined mutation request. The forge validates capability scope and persists the
WAL and head index before acknowledging. Forge v2 also evaluates workspace,
query, check, and landing intents on the server. Warm repositories reuse cached
history; an empty host cache installs the latest Storage v2 checkpoint and
replays only the post-checkpoint WAL delta.

Concurrent history survives. Stacked rewrites can produce divergent jj
versions, which you inspect and resolve with jj. The daemon marks a workspace
stale when its checked-out commit moves elsewhere and leaves its files alone;
you choose when to run `td workspace update-stale`.

The complete state ownership and publish boundaries are in
[ARCHITECTURE.md](ARCHITECTURE.md) and [the reliability contract](docs/reliability.md).

## Host it yourself

Run the native forge host on your own tailnet node with an independently durable
S3-compatible bucket and Tailscale daemon (`tailscaled`). Run one active host,
and keep bucket configuration outside its disposable cache.

The [self-hosting guide](docs/self-hosting.md) includes:

- A source build and supervised systemd service.
- Tailscale `WhoIs` and `tandem.dev/cap/forge` capability grant examples.
- Configuration for your own S3 endpoint and bucket.
- A local Docker SeaweedFS example (`--auth none`) for trying the setup.

[Operations](docs/operations.md) covers deployment, monitoring, backups, and
replacement. [Agent image instructions](docs/images/README.md) cover reusable
client workspaces.

## Development

```bash
python3 scripts/check_docs.py
cargo test --workspace
```

Read [AGENTS.md](AGENTS.md) before changing the repository. Test and benchmark
procedures are in [docs/testing.md](docs/testing.md).

License: MIT.
