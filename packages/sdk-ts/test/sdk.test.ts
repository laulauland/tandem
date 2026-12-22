import {
  afterAll,
  beforeAll,
  describe,
  expect,
  test,
} from "bun:test";
import { spawn, type ChildProcess } from "node:child_process";
import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

import {
  TandemApiError,
  TandemClient,
  parseSseStream,
  textToBase64,
  type ForgeEvent,
} from "../src/index.ts";

const TANDEM_BIN = resolve(
  import.meta.dir,
  "../../../target/debug/tandem",
);

let tmpRoot = "";
let serverProcess: ChildProcess | null = null;
let baseUrl = "";
let serverLog = "";
let eventsAbort: AbortController | null = null;

function isExited(process: ChildProcess): boolean {
  return process.exitCode !== null || process.signalCode !== null;
}

async function waitForExit(
  process: ChildProcess,
  timeoutMs: number,
): Promise<void> {
  if (isExited(process)) {
    return;
  }
  await new Promise<void>((resolveExit) => {
    const onExit = (): void => {
      clearTimeout(timer);
      resolveExit();
    };
    const timer = setTimeout(() => {
      process.removeListener("exit", onExit);
      resolveExit();
    }, timeoutMs);
    process.once("exit", onExit);
  });
}

async function freePort(): Promise<number> {
  return await new Promise<number>((resolvePort, reject) => {
    const probe = createServer();
    probe.unref();
    probe.once("error", reject);
    probe.listen(0, "127.0.0.1", () => {
      const address = probe.address();
      if (address === null || typeof address === "string") {
        probe.close();
        reject(new Error("could not resolve a free port"));
        return;
      }
      const port = address.port;
      probe.close((error) => {
        if (error) {
          reject(error);
        } else {
          resolvePort(port);
        }
      });
    });
  });
}

async function waitForHealth(): Promise<void> {
  const deadline = Date.now() + 20_000;
  let lastError: unknown = null;
  while (Date.now() < deadline) {
    if (serverProcess !== null && isExited(serverProcess)) {
      throw new Error(
        `tandem server exited before becoming healthy (code ${serverProcess.exitCode}):\n${serverLog}`,
      );
    }
    try {
      const response = await fetch(`${baseUrl}/healthz`);
      if (response.status === 200) {
        await response.arrayBuffer();
        return;
      }
      lastError = new Error(`healthz returned HTTP ${response.status}`);
    } catch (error) {
      lastError = error;
    }
    await new Promise<void>((resolveWait) => setTimeout(resolveWait, 50));
  }
  throw new Error(
    `tandem server did not become healthy: ${String(lastError)}\n${serverLog}`,
  );
}

async function waitForEvent(
  predicate: (event: ForgeEvent) => boolean,
  events: ForgeEvent[],
  getError: () => unknown,
  timeoutMs = 10_000,
): Promise<ForgeEvent> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const found = events.find(predicate);
    if (found !== undefined) {
      return found;
    }
    const error = getError();
    if (error !== null && error !== undefined) {
      throw error;
    }
    await new Promise<void>((resolveWait) => setTimeout(resolveWait, 10));
  }
  const error = getError();
  if (error !== null && error !== undefined) {
    throw error;
  }
  throw new Error(
    `timed out waiting for SSE event; received ${JSON.stringify(events)}\n${serverLog}`,
  );
}

beforeAll(async () => {
  tmpRoot = await mkdtemp(join(tmpdir(), "tandem-sdk-"));
  const home = join(tmpRoot, "home");
  const repoDir = join(tmpRoot, "repo");
  const bucketDir = join(tmpRoot, "bucket");
  await mkdir(home, { recursive: true });
  await mkdir(repoDir, { recursive: true });
  await mkdir(bucketDir, { recursive: true });

  const port = await freePort();
  const listen = `127.0.0.1:${port}`;
  baseUrl = `http://${listen}`;
  serverProcess = spawn(
    TANDEM_BIN,
    [
      "serve",
      "--listen",
      listen,
      "--repo",
      repoDir,
      "--bucket",
      bucketDir,
      "--auth",
      "none",
    ],
    {
      env: {
        ...process.env,
        HOME: home,
        XDG_CONFIG_HOME: join(home, ".config"),
        TANDEM_CACHE_DIR: join(home, ".cache", "tandem"),
      },
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  serverProcess.stdout?.on("data", (chunk: unknown) => {
    serverLog += String(chunk);
  });
  serverProcess.stderr?.on("data", (chunk: unknown) => {
    serverLog += String(chunk);
  });
  await waitForHealth();
});

afterAll(async () => {
  eventsAbort?.abort();
  if (serverProcess !== null && !isExited(serverProcess)) {
    serverProcess.kill("SIGTERM");
    await waitForExit(serverProcess, 3_000);
    if (!isExited(serverProcess)) {
      serverProcess.kill("SIGKILL");
      await waitForExit(serverProcess, 1_000);
    }
  }
  if (tmpRoot.length > 0) {
    await rm(tmpRoot, { recursive: true, force: true });
  }
});

describe("parseSseStream", () => {
  test("parses multi-line data, normalizes legacy heads, and ignores bad records", async () => {
    const encoder = new TextEncoder();
    const raw = [
      ": keepalive",
      "",
      "event: heads",
      'data: {"version":7}',
      "",
      "event: workspace_updated",
      'data: {"kind":"workspaceUpdated","workspace":"agent-a",',
      'data: "commitId":"c1","changeId":"ch1","shardVersion":2}',
      "",
      "event: check_updated",
      'data: {"kind":"checkUpdated","check":{"name":"ci","changeId":"ch1","commitId":"c1","status":"passed","summary":"ok ✓","reporter":"ci","updatedAt":9}}',
      "",
      "event: check_updated",
      "data: not-json",
      "",
    ].join("\n");
    const bytes = encoder.encode(raw);
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        for (let offset = 0; offset < bytes.length; offset += 7) {
          controller.enqueue(bytes.slice(offset, offset + 7));
        }
        controller.close();
      },
    });

    const events: ForgeEvent[] = [];
    for await (const event of parseSseStream(stream)) {
      events.push(event);
    }

    expect(events).toEqual([
      { kind: "headsUpdated", version: 7 },
      {
        kind: "workspaceUpdated",
        workspace: "agent-a",
        commitId: "c1",
        changeId: "ch1",
        shardVersion: 2,
      },
      {
        kind: "checkUpdated",
        check: {
          name: "ci",
          changeId: "ch1",
          commitId: "c1",
          status: "passed",
          summary: "ok ✓",
          reporter: "ci",
          updatedAt: 9,
        },
      },
    ]);
  });

  test("honors AbortSignal", async () => {
    const encoder = new TextEncoder();
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(
          encoder.encode(
            'event: heads\ndata: {"kind":"headsUpdated","version":11}\n\n',
          ),
        );
      },
    });
    const controller = new AbortController();
    const iterator = parseSseStream(stream, controller.signal);
    const first = await iterator.next();
    expect(first.done).toBe(false);
    expect(first.value).toEqual({ kind: "headsUpdated", version: 11 });

    const pending = iterator.next();
    controller.abort();
    const second = await pending;
    expect(second.done).toBe(true);
  });
});

test(
  "forge SDK round trip against tandem serve",
  async () => {
    const admin = new TandemClient({ baseUrl });
    const agentA = new TandemClient({
      baseUrl,
      asIdentity: "workspace:agent-a",
    });
    const agentB = new TandemClient({
      baseUrl,
      asIdentity: "workspace:agent-b",
    });
    const ci = new TandemClient({ baseUrl, asIdentity: "ci" });
    const readonly = new TandemClient({ baseUrl, asIdentity: "readonly" });

    const who = await admin.whoami();
    expect(who.identity).toBe("local");
    expect(who.authMode).toBe("none");
    expect(who.role).toBe("admin");
    expect(who.repos).toEqual(["*"]);

    expect(await admin.listRepos()).toEqual([]);
    const created = await admin.createRepo("monorepo", "SDK integration test");
    expect(created.name).toBe("monorepo");
    expect(created.description).toBe("SDK integration test");
    expect((await admin.listRepos()).map((repo) => repo.name)).toContain(
      "monorepo",
    );

    const spec = await admin.openApiSpec();
    expect(spec.openapi).toBe("3.1.0");

    const adminRepo = admin.repo("monorepo");
    const repoA = agentA.repo("monorepo");
    const repoB = agentB.repo("monorepo");
    const ciRepo = ci.repo("monorepo");
    const readonlyRepo = readonly.repo("monorepo");

    const controller = new AbortController();
    eventsAbort = controller;
    const events: ForgeEvent[] = [];
    let streamError: unknown = null;
    const eventsTask = (async () => {
      try {
        for await (const event of adminRepo.events(controller.signal)) {
          events.push(event);
        }
      } catch (error) {
        if (!controller.signal.aborted) {
          streamError = error;
        }
      }
    })();

    // A warmup snapshot confirms the live SSE subscription is attached before
    // the assertions below rely on server-pushed events.
    let warmed = false;
    for (let attempt = 0; attempt < 8 && !warmed; attempt += 1) {
      await adminRepo.snapshot("sdk-warmup", {
        description: `warmup ${attempt}`,
        changes: [
          {
            path: "warmup.txt",
            action: "upsert",
            contentBase64: textToBase64(`warmup ${attempt}\n`),
          },
        ],
      });
      try {
        await waitForEvent(
          (event) =>
            event.kind === "workspaceUpdated" &&
            event.workspace === "sdk-warmup",
          events,
          () => streamError,
          750,
        );
        warmed = true;
      } catch (error) {
        if (attempt === 7) {
          throw error;
        }
      }
    }
    expect(warmed).toBe(true);

    const textA =
      "Hello from agent-a — café ☕ 日本語 ✓\nsecond line with emoji 🚀\n";
    const textB =
      "Hello from agent-b — naïve résumé 🌟\nsecond line with 漢字\n";

    const [snapA, snapB] = await Promise.all([
      repoA.snapshot("agent-a", {
        description: "agent-a change",
        changes: [
          {
            path: "hello.txt",
            action: "upsert",
            contentBase64: textToBase64(textA),
          },
          {
            path: "src/note.txt",
            action: "upsert",
            contentBase64: textToBase64("needle in agent-a\n"),
          },
          {
            path: "bin/tool.sh",
            action: "upsert",
            contentBase64: textToBase64("#!/bin/sh\necho ok\n"),
            executable: true,
          },
        ],
      }),
      repoB.snapshot("agent-b", {
        description: "agent-b change",
        changes: [
          {
            path: "hello.txt",
            action: "upsert",
            contentBase64: textToBase64(textB),
          },
          {
            path: "b-only.txt",
            action: "upsert",
            contentBase64: textToBase64("agent-b only\n"),
          },
        ],
      }),
    ]);

    expect(snapA.workspace).toBe("agent-a");
    expect(snapB.workspace).toBe("agent-b");
    expect(snapA.commitId).not.toBe(snapB.commitId);

    const workspaceEventA = await waitForEvent(
      (event) =>
        event.kind === "workspaceUpdated" && event.workspace === "agent-a",
      events,
      () => streamError,
    );
    if (workspaceEventA.kind !== "workspaceUpdated") {
      throw new Error("expected workspaceUpdated");
    }
    expect(workspaceEventA.commitId).toBe(snapA.commitId);
    expect(workspaceEventA.changeId).toBe(snapA.changeId);
    expect(workspaceEventA.shardVersion).toBe(snapA.shardVersion);

    await waitForEvent(
      (event) =>
        event.kind === "workspaceUpdated" && event.workspace === "agent-b",
      events,
      () => streamError,
    );

    const fileA = await repoA.readFile("hello.txt", "workspace:agent-a");
    expect(fileA.commitId).toBe(snapA.commitId);
    expect(fileA.fileId.length).toBeGreaterThan(0);
    expect(fileA.executable).toBe(false);
    expect(Array.from(fileA.data)).toEqual(
      Array.from(new TextEncoder().encode(textA)),
    );
    expect(await repoA.readFileText("hello.txt", "workspace:agent-a")).toBe(
      textA,
    );
    expect(await repoB.readFileText("hello.txt", "workspace:agent-b")).toBe(
      textB,
    );
    const toolFile = await repoA.readFile("bin/tool.sh", "workspace:agent-a");
    expect(toolFile.executable).toBe(true);

    const tree = await adminRepo.tree({ rev: "workspace:agent-a" });
    expect(tree.commitId).toBe(snapA.commitId);
    expect(tree.entries.map((entry) => entry.path)).toEqual([
      "bin/tool.sh",
      "hello.txt",
      "src/note.txt",
    ]);
    const toolEntry = tree.entries.find(
      (entry) => entry.path === "bin/tool.sh",
    );
    expect(toolEntry?.kind).toBe("file");
    expect(toolEntry?.executable).toBe(true);
    expect(toolEntry?.id).toBeTruthy();

    const srcTree = await adminRepo.tree({
      rev: "workspace:agent-a",
      path: "src",
    });
    expect(srcTree.entries.map((entry) => entry.path)).toEqual(["src/note.txt"]);

    const sparseTree = await adminRepo.tree({
      rev: "workspace:agent-a",
      sparse: ["src", "hello.txt"],
    });
    expect(sparseTree.entries.map((entry) => entry.path)).toEqual([
      "hello.txt",
      "src/note.txt",
    ]);

    const search = await adminRepo.search("café", {
      rev: "workspace:agent-a",
      path: "hello.txt",
    });
    expect(search.commitId).toBe(snapA.commitId);
    expect(search.query).toBe("café");
    expect(search.truncated).toBe(false);
    expect(search.matches).toHaveLength(1);
    expect(search.matches[0]?.path).toBe("hello.txt");
    expect(search.matches[0]?.lineNumber).toBe(1);
    expect(search.matches[0]?.line).toContain("café");

    const regexSearch = await adminRepo.search("needle|emoji", {
      rev: "workspace:agent-a",
      regex: true,
      limit: 10,
    });
    expect(regexSearch.matches.some((match) => match.path === "src/note.txt")).toBe(
      true,
    );

    const log = await adminRepo.log({
      revset: "workspace:agent-a",
      limit: 10,
    });
    const loggedCommit = log.commits.find(
      (commit) => commit.commitId === snapA.commitId,
    );
    expect(loggedCommit?.description).toBe("agent-a change");

    const diff = await adminRepo.diff({ rev: "workspace:agent-a" });
    expect(diff.toCommitId).toBe(snapA.commitId);
    const changedHello = diff.files.find((file) => file.path === "hello.txt");
    expect(changedHello?.status).toBe("added");
    expect(changedHello?.binary).toBe(false);

    const diffSrc = await adminRepo.diff({
      rev: "workspace:agent-a",
      path: "src",
    });
    expect(diffSrc.files.map((file) => file.path)).toEqual(["src/note.txt"]);

    const workspaces = await adminRepo.workspaces();
    expect(workspaces.map((workspace) => workspace.name)).toEqual(
      expect.arrayContaining(["agent-a", "agent-b"]),
    );
    const workspaceA = await adminRepo.workspace("agent-a");
    expect(workspaceA.commitId).toBe(snapA.commitId);
    expect(workspaceA.changeId).toBe(snapA.changeId);
    expect(workspaceA.description).toBe("agent-a change");

    const landed = await adminRepo.land({
      source: "workspace:agent-a",
      targetBookmark: "main",
    });
    expect(landed.targetBookmark).toBe("main");
    expect(landed.hasConflict).toBe(false);
    expect(landed.conflictedPaths).toEqual([]);
    expect(landed.landedCommitId.length).toBeGreaterThan(0);

    const landedEvent = await waitForEvent(
      (event) =>
        event.kind === "repoLanded" &&
        event.landedCommitId === landed.landedCommitId,
      events,
      () => streamError,
    );
    if (landedEvent.kind !== "repoLanded") {
      throw new Error("expected repoLanded");
    }
    expect(landedEvent.targetBookmark).toBe("main");
    expect(landedEvent.changeId).toBe(landed.changeId);
    expect(landedEvent.headVersion).toBe(landed.headVersion);

    const mainFile = await adminRepo.readFile("hello.txt", "main");
    expect(mainFile.commitId).toBe(landed.landedCommitId);
    expect(Array.from(mainFile.data)).toEqual(
      Array.from(new TextEncoder().encode(textA)),
    );
    expect(await adminRepo.readFileText("hello.txt", "main")).toBe(textA);

    const bookmarks = await adminRepo.bookmarks();
    const mainBookmark = bookmarks.find((bookmark) => bookmark.name === "main");
    expect(mainBookmark?.commitIds).toContain(landed.landedCommitId);
    await adminRepo.setBookmark("sdk-test", landed.landedCommitId);
    expect(
      (await adminRepo.bookmarks()).some(
        (bookmark) => bookmark.name === "sdk-test",
      ),
    ).toBe(true);
    await adminRepo.deleteBookmark("sdk-test");
    expect(
      (await adminRepo.bookmarks()).some(
        (bookmark) => bookmark.name === "sdk-test",
      ),
    ).toBe(false);

    let conflictError: unknown = null;
    try {
      await adminRepo.land({
        source: "workspace:agent-b",
        targetBookmark: "main",
      });
    } catch (error) {
      conflictError = error;
    }
    expect(conflictError).toBeInstanceOf(TandemApiError);
    const conflict = conflictError as TandemApiError;
    expect(conflict.status).toBe(409);
    expect(conflict.conflictedPaths).toEqual(["hello.txt"]);

    expect(await adminRepo.readFileText("hello.txt", "main")).toBe(textA);

    const reported = await ciRepo.reportCheck({
      name: "unit-tests",
      changeId: landed.changeId,
      commitId: landed.landedCommitId,
      status: "passed",
      summary: "all tests passed",
      url: "https://ci.example.test/runs/1",
      durationMs: 4321,
    });
    expect(reported.name).toBe("unit-tests");
    expect(reported.changeId).toBe(landed.changeId);
    expect(reported.commitId).toBe(landed.landedCommitId);
    expect(reported.status).toBe("passed");
    expect(reported.summary).toBe("all tests passed");
    expect(reported.url).toBe("https://ci.example.test/runs/1");
    expect(reported.durationMs).toBe(4321);
    expect(reported.reporter).toBe("local:ci");
    expect(reported.updatedAt).toBeGreaterThan(0);

    const checkEvent = await waitForEvent(
      (event) =>
        event.kind === "checkUpdated" &&
        event.check.name === "unit-tests" &&
        event.check.commitId === landed.landedCommitId,
      events,
      () => streamError,
    );
    if (checkEvent.kind !== "checkUpdated") {
      throw new Error("expected checkUpdated");
    }
    expect(checkEvent.check.status).toBe("passed");
    expect(checkEvent.check.changeId).toBe(landed.changeId);

    const checks = await ciRepo.checks({ rev: "main" });
    expect(checks).toHaveLength(1);
    expect(checks[0]?.name).toBe("unit-tests");
    expect(checks[0]?.reporter).toBe("local:ci");
    expect(
      (await adminRepo.checks({ commitId: landed.landedCommitId })).some(
        (check) => check.name === "unit-tests",
      ),
    ).toBe(true);
    expect(
      (await adminRepo.checks({ changeId: landed.changeId })).some(
        (check) => check.name === "unit-tests",
      ),
    ).toBe(true);

    let denied: unknown = null;
    try {
      await readonlyRepo.reportCheck({
        name: "readonly-check",
        changeId: landed.changeId,
        commitId: landed.landedCommitId,
        status: "passed",
      });
    } catch (error) {
      denied = error;
    }
    expect(denied).toBeInstanceOf(TandemApiError);
    expect((denied as TandemApiError).status).toBe(403);

    const storageStats = await adminRepo.storageStats();
    expect(storageStats.backend.length).toBeGreaterThan(0);
    expect(storageStats.segmentCount).toBeGreaterThanOrEqual(0);
    const compacted = await adminRepo.compact({ gc: true });
    expect(compacted.checkpointId.length).toBeGreaterThan(0);
    expect(compacted.liveSegments).toBeGreaterThanOrEqual(1);

    let compactDenied: unknown = null;
    try {
      await readonlyRepo.compact({ gc: true });
    } catch (error) {
      compactDenied = error;
    }
    expect(compactDenied).toBeInstanceOf(TandemApiError);
    expect((compactDenied as TandemApiError).status).toBe(403);

    const appStatus = await admin.githubAppStatus();
    expect(appStatus.configured).toBe(false);
    expect(appStatus.source).toBe("none");
    expect(typeof appStatus.setupUrl).toBe("string");

    let disconnectDenied: unknown = null;
    try {
      await readonly.disconnectGithubApp();
    } catch (error) {
      disconnectDenied = error;
    }
    expect(disconnectDenied).toBeInstanceOf(TandemApiError);
    expect((disconnectDenied as TandemApiError).status).toBe(403);

    const initialMirror = await adminRepo.githubMirror();
    expect(typeof initialMirror.appConfigured).toBe("boolean");
    expect(initialMirror.config).toBeUndefined();

    const configuredMirror = await adminRepo.setGithubMirror({
      owner: "laulauland",
      repo: "tandem-demo",
      bookmarks: ["main"],
    });
    expect(configuredMirror.config?.owner).toBe("laulauland");
    expect(configuredMirror.config?.repo).toBe("tandem-demo");
    expect(configuredMirror.config?.bookmarks).toEqual(["main"]);
    expect(configuredMirror.config?.enabled).toBe(true);

    const fetchedMirror = await adminRepo.githubMirror();
    expect(typeof fetchedMirror.appConfigured).toBe("boolean");
    expect(fetchedMirror.config?.owner).toBe("laulauland");
    expect(fetchedMirror.config?.repo).toBe("tandem-demo");
    expect(fetchedMirror.config?.bookmarks).toEqual(["main"]);
    expect(fetchedMirror.config?.enabled).toBe(true);

    for (const attempt of [
      () =>
        readonlyRepo.setGithubMirror({
          owner: "laulauland",
          repo: "tandem-demo",
          bookmarks: ["main"],
        }),
      () => readonlyRepo.deleteGithubMirror(),
      () => readonlyRepo.syncGithubMirror({ force: false }),
    ]) {
      let mirrorDenied: unknown = null;
      try {
        await attempt();
      } catch (error) {
        mirrorDenied = error;
      }
      expect(mirrorDenied).toBeInstanceOf(TandemApiError);
      expect((mirrorDenied as TandemApiError).status).toBe(403);
    }

    await adminRepo.deleteGithubMirror();
    const clearedMirror = await adminRepo.githubMirror();
    expect(typeof clearedMirror.appConfigured).toBe("boolean");
    expect(clearedMirror.config).toBeUndefined();

    const exportedBundle = await adminRepo.exportGitBundle();
    expect(exportedBundle.length).toBeGreaterThan(0);
    expect(
      new TextDecoder().decode(exportedBundle.subarray(0, 16)),
    ).toBe("# v2 git bundle\n");
    const clonedImport = await admin.importGitBundle(
      "monorepo-copy",
      exportedBundle,
      { branch: "main" },
    );
    expect(clonedImport.repo.name).toBe("monorepo-copy");
    expect(
      await admin.repo("monorepo-copy").readFileText("hello.txt", "main"),
    ).toBe(textA);
    await admin.deleteRepo("monorepo-copy", { purge: true });
    expect(
      (await admin.listRepos()).some((repo) => repo.name === "monorepo-copy"),
    ).toBe(false);

    controller.abort();
    await eventsTask;
    expect(streamError).toBeNull();

    await admin.deleteRepo("monorepo", { purge: true });
    expect((await admin.listRepos()).some((repo) => repo.name === "monorepo")).toBe(
      false,
    );
  },
  30_000,
);
