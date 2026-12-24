# Self-host Tandem

Run the native Rust forge on your Tailscale node with an independently operated
S3-compatible bucket. Both `tandem` and `td` share one CLI implementation that
serves the forge API and acts as the client.

Agents keep working files, builds, and tests locally. The host's local cache is
disposable; the catalog and published history live in the bucket. See
[ARCHITECTURE.md](../ARCHITECTURE.md#deployment-shape) and
[operations.md](operations.md).

## Use your own S3 service

Create a dedicated bucket. Grant list access for the prefix and read, write,
and delete access to its objects. Tandem runs compaction and garbage collection
by itself. Set `TANDEM_COMPACT_INTERVAL_SECS=0` to disable that.
Use [Tandem storage administration](operations.md#storage-administration) for
manual cleanup. External lifecycle or expiration rules can delete live data.

Your provider must support read-after-write consistency and atomic conditional
writes (`If-None-Match` and `If-Match` ETags — see AWS's
[conditional-write docs](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html));
ignoring write preconditions can lose concurrent history. The server tests this
at each start, and does not start on a bucket without it.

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

Before relying on a new provider, run the contract test from a source checkout
with the provider settings and credentials in your environment. Use a disposable
prefix because the test writes objects.

```bash
export TANDEM_TEST_S3_BUCKET='s3://your-test-bucket/tandem-contract'
cargo test -p jj-tandem-storage --features s3 s3_backend_honours_the_bucket_contract
```

This checks create-only writes, conditional replacement, stale-version
rejection, and reads. Also verify a publish and empty-cache recovery before
admitting real work.

## Configure Tailscale capability grants

From the [tailnet policy editor](https://login.tailscale.com/admin/acls),
merge the following example into your policy. It lets tailnet admins assign
the forge and runner tags and connect as operators. Adjust the sources for
your team. Review any broader allow rules too, since an untagged member who
can reach the forge without an explicit app grant gets admin access by default.

[Tailscale grants](https://tailscale.com/docs/features/access-control/grants/grants-explained)
control both network access (`tcp:443` for HTTPS) and Tandem permissions
(`tandem.dev/cap/forge`). The forge looks up peers through the local
`tailscaled` WhoIs socket, including connections proxied by Tailscale Serve.

```jsonc
{
  "tagOwners": {
    "tag:tandem-forge": ["autogroup:admin"],
    "tag:agent": ["autogroup:admin"],
    "tag:ci": ["autogroup:admin"]
  },
  "grants": [
    {
      "src": ["autogroup:admin", "tag:agent", "tag:ci"],
      "dst": ["tag:tandem-forge"],
      "ip": ["tcp:443"]
    },
    {
      // Operators: full admin access across all repos
      "src": ["autogroup:admin"], "dst": ["tag:tandem-forge"],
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

Use a dedicated Linux host with systemd, sudo and an unused bucket prefix.
The service listens on port 13013 on all IPv4 interfaces. Restrict inbound
access to that port and use Tailscale Serve for HTTPS. Only trusted processes
should have access to the loopback listener because it accepts proxy headers.
A second host with the same bucket and prefix is a
[standby](operations.md#run-a-standby). For monitoring, backups and upgrades,
follow [operations.md](operations.md).

### Join the tailnet

Complete the [policy setup](#configure-tailscale-capability-grants) first.
Enable MagicDNS and HTTPS certificates in the tailnet DNS settings. On a
fresh Ubuntu host, install the prerequisites and join as a tag owner.

```bash
sudo apt-get update
sudo apt-get install -y ca-certificates curl git
if ! command -v tailscale >/dev/null; then
  curl -fsSL https://tailscale.com/install.sh | sh
fi
sudo systemctl enable --now tailscaled
sudo tailscale up --advertise-tags=tag:tandem-forge
```

Open the sign-in link and approve the node if required. On an already joined
host, use `sudo tailscale set --advertise-tags=tag:tandem-forge` instead of
joining again, preserving any other required tags.

### Install the binaries and templates

Choose one method and stay in the same shell for the remaining host steps.
The prebuilt installer supports x86_64 and ARM64 Linux. Fetch both templates
into a new directory so this path works without a source checkout.

```bash
curl -fsSL https://tandem.land/install.sh | sh -s -- --system
templates=$(mktemp -d)
base=https://raw.githubusercontent.com/laulauland/tandem/main/deploy/self-hosted
curl -fsSL "$base/tandem.service" -o "$templates/tandem.service"
curl -fsSL "$base/host.env.example" -o "$templates/host.env.example"
```

Alternatively, from the repository root with a stable Rust toolchain and
build tools installed, build as an ordinary user. The helper uses sudo only
when needed to copy the binaries into `/usr/local/bin`.

```bash
templates="$PWD/deploy/self-hosted"
"$templates/install-host.sh"
```

### Configure the service account

Verify both commands and create the dedicated account on a fresh host.
If the account already exists, confirm it belongs to the `tandem` group.

```bash
/usr/local/bin/tandem --version
/usr/local/bin/td --version
if ! id tandem >/dev/null 2>&1; then
  sudo useradd --system --user-group --no-create-home --home-dir /var/cache/tandem \
    --shell /usr/sbin/nologin tandem
fi
sudo install -d -m 0755 /etc/tandem
if ! sudo test -e /etc/tandem/host.env; then
  sudo install -m 0600 "$templates/host.env.example" /etc/tandem/host.env
fi
sudoedit /etc/tandem/host.env
```

Fill in the [bucket settings](#use-your-own-s3-service) for your provider.
For AWS S3, remove the `AWS_ENDPOINT` line. For R2, set the account endpoint
and `AWS_REGION=auto`. Keep the file root-owned with mode `0600` and back it
up outside the host. Systemd reads it before running Tandem as the service user.

Verify socket access **as the service user**. The build helper checks only
the installing user. If you changed `TANDEM_TAILSCALE_SOCKET`, use that path
here too.

```bash
socket=/var/run/tailscale/tailscaled.sock
sudo -u tandem sh -c 'test -S "$1" && test -r "$1" && test -w "$1"' sh "$socket" &&
  echo "Tandem can access the Tailscale socket"
```

If the confirmation is missing, check `sudo systemctl status tailscaled` and
the socket path. Standard Linux packages already allow local socket access.
For a restricted socket on Ubuntu, use this optional drop-in to grant the
service user directory traversal and socket access on each Tailscale start.
Use a separate management connection because restarting Tailscale can
disconnect a tailnet SSH session.

```bash
sudo apt-get install -y acl
sudo install -d /etc/systemd/system/tailscaled.service.d
sudo tee /etc/systemd/system/tailscaled.service.d/tandem.conf >/dev/null <<'EOF'
[Service]
ExecStartPost=/usr/bin/setfacl -m u:tandem:--x /run/tailscale
ExecStartPost=/usr/bin/setfacl -m u:tandem:rw /run/tailscale/tailscaled.sock
EOF
sudo systemctl daemon-reload
sudo systemctl restart tailscaled
```

Repeat the socket check after any permission changes before continuing.

### Start the forge

Review and install the [service definition](../deploy/self-hosted/tandem.service).
Systemd creates the private cache and runtime directories and sets
`HOME=/var/cache/tandem` even with home protection enabled.
`StateDirectory=tandem` keeps GitHub App credentials in `/var/lib/tandem`.

```bash
sudo install -m 0644 "$templates/tandem.service" /etc/systemd/system/tandem.service
sudo systemctl daemon-reload
sudo systemctl enable --now tandem
curl -fsS --retry 10 --retry-connrefused --retry-delay 1 http://127.0.0.1:13013/healthz
```

Expect `ok`. If startup fails, inspect `sudo journalctl -u tandem -n 50 --no-pager`
and restart with `sudo systemctl restart tandem` after correcting the settings.
The health check confirms the HTTP listener only. Verify a known repository
and exact file bytes before routing traffic to a recovered host.

### Enable HTTPS

On the host, proxy the healthy listener with
[Tailscale Serve](https://tailscale.com/docs/reference/tailscale-cli/serve).

```bash
sudo tailscale serve --bg http://127.0.0.1:13013
sudo tailscale serve status
```

If prompted, follow the approval URL and repeat the command. Use the printed
HTTPS origin in place of `https://forge.tailnet.ts.net` in the client examples.

## Connect humans, agents, and repositories

Install `td` on each tailnet client (GNU/Linux `x86_64`/`ARM64` or Apple Silicon
macOS — installs to `~/.local/bin` with no `sudo`):

```bash
curl -fsSL https://tandem.land/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
```

From an operator workstation on the tailnet, check that `whoami` reports
admin access before creating a repository. To import existing history, use
`td repo import` in place of `td repo create`.

```bash
td whoami --server https://forge.tailnet.ts.net
td repo create --server https://forge.tailnet.ts.net project
td clone https://forge.tailnet.ts.net/project ./project --workspace agent-a
cd project && td daemon
```

Keep the daemon running and edit files from another terminal in the project
directory. Other tailnet peers can clone into their own workspaces using
their Tailscale identities. See [CI and sparse checkouts](ci.md) to check out
part of a repository or report checks as a `tag:ci` runner.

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

Confirm the installation and import a repository the App can access. Replace
`my-org/project` with its GitHub owner and repository name.

```bash
td github status --server https://forge.tailnet.ts.net
td repo import --server https://forge.tailnet.ts.net github:my-org/project --mirror
td repo mirror status --server https://forge.tailnet.ts.net/project
```

For a repository already in Tandem, use `td repo mirror set` instead of importing
it again. Mirrors default to non-force, one-way pushes to GitHub from `main`.
Removing a mirror leaves the GitHub repository intact. Use `td github disconnect`
only when you want to detach the App from the forge.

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

Use a dedicated [exe.dev VM](https://exe.dev/docs/all) with the default
Ubuntu image. You need an exe.dev account with SSH access, a workstation
on your tailnet, and an S3-compatible bucket.

1. Prepare the [bucket](#use-your-own-s3-service) and
   [Tailscale grants](#configure-tailscale-capability-grants).
2. On the workstation, run `ssh exe.dev new`. Connect with SSH using the
   hostname it returns, for example `ssh tandem-forge.exe.xyz`.
3. On the VM, follow [Install and supervise the host](#install-and-supervise-the-host)
   from **Join the tailnet** through **Enable HTTPS**. Choose the prebuilt
   install. Check the socket as `tandem` and wait for `/healthz` to return
   `ok` before enabling Serve. Use the tailnet HTTPS URL and keep port 13013
   off the exe.dev web proxy.
4. Back on the workstation, [install the client and verify identity](#connect-humans-agents-and-repositories).
   For a GitHub import, stop after `td whoami` and follow
   [Mirror repositories to GitHub](#mirror-repositories-to-github) to install
   the App before importing.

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
