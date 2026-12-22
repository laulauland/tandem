# Self-host Tandem

Run the native Rust forge on your Tailscale node with an independently operated
S3-compatible bucket. Both `tandem` and `td` share one CLI implementation that
serves the forge API and acts as the client.

Agents keep working files, builds, and tests locally. The host's local cache is
disposable; the catalog and published history live in the bucket. See
[ARCHITECTURE.md](../ARCHITECTURE.md#deployment-shape) and
[operations.md](operations.md).

## Use your own S3 service

Create a dedicated bucket with read, write, and list permissions on its prefix.
Tandem reclaims space safely with mark-before-sweep GC — automatically on a
schedule when `TANDEM_COMPACT_INTERVAL_SECS` is set (`3600` in
[deploy/self-hosted/host.env.example](../deploy/self-hosted/host.env.example)),
or on demand via `td repo compact --gc`. Do not enable external bucket
lifecycle or object-expiration rules.

Your provider must support read-after-write consistency and atomic conditional
writes (`If-None-Match` and `If-Match` ETags — see AWS's
[conditional-write docs](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html));
ignoring write preconditions can lose concurrent history.

Keep credentials in `/etc/tandem/host.env`, never in the bucket URL:

```dotenv tab="AWS S3"
TANDEM_BUCKET=s3://your-bucket/tandem
AWS_REGION=us-east-1
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

```dotenv tab="Cloudflare R2"
TANDEM_BUCKET=s3://your-bucket/tandem
AWS_ENDPOINT=https://YOUR_ACCOUNT_ID.r2.cloudflarestorage.com
AWS_REGION=auto
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

```dotenv tab="Tigris"
TANDEM_BUCKET=s3://your-bucket/tandem
AWS_ENDPOINT=https://t3.storage.dev
AWS_REGION=auto
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

```dotenv tab="Backblaze B2"
TANDEM_BUCKET=s3://your-bucket/tandem
AWS_ENDPOINT=https://s3.us-west-004.backblazeb2.com
AWS_REGION=us-west-004
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

```dotenv tab="S3-compat"
TANDEM_BUCKET=s3://your-bucket/tandem
# Add ?virtual_hosted=true if your provider requires virtual-hosted-style URLs
AWS_ENDPOINT=https://s3.example.net
AWS_REGION=us-east-1
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

Tandem defaults to path-style requests; append `?virtual_hosted=true` to
`TANDEM_BUCKET` for virtual-hosted providers (such as DigitalOcean Spaces or
Hetzner Object Storage). Local HTTP endpoints are accepted for development; use
HTTPS over untrusted networks.

Before relying on a new S3-compatible provider, run the contract test against a
disposable prefix (this writes test objects):

```bash
export TANDEM_TEST_S3_BUCKET='s3://your-test-bucket/tandem-contract'
cargo test -p jj-tandem-storage --features s3 s3_backend_honours_the_bucket_contract
```

This checks create-only writes, conditional replacement, stale-version
rejection, and reads. Also verify a publish and empty-cache recovery before
admitting real work.

## Configure Tailscale capability grants

Under `--auth tailscale` (default), Tandem identifies peers via the local
`tailscaled` `WhoIs` socket (`/var/run/tailscale/tailscaled.sock`, or
`tailscale serve` loopback headers) and evaluates `tandem.dev/cap/forge` grants:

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

## Install and supervise the host

Install `tandem` and `td` into `/usr/local/bin` (the installer downloads a
prebuilt binary unprivileged and uses `sudo` only when copying into
`/usr/local/bin`; pass `--from-source` to build latest `main` with Cargo, or
omit `--system` to install into `~/.local/bin` with no `sudo`):

```bash
curl -fsSL https://tandem.land/install.sh | sh -s -- --system
```

Or build from a local checkout (builds as your user, elevating only for the
binary copy into `/usr/local/bin`):

```bash
deploy/self-hosted/install-host.sh
```

Create the dedicated service user and `/etc/tandem/host.env`:

```bash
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

Install `td` on each tailnet client (GNU/Linux `x86_64`/`ARM64` or Apple Silicon
macOS — installs to `~/.local/bin` with no `sudo`):

```bash
curl -fsSL https://tandem.land/install.sh | sh
```

Then verify identity and connect a workspace:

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

Keep the daemon running and use normal `td` commands (`td diff`, `td describe`,
`td log`, `td land`) from another terminal. Additional tailnet peers clone directly using Tailscale identity and
capability grants; pass `--sparse <path>` for sparse checkouts. On a `tag:ci`
runner with `statusWrite`, check out without a workspace and report checks:

```bash
td checkout https://forge.tailnet.ts.net/project ./ci --rev main --sparse services/api
td checks report --server https://forge.tailnet.ts.net/project \
  --name unit --status passed --rev main
```

See [ci.md](ci.md) for sparse monorepo checkouts, Tailscale `tag:ci` runner
integration, and event-driven CI pipelines.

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

## Host on exe.dev

This walkthrough brings up a dedicated Tandem forge on an
[exe.dev](https://exe.dev) Linux VM with Tailscale HTTPS, S3/R2 storage,
systemd supervision, and 1-click GitHub App setup.

### 1. Provision a VM

Create a new VM from your workstation and sign in:

```bash
ssh exe.dev new
# Note the assigned host name (for example tandem-forge.exe.xyz), then sign in:
ssh <vm>.exe.xyz
```

### 2. Install `tandem` and `td`

Install both binaries into `/usr/local/bin` (downloads or builds unprivileged
and prompts for `sudo` only when copying into `/usr/local/bin`; add
`--from-source` if you want to build latest `main` directly with Cargo):

```bash
curl -fsSL https://tandem.land/install.sh | sh -s -- --system
```

Fetch the systemd unit and example environment file (or use a local checkout):

```bash
curl -fsSLO https://raw.githubusercontent.com/laulauland/tandem/main/deploy/self-hosted/tandem.service
curl -fsSLO https://raw.githubusercontent.com/laulauland/tandem/main/deploy/self-hosted/host.env.example
```

### 3. Join Tailscale and enable HTTPS

Install Tailscale, join your tailnet interactively (never paste Tailscale auth
keys in chat or commit them), and expose the local forge listener over HTTPS:

```bash
curl -fsSL https://tailscale.com/install.sh | sh
sudo tailscale up --advertise-tags=tag:tandem-forge
sudo tailscale serve --bg http://127.0.0.1:13013
```

`tailscale serve` terminates TLS on your tailnet hostname (for example
`https://forge.tailnet.ts.net`) and proxies requests to `127.0.0.1:13013`.

### 4. Configure `/etc/tandem/host.env` and systemd

Create the `tandem` service user and populate `/etc/tandem/host.env` with mode
`0600`:

```bash
sudo useradd --system --user-group --home-dir /var/cache/tandem \
  --shell /usr/sbin/nologin tandem
sudo install -d -m 0755 /etc/tandem
sudo install -m 0600 host.env.example /etc/tandem/host.env
sudoedit /etc/tandem/host.env
```

Replace every placeholder with your S3 or Cloudflare R2 bucket and credentials
(never commit real secrets; back up `/etc/tandem/host.env` outside the VM):

```dotenv
TANDEM_AUTH=tailscale
TANDEM_TAILSCALE_SOCKET=/var/run/tailscale/tailscaled.sock
TANDEM_TAILSCALE_CAP_KEY=tandem.dev/cap/forge
TANDEM_BUCKET=s3://YOUR_BUCKET/tandem
AWS_ENDPOINT=https://YOUR_ACCOUNT_ID.r2.cloudflarestorage.com
AWS_REGION=auto
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

Omit `AWS_ENDPOINT` and set your AWS region (for example `us-east-1`) when
using AWS S3. Then install
[deploy/self-hosted/tandem.service](../deploy/self-hosted/tandem.service)
(which sets `StateDirectory=tandem` for `/var/lib/tandem`), enable the service,
and check the local health endpoint:

```bash
sudo install -m 0644 tandem.service /etc/systemd/system/tandem.service
sudo systemctl daemon-reload
sudo systemctl enable --now tandem
curl --fail http://127.0.0.1:13013/healthz
```

### 5. Run 1-click GitHub setup

From your workstation on the tailnet, verify your identity and attach a private
GitHub App:

```bash
td whoami --server https://forge.tailnet.ts.net
td github setup --server https://forge.tailnet.ts.net
td repo import --server https://forge.tailnet.ts.net github:<owner>/<repo> --mirror
```

Open the URL printed by `td github setup`, click **Create GitHub App**, and
install it on your account or organization. Tandem saves `github-app.pem` and
`github-app.json` under `/var/lib/tandem` (mode `0600`).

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
