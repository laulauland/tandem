# @tandem/sdk

A zero-dependency TypeScript client for the Tandem forge HTTP API, built on standard `fetch`, Web Streams, and UTF-8 `TextDecoder`/`TextEncoder` APIs.

## Usage

```ts
import {
  TandemApiError,
  TandemClient,
  textToBase64,
} from "@tandem/sdk";

const baseUrl = "http://127.0.0.1:13013";
const admin = new TandemClient({ baseUrl });
await admin.createRepo("monorepo", "example repository");

const agent = new TandemClient({
  baseUrl,
  asIdentity: "workspace:agent-a",
});
const repo = agent.repo("monorepo");

await repo.snapshot("agent-a", {
  description: "add greeting",
  changes: [
    {
      path: "hello.txt",
      action: "upsert",
      contentBase64: textToBase64("héllo world\n"),
    },
  ],
});

const text = await repo.readFileText("hello.txt", "workspace:agent-a");
const listings = await repo.tree({ rev: "workspace:agent-a" });
const matches = await repo.search("héllo", { rev: "workspace:agent-a" });

const adminRepo = admin.repo("monorepo");
const landed = await adminRepo.land({
  source: "workspace:agent-a",
  targetBookmark: "main",
});

try {
  await adminRepo.land({ source: "workspace:agent-b", targetBookmark: "main" });
} catch (error) {
  if (error instanceof TandemApiError) {
    console.error(error.status, error.conflictedPaths);
  }
}

const stats = await adminRepo.storageStats();
const compacted = await adminRepo.compact({ gc: true });
console.log(stats.segmentCount, compacted.liveSegments);

const controller = new AbortController();
for await (const event of adminRepo.events(controller.signal)) {
  console.log(event.kind);
  if (event.kind === "repoLanded") {
    controller.abort();
  }
}
```

`TandemClient` covers the forge control plane (`whoami`, repository catalog, `importLocalGit`, `importGitBundle`, `deleteRepo(name, { purge })`, and the OpenAPI 3.1 document served at `/api/openapi.json`). `client.repo(name)` returns a `RepoClient` for `/repos/<name>`; pass `singleRepo: true` or omit the name to target a single-repository endpoint.

`TandemApiError` carries the HTTP `status` and any `conflictedPaths` returned by a conflicting `land` call.

`repo.storageStats()` returns checkpoint and segment statistics, `repo.compact({ gc: true })` compacts storage with mark-before-sweep garbage collection, and `repo.exportGitBundle({ rev, branch })` downloads a portable Git bundle.

`client.githubAppStatus()` inspects the GitHub App connection, `client.disconnectGithubApp()` removes it, and `client.importGithub(name, request)` imports a GitHub repository (optionally enabling push mirroring).

`repo.githubMirror()`, `repo.setGithubMirror(config)`, `repo.deleteGithubMirror()`, and `repo.syncGithubMirror({ force })` inspect, configure, remove, and trigger the GitHub push mirror for the repository.

## Checks

```bash
bun test
```
