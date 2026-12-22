# CI and sparse checkouts

Tandem separates **sparse checkouts** (materializing only the files and
directories you need) from **CI checkouts** (ephemeral, detached, read-only
snapshots with no repository history or workspace metadata). You can use either
one on its own, or combine both for fast monorepo CI jobs.

## Sparse checkouts

Pass repeatable `--sparse <path>` flags to `td clone` so a workspace only
materializes the paths it needs on disk:

```bash
td clone https://forge.tailnet.ts.net/monorepo ./api \
  --workspace agent-api \
  --sparse services/api \
  --sparse libs/protocol
```

Only the named paths are written to disk, keeping agent containers and working
copies small. Full history and cross-repository queries still run on the forge
server, even for paths outside the sparse checkout:

```bash
td search 'SessionToken' --rev main --path services/auth
td file show --ignore-working-copy -r 'agent-auth@' services/auth/src/lib.rs
```

## Ephemeral CI checkouts

Use `td checkout` when a CI runner needs a clean, detached snapshot of a
revision with **no history, no workspace state, and no write access**:

```bash
td checkout https://forge.tailnet.ts.net/monorepo ./ci --rev main
```

Optionally add `--sparse <path>` to limit which directories are written into
`./ci` (for example `--sparse services/api`). `td checkout` refuses conflicted
revisions by default so broken merges fail fast in CI; pass `--allow-conflicts`
only if a job inspects conflict markers.

## Authenticate CI runners on Tailscale

Give CI runners a Tailscale node identity tagged `tag:ci`. Under `--auth
tailscale`, `tag:ci` receives zero-config `readonly` access plus
`statusWrite: true` — enough to run `td checkout`, `td search`, and
`td checks report`, while blocking any source-history writes or `td land`.

To scope CI runners to specific repositories explicitly, add a
`tandem.dev/cap/forge` grant in your Tailscale ACL policy (see
[Tailscale capability grants](self-hosting.md#configure-tailscale-capability-grants)):

```jsonc
{
  "grants": [
    {
      "src": ["tag:ci"],
      "dst": ["tag:tandem-forge"],
      "app": {
        "tandem.dev/cap/forge": [
          { "role": "readonly", "repos": ["monorepo"], "statusWrite": true }
        ]
      }
    }
  ]
}
```

## Report and query CI checks

Report check lifecycle transitions (`queued`, `running`, `passed`, `failed`,
`cancelled`) against any revision or agent workspace:

```bash
td checks report \
  --server https://forge.tailnet.ts.net/monorepo \
  --name unit \
  --status running \
  --rev workspace:agent-api

# After tests finish:
td checks report \
  --server https://forge.tailnet.ts.net/monorepo \
  --name unit \
  --status passed \
  --rev workspace:agent-api \
  --summary "142 tests passed" \
  --duration-ms 4820 \
  --url https://ci.example.net/runs/412
```

Checks are stored durably in the bucket and follow change IDs across commit
rewrites. Inspect checks from any peer or before landing:

```bash
td checks list --server https://forge.tailnet.ts.net/monorepo --rev workspace:agent-api
td checks list --server https://forge.tailnet.ts.net/monorepo --rev main --json
```

## Integrate with CI pipelines

```bash tab="Tailnet runner"
#!/usr/bin/env bash
set -euo pipefail

SERVER="https://forge.tailnet.ts.net/monorepo"
REV="${1:-workspace:agent-api}"
CHECK="unit-api"

td checks report --server "$SERVER" --name "$CHECK" --status running --rev "$REV"

rm -rf ./ci-work
td checkout "$SERVER" ./ci-work --rev "$REV" --sparse services/api

start_ms=$(date +%s%3N)
if (cd ./ci-work/services/api && cargo test); then
  elapsed=$(( $(date +%s%3N) - start_ms ))
  td checks report --server "$SERVER" --name "$CHECK" --status passed \
    --rev "$REV" --duration-ms "$elapsed"
else
  elapsed=$(( $(date +%s%3N) - start_ms ))
  td checks report --server "$SERVER" --name "$CHECK" --status failed \
    --rev "$REV" --duration-ms "$elapsed"
  exit 1
fi
```

```yaml tab="GitHub Actions"
name: Tandem CI
on:
  workflow_dispatch:
    inputs:
      rev:
        default: main
        required: true

jobs:
  api-tests:
    runs-on: ubuntu-latest
    steps:
      - name: Join tailnet as tag:ci
        uses: tailscale/github-action@v3
        with:
          oauth-client-id: ${{ secrets.TS_OAUTH_CLIENT_ID }}
          oauth-secret: ${{ secrets.TS_OAUTH_SECRET }}
          tags: tag:ci

      - name: Install td
        run: |
          curl -fsSL https://tandem.land/install.sh | sh
          echo "$HOME/.local/bin" >> "$GITHUB_PATH"

      - name: Sparse checkout and report check
        env:
          TANDEM_REPO: https://forge.tailnet.ts.net/monorepo
          REV: ${{ inputs.rev }}
        run: |
          td checkout "$TANDEM_REPO" ./work --rev "$REV" --sparse services/api
          if (cd ./work/services/api && cargo test); then
            td checks report --server "$TANDEM_REPO" --name api-tests --status passed --rev "$REV"
          else
            td checks report --server "$TANDEM_REPO" --name api-tests --status failed --rev "$REV"
            exit 1
          fi
```

```ts tab="Event-driven (SDK)"
import { TandemClient } from "@tandem/sdk";

const client = new TandemClient({ baseUrl: "https://forge.tailnet.ts.net" });
const repo = client.repo("monorepo");

// Subscribe to live forge wake-ups and run checks on every workspace save
for await (const event of repo.events()) {
  if (event.kind === "workspaceUpdated") {
    await repo.reportCheck({
      name: "unit",
      changeId: event.changeId,
      commitId: event.commitId,
      status: "queued",
    });
    // Trigger your runner with `td checkout ... --rev workspace:${event.workspace} --sparse ...`
  }
}
```

Once required checks pass, an authorized peer or release job lands the
workspace onto `main`:

```bash
td land workspace:agent-api --into main --server https://forge.tailnet.ts.net/monorepo
```

See [self-hosting.md](self-hosting.md) for host setup and
[packages/sdk-ts/README.md](../packages/sdk-ts/README.md) for the full
TypeScript SDK reference.
