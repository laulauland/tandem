# Tandem documentation

Start with [the README](../README.md) to install Tandem and connect a workspace.

- [Self-hosting](self-hosting.md): run a native host with S3 storage, Tailscale access, and client setup.
- [CI and sparse checkouts](ci.md): fast sparse checkouts, `tag:ci` runners, and durable check reporting.
- [Architecture](../ARCHITECTURE.md): components, state ownership, and client/server boundaries.
- [Operations](operations.md): monitor, back up, upgrade, and replace a host.
- [Agent images](images/README.md): build a container with a prepared workspace.
- [TypeScript SDK](../packages/sdk-ts/README.md): use the zero-dependency `@tandem/sdk` HTTP client.

Use `tandem --help` for current commands and options. Contributors should also
read [AGENTS.md](../AGENTS.md).
