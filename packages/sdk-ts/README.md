# @tandem/sdk

A zero-dependency TypeScript client for the Tandem forge HTTP API. It uses standard `fetch`, Web Streams, and UTF-8 `TextDecoder`/`TextEncoder` APIs and has no runtime dependencies.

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

`TandemClient` serves the forge control plane (`whoami`, repository catalog, `importLocalGit`, `importGitBundle`, `deleteRepo(name, { purge })`, and the OpenAPI document). `client.repo(name)` returns a `RepoClient` for `/repos/<name>`; pass `singleRepo: true` or omit the name to use the root repository API.

`TandemApiError` carries the HTTP `status` and any `conflictedPaths` returned by a conflicting `land` operation.

`repo.storageStats()` returns checkpoint and segment statistics, `repo.compact({ gc: true })` compacts storage with garbage collection, and `repo.exportGitBundle({ rev, branch })` downloads a portable Git bundle.
