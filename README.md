# Tandem

Tandem is a self-hosted, Jujutsu-backed version control forge for agent swarms.
Each agent keeps real local files, builds, and tests in its own workspace;
published changes become visible to every other workspace through shared history.

The `td` and `tandem` binaries share one CLI implementation. They embed
[Jujutsu](https://jj-vcs.github.io/jj/latest/), backed by a
Tailscale-authenticated forge server and S3-compatible object storage. Ordinary
jj commands remain ordinary jj commands.

## Quick start

Build both `tandem` and `td` (GNU/Linux `x86_64` / `ARM64` or Apple Silicon macOS):

```bash
cargo build --locked --release -p jj-tandem --bins
```

Start the forge on your tailnet host (see [the self-hosting guide](docs/self-hosting.md)
for S3 setup, systemd, and Tailscale grants; pass `--auth none` only on an
isolated loopback network for local testing):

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

Clone a workspace for Agent A, keep its daemon running, and edit from another terminal:

```bash
td clone https://forge.tailnet.ts.net/my-project my-project --workspace agent-a
cd my-project
td daemon .
```

```bash
printf 'hello from agent-a\n' > hello.txt
td diff && td describe -m 'Add a greeting' && td log
td bookmark create agent-a/greeting -r @
```

On a second tailnet peer, clone directly—Tailscale peer identity and
capability grants authenticate and scope access automatically:

```bash
td clone https://forge.tailnet.ts.net/my-project my-project --workspace agent-b
cd my-project
td file show --ignore-working-copy -r 'agent-a@' hello.txt
td daemon .
```

Run `tandem --help` for the current command reference.

## Capabilities

- **Sparse workspaces:** `td clone --sparse <path>` materializes selected paths while history and queries cover the full revision.
- **Ephemeral CI checkouts:** `td checkout` writes a revision with no `.jj`, workspace metadata, or head writes on zero-write CI nodes.
- **Server-side queries:** `td search` queries the full revision through `/api/log`, `/api/diff`, `/api/tree`, and the search endpoint.
- **Sharded workspaces and landing:** private workspace state is sharded across `workspaces/*.json` and immutable `shards/<commit_hex>` entries to avoid global head contention; `td land` merges onto a target bookmark with conflict checks.
- **Change-ID CI checks:** `td checks` records and lists results keyed by jj Change ID so checks survive rewrites. `tag:ci` peers or `statusWrite` grants report checks without publish access.
- **Git import and export:** `td repo import` loads local Git repos or bundles; `td repo export` writes bookmarks or revisions back to Git.
- **GitHub push mirroring:** `td github setup` connects a private GitHub App in one click; `td repo import github:<owner>/<repo> --mirror` imports and mirrors repositories, and `td repo mirror` manages one-way Tandem → GitHub pushes.
- **OpenAPI and TypeScript SDK:** `/api/openapi.json` serves the OpenAPI 3.1 schema, paired with the TypeScript client in [packages/sdk-ts](packages/sdk-ts/README.md).
- **Compacted object storage:** zstd-compressed WAL frames and immutable CAS segments pair with a bounded local NVMe LRU cache and checkpointed cold recovery via `td repo compact --gc`.

## Architecture

```mermaid
flowchart TB
    A["Agent A · Tailscale peer<br/>Local jj workspace · files, builds, tests"] --> T["Tailscale / HTTPS"]
    B["Agent B · Tailscale peer<br/>Local jj workspace · files, builds, tests"] --> T
    T --> H["Self-hosted Rust Tandem forge<br/>Tailscale WhoIs + capability auth · repo catalog"]
    H --- C["Local disk<br/>Disposable jj caches · bounded NVMe object cache"]
    H --> S["S3-compatible storage<br/>Repo catalog · WAL + head index · segments and checkpoints"]
```

The daemon prepares snapshots through jj and publishes each graph in one
combined mutation request. The forge validates capability scope and persists the
WAL and head index before acknowledging; warm hosts reuse cached history, while
an empty cache installs the latest checkpoint and replays only the trailing WAL
delta.

Concurrent history survives. Stacked rewrites can produce divergent jj
versions to inspect and resolve with jj. The daemon marks a workspace stale when
its checked-out commit moves elsewhere and leaves its files alone until you run
`td workspace update-stale`.

See [ARCHITECTURE.md](ARCHITECTURE.md) for state ownership and boundaries,
[docs/self-hosting.md](docs/self-hosting.md) for host setup and Tailscale ACLs,
[docs/operations.md](docs/operations.md) for monitoring, backups, and upgrades,
and [docs/images/README.md](docs/images/README.md) for reusable agent images.

## Development

```bash
python3 scripts/check_docs.py
cargo test --workspace
```

Read [AGENTS.md](AGENTS.md) before changing the repository. License: MIT.
