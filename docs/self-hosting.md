# Self-host Tandem

Run the native Rust forge on your own Tailscale node with an independently
operated S3-compatible bucket. The same binary serves the multi-repository
forge API and acts as the `td` client.

Agents keep working files, builds, and tests on their own machines or sandboxes.
The host's jj caches are disposable; the repository catalog and published
history live in the bucket. See the
[architecture diagram](../ARCHITECTURE.md#deployment-shape) and the
[durability contract](reliability.md).

## Use your own S3 service

Create a dedicated bucket before starting Tandem. Give the host credentials
that can read, write, and list its chosen prefix. Do not enable external
object-expiration or lifecycle deletion of Tandem objects; Tandem Storage v2
reclaims space safely with mark-before-sweep GC through `td repo compact
[--gc]` (`POST /api/compact`, admin only). The endpoint must provide
read-after-write consistency and atomic conditional creation and replacement
using ETags. A provider accepting ordinary S3 uploads alone is insufficient:
ignoring write preconditions can lose concurrent history. AWS describes those
preconditions in its
[conditional-write documentation](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html).

Tandem uses path-style S3 requests by default. Configure an endpoint and region
in the service environment; credentials never belong in the bucket URL:

```dotenv
TANDEM_BUCKET=s3://your-bucket/tandem
AWS_ENDPOINT=https://s3.example.net
AWS_REGION=us-east-1
AWS_ACCESS_KEY_ID=YOUR_ACCESS_KEY
AWS_SECRET_ACCESS_KEY=YOUR_SECRET_KEY
```

Use the endpoint and region supplied by your provider. For AWS S3, omit
`AWS_ENDPOINT` to use its regional endpoint. For R2, use your account's S3
endpoint and region `auto`, as described in the
[R2 S3 API reference](https://developers.cloudflare.com/r2/api/s3/api/).
If a provider requires virtual-hosted requests,
use `TANDEM_BUCKET=s3://your-bucket/tandem?virtual_hosted=true`. Local HTTP
endpoints are accepted; use HTTPS for storage reached over untrusted networks.

Before using a new provider, run the real storage contract against a disposable
prefix. This writes test objects; it is not a read-only check:

```bash
# AWS_* credentials and endpoint are already in the protected environment.
export TANDEM_TEST_S3_BUCKET='s3://your-test-bucket/tandem-contract'
cargo test -p jj-tandem-storage --features s3 s3_backend_honours_the_bucket_contract
```

The test exercises create-only writes, replacement with the current version,
rejection of stale versions, and reads. It does not establish a provider's
physical durability or disaster-recovery guarantees. Qualify a publish and
empty-cache recovery against that provider before admitting real work.

## Configure Tailscale capability grants

In `--auth tailscale` mode (the default), Tandem inspects connecting peers via
the local `tailscaled` `WhoIs` socket (`/var/run/tailscale/tailscaled.sock`, or
`tailscale serve` headers on loopback) and evaluates structured Tailscale App
Capability grants under `tandem.dev/cap/forge`. When a loopback request from
`tailscale serve` includes a non-loopback `X-Forwarded-For` header, Tandem
always runs `WhoIs` for that client IP (taking precedence over
`Tailscale-User-Login`) so per-repository `CapMap` grants are enforced.
`WhoIs` queries omit `:0` for bare IPs and percent-encode IPv6 addresses:

```jsonc
{
  "grants": [
    {
      // Human operators / integrators: full admin access across all repos
      "src": ["autogroup:member"],
      "dst": ["tag:tandem-forge"],
      "app": {
        "tandem.dev/cap/forge": [
          { "role": "admin", "repos": ["*"] }
        ]
      }
    },
    {
      // Agent sandboxes: scoped automatically to their own Tailscale node name
      "src": ["tag:agent"],
      "dst": ["tag:tandem-forge"],
      "app": {
        "tandem.dev/cap/forge": [
          { "role": "workspace", "repos": ["*"], "workspace": "$node" }
        ]
      }
    },
    {
      // CI runners: ephemeral checkout plus CI check reporting, no publish
      "src": ["tag:ci"],
      "dst": ["tag:tandem-forge"],
      "app": {
        "tandem.dev/cap/forge": [
          { "role": "readonly", "repos": ["*"], "statusWrite": true }
        ]
      }
    }
  ]
}
```

Zero-config `tag:ci` peers resolve as `readonly` with `statusWrite: true`.
`statusWrite` can also be granted explicitly on a `readonly` or `workspace`
grant to let a runner report checks without publish authority. A CI runner can
materialize a revision with `td checkout` (no `.jj` or workspace writes) and
record results with `td checks report`; check runs are keyed by jj Change ID
and survive rewrites that change only the commit ID. When a peer has no explicit
`tandem.dev/cap/forge` grant, Tandem applies zero-config defaults for tagged
devices and untagged members (`tag:ci` → `readonly` with check status writes,
`tag:agent` / `tag:sandbox` → `workspace` bound to the node name, untagged
member → `admin`) and rejects unknown tags.

## Build and supervise the host

These examples use a Linux machine with Rust, Cargo, a native C toolchain,
`pkg-config`, OpenSSL development headers, `tailscaled`, and systemd.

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

`deploy/self-hosted/install-host.sh` installs both `tandem` and `td` to
`${PREFIX:-/usr/local/bin}`, preserves any existing `/etc/tandem/host.env`, and
checks `tailscaled.sock` permissions.

In `/etc/tandem/host.env`, supply `TANDEM_BUCKET` and your S3 credentials. Ensure
the `tandem` service user has read/write permission to `TANDEM_TAILSCALE_SOCKET`
(by default `/var/run/tailscale/tailscaled.sock`, or configure `tailscale serve`
to proxy HTTPS to loopback). Optionally tune the host Storage v2 NVMe object
cache with `TANDEM_NVME_CACHE_MAX_BYTES` (bytes; default 2 GiB) and enable
periodic background compaction/GC with `TANDEM_COMPACT_INTERVAL_SECS` (seconds;
`0` disables it). Keep the NVMe cache limit within the space available to the
disposable repository cache. The cache only accelerates segment reads and can be
wiped safely. Storage v2 uses zstd-compressed WAL v2 frames, zstd CAS segments,
and O(1) checkpoint cold recovery; see [operations](operations.md) for storage
status, compaction, and recovery checks.

Install the [service definition](../deploy/self-hosted/tandem.service):

```bash
sudo install -m 0644 deploy/self-hosted/tandem.service \
  /etc/systemd/system/tandem.service
sudo systemctl daemon-reload
sudo systemctl enable --now tandem
curl --fail http://127.0.0.1:13013/healthz
sudo journalctl -u tandem --since today
```

A `/healthz` response proves the HTTP listener is up, not that bucket recovery
succeeded. Never run two active hosts against the same bucket prefix; replacement
is a fenced restart against the same bucket.

## Connect humans, agents, and repositories

Build or install `td` on each client (GNU/Linux `x86_64` / `ARM64` or Apple
Silicon macOS) joined to your tailnet:

```bash
td whoami --server https://forge.tailnet.ts.net
td repo create --server https://forge.tailnet.ts.net project
# Or upload a local Git repository as a bundle (use --server-local if the path lives on the host):
td repo import --server https://forge.tailnet.ts.net /path/to/repo project
# Export bookmarks (or --rev <rev> --branch <name>) back to a Git repo or --bundle file:
td repo export --server https://forge.tailnet.ts.net/project ./exported-git
# Delete from the catalog only, or pass --purge to remove repos/<name>/ from the bucket:
td repo delete --server https://forge.tailnet.ts.net project --purge
td clone https://forge.tailnet.ts.net/project ./project --workspace agent-a
cd project
td daemon
```

The daemon stays in the foreground. Edit files from another terminal and use
ordinary jj operations through `td`. On another tailnet sandbox (`agent-b`),
run `td clone https://forge.tailnet.ts.net/project ./project --workspace agent-b`
directly—no bearer tokens or credential files are needed. For sparse workspaces
add `--sparse <path>` to `td clone`. On a `tag:ci` runner with `statusWrite`,
materialize a revision without a workspace and report checks:

```bash
td checkout https://forge.tailnet.ts.net/project ./ci --rev main --sparse services/api
td checks report --server https://forge.tailnet.ts.net/project \
  --name unit --status passed --rev main
```

## Try a local S3 instance in Docker

This local-only example uses SeaweedFS and `--auth none` on loopback. It proves
the S3 integration without needing a cloud account or Tailscale. It has no
authentication, binds only to loopback, and keeps its bucket inside the
container. **Removing the container deletes that history.** A container or volume
on the host's disk is not durable storage independent of that host. For a
durable SeaweedFS deployment, follow the provider's
[deployment documentation](https://github.com/seaweedfs/seaweedfs), then use
its protected S3 endpoint in the service configuration above.

```bash
docker run -d --name tandem-local-s3 \
  -p 127.0.0.1:18333:8333 chrislusf/seaweedfs:4.42 server -s3
# Once the S3 listener is ready, create the bucket:
curl --fail --silent --show-error -X PUT http://127.0.0.1:18333/tandem-local
```

In a terminal at the source root:

```bash
export TANDEM_BUCKET='s3://tandem-local/demo?endpoint=http://127.0.0.1:18333&anonymous=true'
target/release/tandem serve --auth none --listen 127.0.0.1:13013 \
  --repo /tmp/tandem-local-cache
```

Use a fresh cache path if `/tmp/tandem-local-cache` already belongs to another
server. In another terminal:

```bash
target/release/tandem repo create --server http://127.0.0.1:13013 demo
target/release/tandem clone http://127.0.0.1:13013/demo /tmp/demo-a --workspace agent-a
```

To exercise recovery, stop the daemon after an acknowledged snapshot, record
its exact file bytes, stop the host, and restart it with the **same** bucket
and `--auth none` against a new empty cache directory. Reattach from a fresh
client directory (`agent-b` or a fresh `agent-a` clone), compare exact bytes,
and publish another change. Do not wipe the bucket to test host-cache recovery.

When finished, stop the host and remove only this demo container:

```bash
docker rm -f tandem-local-s3
```

The systemd unit is an example for your host; qualify your own Tailscale ACLs
and storage placement before use. Routine backups, replacement, and incident
procedures belong in [operations.md](operations.md).
