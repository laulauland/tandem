# Prepare an agent container

Use the [Dockerfile](Dockerfile) to build a Linux agent image with a local jj
workspace and its read cache. This is a client container, not a Tandem server.
For the server, use the [self-hosting guide](../self-hosting.md).

The image runs `tandem clone` and `tandem workspace update-stale` during the
build. The first command fetches working files; the second prepares the
operation history and index. At startup, the container explicitly updates the
workspace and starts its daemon. The daemon itself never moves working files
in response to another agent's edits.

Authentication relies on Tailscale peer identity on your tailnet (or `--auth none`
on an isolated local development network). No credentials are baked into the
image.

## Build

Run these commands from the repository root, using a build machine that can
reach the Tandem forge over your tailnet (or `--network=host` for local
`--auth none` testing):

```bash
docker build -f docs/images/Dockerfile \
  --build-arg TANDEM_SERVER=https://forge.tailnet.ts.net/my-project \
  --build-arg TANDEM_WORKSPACE=agent-a \
  --build-arg BAKE_STAMP="$(date -u +%Y%m%dT%H%M%SZ)" \
  -t tandem-agent-a .
```

The build compiles Tandem for the image's Linux runtime. A macOS executable
cannot be copied into that image. The image still contains repository files and
history: keep it private to peers authorized to read that repository.

Pass a new `BAKE_STAMP` when refreshing repository contents. BuildKit does not
invalidate a cached layer when a remote repository changes. Inspect the recorded
stamp with:

```bash
docker run --rm --entrypoint /bin/cat tandem-agent-a /etc/tandem-bake
```

## Run

Run the container on your tailnet with its own Tailscale node identity matching
its `TANDEM_WORKSPACE` capability grant:

```bash
docker run --rm --name tandem-agent-a tandem-agent-a
```

The daemon runs in the foreground and watches `/work`. Start the agent or
editor in that container after workspace setup has completed. Do not run two
containers from this image against the same workspace at the same time. Give
each concurrent agent its own container/sandbox node identity and distinct
workspace name.

Keep `TANDEM_CACHE_DIR` consistent between build and startup; the template sets
it to `/var/cache/tandem`. Rebuild periodically to reduce the history a new
container must fetch. Container replacement discards edits that were never
acknowledged, so stop editing and confirm publication before disposal.
