# Prepare an agent container

Use the [Dockerfile](Dockerfile) to build a Linux agent image containing a local
Tandem workspace and read cache. This is a client container, not a Tandem
server; see the [self-hosting guide](../self-hosting.md) for server setup.

The image runs `tandem clone` and `tandem workspace update-stale` during the
build to fetch working files and warm the workspace. At startup, the container
refreshes the workspace and starts its daemon, which never moves working files
in response to another agent's edits.

Authentication uses Tailscale peer identity on your tailnet (or `--auth none`
on an isolated local development network). No credentials are baked into the
image.

## Build

Run from the repository root on a build machine that can reach the Tandem forge
over your tailnet (or pass `--network=host` for local `--auth none` testing):

```bash
docker build -f docs/images/Dockerfile \
  --build-arg TANDEM_SERVER=https://forge.tailnet.ts.net/my-project \
  --build-arg TANDEM_WORKSPACE=agent-a \
  --build-arg BAKE_STAMP="$(date -u +%Y%m%dT%H%M%SZ)" \
  -t tandem-agent-a .
```

The build compiles Tandem for the image's Linux runtime; a macOS executable
cannot be copied into it. Because the image includes repository files and
history, keep it private to peers authorized to read that repository.

Pass a new `BAKE_STAMP` when refreshing repository contents, since BuildKit
does not invalidate a cached layer when a remote repository changes. Inspect
the recorded stamp with:

```bash
docker run --rm --entrypoint /bin/cat tandem-agent-a /etc/tandem-bake
```

## Run

Run the container on your tailnet with a Tailscale node identity matching its
`TANDEM_WORKSPACE` capability grant:

```bash
docker run --rm --name tandem-agent-a tandem-agent-a
```

The daemon runs in the foreground and watches `/work`. Start the agent or
editor after workspace setup completes. Never run two containers against the
same workspace concurrently; give each concurrent agent its own node identity
and distinct workspace name.

Keep `TANDEM_CACHE_DIR` and the server URL consistent between build and startup
(the template sets `/var/cache/tandem`). The cache keeps the objects of each
server URL apart, so another URL starts with an empty cache. Rebuild
periodically to reduce the history a new container must fetch. Replacing a
container discards unacknowledged edits, so stop editing and confirm publication
before disposal.
