# Tandem

Tandem is headless, self-hosted version control software — minimal and
Tailscale-native. Share isolated workspaces across machines and coding agents
over Tailscale, backed by S3-compatible object storage with optional one-way
GitHub mirroring. Powered under the hood by
[Jujutsu](https://jj-vcs.github.io/jj/latest/) for conflict-tolerant concurrent
history with `td` CLI ergonomics.

## Set up with your agent

Copy this prompt into your coding agent:

```text
Set up Tandem from https://github.com/laulauland/tandem (or this checkout).
First ask whether I am connecting to an existing forge or self-hosting a new
one, and whether I want GitHub mirroring. Read README.md and
docs/self-hosting.md, build and install `tandem` and `td`, and run
`td github setup` if mirroring is wanted. Verify with `td whoami` and a test
clone, then report status. Never ask me to paste S3, Tailscale, or GitHub
secrets into chat.
```

## Quick start

On a Tailscale host, configure [S3 and Tailscale grants](docs/self-hosting.md)
and supply the bucket credentials in your environment. For a foreground forge,
build both commands and replace the example bucket with your own.

```bash
cargo build --locked --release -p jj-tandem --bins
export PATH="$PWD/target/release:$PATH"
td serve --auth tailscale --listen 127.0.0.1:13013 \
  --repo "$HOME/.cache/tandem" --bucket s3://your-bucket/tandem
```

In another shell, follow the [host guide](docs/self-hosting.md#enable-https)
to expose the listener through Tailscale Serve. On a client with `td` installed,
replace the example hostname with your forge URL and create a repository.

```bash
td whoami --server https://forge.tailnet.ts.net
td repo create --server https://forge.tailnet.ts.net my-project
```

For an existing GitHub repository, follow the [mirror setup](docs/self-hosting.md#mirror-repositories-to-github)
instead of creating an empty repository.

Clone `agent-a`, keep its daemon running, and edit from another shell:

```bash
td clone https://forge.tailnet.ts.net/my-project my-project --workspace agent-a
cd my-project && td daemon .
# In another shell, from the parent directory:
cd my-project
printf 'hello from agent-a\n' > hello.txt
td diff && td describe -m 'Add a greeting' && td log
```

From a second tailnet peer, read Agent A's work and land it onto `main`:

```bash
td clone https://forge.tailnet.ts.net/my-project my-project --workspace agent-b
cd my-project && td file show --ignore-working-copy -r 'agent-a@' hello.txt
td land workspace:agent-a --into main --server https://forge.tailnet.ts.net/my-project
```

Run `tandem --help` for the full command reference.

## Capabilities

- **Sparse workspaces:** `td clone --sparse <path>` fetches selected paths while history and queries cover the full revision.
- **Ephemeral CI checkouts:** `td checkout` writes a clean snapshot with no workspace metadata or write access required.
- **Server-side queries:** `td search` runs log, diff, tree, and full-revision search queries on the forge.
- **Isolated workspaces and landing:** agents save privately without contention; `td land` merges onto a target bookmark with conflict checks.
- **Durable CI checks:** `td checks` tracks status across commit rewrites; `tag:ci` peers or `statusWrite` grants report without publish access.
- **Git import and export:** `td repo import` loads local Git repos, bundles, or GitHub repos; `td repo export` writes revisions back to Git.
- **One-way GitHub mirroring:** `td github setup` connects a private GitHub App in one click for Tandem → GitHub pushes via `td repo mirror`.
- **OpenAPI and TypeScript SDK:** `/api/openapi.json` pairs with [packages/sdk-ts](packages/sdk-ts/README.md).
- **Object storage:** [automatic compaction and garbage collection](docs/operations.md#storage-administration) run in the background while publishes go on. Checkpoints shorten cold recovery.

## Architecture

```mermaid
flowchart LR
    A["Agents & CI<br/>Local workspaces"] --> T["Tailscale / HTTPS"]
    T --> H["Tandem Forge<br/>Auth · catalog · queries · checks"]
    H --- C["Local NVMe Cache<br/>Disposable"]
    H --> S["S3 / R2 Bucket<br/>Durable history"]
    H -.-> G["GitHub (optional)<br/>One-way mirror"]
```

Agents edit local files while the daemon syncs snapshots to the forge, which
authenticates Tailscale identity and persists every change to the bucket
before acknowledging it. Host disk is disposable, and concurrent edits stay
visible instead of overwriting each other.

See [ARCHITECTURE.md](ARCHITECTURE.md), [docs/self-hosting.md](docs/self-hosting.md),
[docs/operations.md](docs/operations.md), and [docs/images/README.md](docs/images/README.md).

## Development

```bash
python3 scripts/check_docs.py
cargo test --workspace
```

Read [AGENTS.md](AGENTS.md) before changing the repository. License: MIT.
