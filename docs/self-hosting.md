# Self-host Tandem

Run the native Rust forge on your Tailscale node with an independently operated
S3-compatible bucket. Both `tandem` and `td` share one CLI implementation that
serves the forge API and acts as the client.

Agents keep working files, builds, and tests locally. The host's jj caches are
disposable; the catalog and published history live in the bucket. See
[ARCHITECTURE.md](../ARCHITECTURE.md#deployment-shape) and
[operations.md](operations.md).

## Use your own S3 service

Create a dedicated bucket with credentials that can read, write, and list its
prefix. Do not enable external object-expiration or lifecycle deletion; Tandem
reclaims space with mark-before-sweep GC via `td repo compact [--gc]`
(`POST /api/compact`, admin only).

The endpoint must provide read-after-write consistency and atomic conditional
creation and replacement using ETags—ignoring write preconditions can lose
concurrent history. See AWS's
[conditional-write docs](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html).

Tandem defaults to path-style requests. Keep credentials in the environment,
never in the bucket URL:

```dotenv
TANDEM_BUCKET=s3://your-bucket/tandem
AWS_ENDPOINT=https://s3.example.net
AWS_REGION=us-east-1
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

Omit `AWS_ENDPOINT` for AWS S3. For R2, use your account endpoint and region
`auto` ([R2 S3 API reference](https://developers.cloudflare.com/r2/api/s3/api/)).
For virtual-hosted requests, use
`TANDEM_BUCKET=s3://your-bucket/tandem?virtual_hosted=true`. Local HTTP
endpoints are accepted; use HTTPS over untrusted networks.

Before relying on a new provider, run the contract test on a disposable prefix
(this writes test objects):

```bash
export TANDEM_TEST_S3_BUCKET='s3://your-test-bucket/tandem-contract'
cargo test -p jj-tandem-storage --features s3 s3_backend_honours_the_bucket_contract
```

This checks create-only writes, conditional replacement, stale-version
rejection, and reads; also verify a publish and empty-cache recovery before
admitting real work.

## Configure Tailscale capability grants

Under `--auth tailscale` (default), Tandem identifies peers via the local
`tailscaled` `WhoIs` socket (`/var/run/tailscale/tailscaled.sock`, or
`tailscale serve` loopback headers) and evaluates `tandem.dev/cap/forge` grants.
Forwarded non-loopback `X-Forwarded-For` clients are always resolved via `WhoIs`
so per-repo capability grants apply:

```jsonc
{
  "grants": [
    {
      // Operators: full admin access across all repos
      "src": ["autogroup:member"], "dst": ["tag:tandem-forge"],
      "app": { "tandem.dev/cap/forge": [{ "role": "admin", "repos": ["*"] }] }
    },
    {
      // Agent sandboxes: scoped to their Tailscale node name
      "src": ["tag:agent"], "dst": ["tag:tandem-forge"],
      "app": { "tandem.dev/cap/forge": [{ "role": "workspace", "repos": ["*"], "workspace": "$node" }] }
    },
    {
      // CI runners: ephemeral checkout and check reporting, no publish
      "src": ["tag:ci"], "dst": ["tag:tandem-forge"],
      "app": { "tandem.dev/cap/forge": [{ "role": "readonly", "repos": ["*"], "statusWrite": true }] }
    }
  ]
}
```

Without an explicit grant, zero-config defaults apply: `tag:ci` → `readonly`
with `statusWrite: true`, `tag:agent` / `tag:sandbox` → `workspace` bound to the
node name, untagged members → `admin`, and unknown tags are rejected. Explicit
`statusWrite` also works on `readonly` or `workspace` grants so runners can call
`td checks report` without publish authority.

## Build and supervise the host

On Linux with Rust, Cargo, a C toolchain, `pkg-config`, OpenSSL headers,
`tailscaled`, and systemd:

```bash
deploy/self-hosted/install-host.sh
# Or manually:
cargo build --locked --release -p jj-tandem --bins
sudo install -m 0755 target/release/tandem target/release/td /usr/local/bin/
sudo useradd --system --user-group --home-dir /var/cache/tandem \
  --shell /usr/sbin/nologin tandem
sudo install -d -m 0755 /etc/tandem
sudo install -m 0600 deploy/self-hosted/host.env.example /etc/tandem/host.env
sudoedit /etc/tandem/host.env
```

`deploy/self-hosted/install-host.sh` installs `tandem` and `td` to
`${PREFIX:-/usr/local/bin}`, preserves any existing `/etc/tandem/host.env`, and
checks `tailscaled.sock` permissions. Set `TANDEM_BUCKET` and S3 credentials in
`/etc/tandem/host.env`, and let the `tandem` user read/write
`TANDEM_TAILSCALE_SOCKET` (default `/var/run/tailscale/tailscaled.sock`, or
proxy HTTPS via `tailscale serve`). Optional tuning:

- `TANDEM_NVME_CACHE_MAX_BYTES`: disposable local NVMe LRU cache cap (bytes; default 2 GiB).
- `TANDEM_COMPACT_INTERVAL_SECS`: periodic compaction and GC interval (seconds; `0` disables it).

See [operations.md](operations.md) for storage status, compaction, checkpointed
cold recovery, and replacement. Install the
[service definition](../deploy/self-hosted/tandem.service):

```bash
sudo install -m 0644 deploy/self-hosted/tandem.service \
  /etc/systemd/system/tandem.service
sudo systemctl daemon-reload
sudo systemctl enable --now tandem
curl --fail http://127.0.0.1:13013/healthz
sudo journalctl -u tandem --since today
```

`/healthz` confirms only that the HTTP listener is up, not bucket recovery.
Never run two active hosts against the same bucket prefix; replacement is a
fenced restart against the same bucket.

## Connect humans, agents, and repositories

Install `td` on each tailnet client (GNU/Linux `x86_64` / `ARM64` or Apple Silicon macOS):

```bash
td whoami --server https://forge.tailnet.ts.net
td repo create --server https://forge.tailnet.ts.net project
# Import a local Git repo (use --server-local if the path lives on the host):
td repo import --server https://forge.tailnet.ts.net /path/to/repo project
# Export bookmarks (or --rev <rev> --branch <name>) to a Git repo or --bundle:
td repo export --server https://forge.tailnet.ts.net/project ./exported-git
# Delete from the catalog, or add --purge to remove repos/<name>/ objects:
td repo delete --server https://forge.tailnet.ts.net project --purge
td clone https://forge.tailnet.ts.net/project ./project --workspace agent-a
cd project && td daemon
```

Keep the daemon running and use ordinary jj operations via `td` from another
terminal. Additional tailnet peers clone directly using Tailscale identity and
capability grants; pass `--sparse <path>` for sparse checkouts. On a `tag:ci`
runner with `statusWrite`, check out without a workspace and report checks:

```bash
td checkout https://forge.tailnet.ts.net/project ./ci --rev main --sparse services/api
td checks report --server https://forge.tailnet.ts.net/project \
  --name unit --status passed --rev main
```

## Mirror repositories to GitHub

Connect a per-instance private GitHub App with one-click setup:

```bash
td github setup --server https://forge.tailnet.ts.net
```

Open the setup URL, click **Create GitHub App**, and install the App on your
account or organization. The flow stays private on your tailnet with no public
webhook endpoint. Tandem saves `github-app.pem` and `github-app.json` under
`/var/lib/tandem` (mode `0600`, managed by systemd `StateDirectory=tandem` or
overridden via `TANDEM_STATE_DIR`); the private key and minted installation
tokens are never stored in the bucket.

Inspect or disconnect the App with:

```bash
td github status --server https://forge.tailnet.ts.net
td github disconnect --server https://forge.tailnet.ts.net
```

Import a GitHub repository and enable mirroring in one step, or configure a
mirror on an existing Tandem repository:

```bash
td repo import --server https://forge.tailnet.ts.net github:<owner>/<repo> --mirror
td repo mirror set --server https://forge.tailnet.ts.net/project my-org/project --bookmark main
td repo mirror status --server https://forge.tailnet.ts.net/project
td repo mirror sync --server https://forge.tailnet.ts.net/project
td repo mirror remove --server https://forge.tailnet.ts.net/project
```

Mirrors default to the `main` bookmark and perform one-way Tandem → GitHub
pushes (non-force by default). Removing a mirror stops mirroring and does not
delete the GitHub repository.

As an optional declarative override, you can instead create a private GitHub
App manually with **Repository permissions -> Contents: Read and write**, save
its `.pem` key at `/etc/tandem/github-app.pem` (mode `0600`, owned by
`tandem`), configure `/etc/tandem/host.env`, and restart `tandem`:

```dotenv
TANDEM_GITHUB_APP_ID=123456
TANDEM_GITHUB_APP_PRIVATE_KEY_PATH=/etc/tandem/github-app.pem
# Optional:
# TANDEM_GITHUB_APP_INSTALLATION_ID=12345678
# TANDEM_MIRROR_INTERVAL_SECS=30
```

When `TANDEM_GITHUB_APP_*` environment variables are set, they take precedence
over `/var/lib/tandem` and must be unset before using `td github setup` or
`td github disconnect`.

## Try a local S3 instance in Docker

This loopback-only example uses SeaweedFS and `--auth none` to test S3
integration without Tailscale or a cloud account. **Removing the container
deletes its history**; for durable hosting, follow the
[SeaweedFS deployment docs](https://github.com/seaweedfs/seaweedfs).

```bash
docker run -d --name tandem-local-s3 \
  -p 127.0.0.1:18333:8333 chrislusf/seaweedfs:4.42 server -s3
curl --fail --silent --show-error -X PUT http://127.0.0.1:18333/tandem-local
```

Start the host from the source root:

```bash
export TANDEM_BUCKET='s3://tandem-local/demo?endpoint=http://127.0.0.1:18333&anonymous=true'
target/release/tandem serve --auth none --listen 127.0.0.1:13013 \
  --repo /tmp/tandem-local-cache
```

In a second terminal:

```bash
target/release/tandem repo create --server http://127.0.0.1:13013 demo
target/release/tandem clone http://127.0.0.1:13013/demo /tmp/demo-a --workspace agent-a
```

To verify empty-cache recovery, record exact file bytes after an acknowledged
snapshot, stop the host, restart against a fresh cache directory with the
**same** bucket, reattach from a fresh clone, compare exact bytes, and publish
another change. When done, stop the host and run
`docker rm -f tandem-local-s3`.

Qualify your Tailscale ACLs and storage placement before production use;
backups, replacement, and incident procedures live in
[operations.md](operations.md).
