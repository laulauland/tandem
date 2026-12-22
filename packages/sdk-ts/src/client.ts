import { parseSseStream } from "./sse.ts";
import type {
  BookmarkSummary,
  CheckRun,
  CompactRequest,
  CompactResponse,
  CreateRepoRequest,
  DescribeRequest,
  DiffResponse,
  ForgeEvent,
  GitHubAppStatusResponse,
  GitHubMirrorResponse,
  ImportGitHubRequest,
  ImportGitHubResponse,
  ImportLocalGitRequest,
  ImportLocalGitResponse,
  LandRequest,
  LandResponse,
  ListBookmarksResponse,
  ListChecksResponse,
  ListReposResponse,
  ListWorkspacesResponse,
  LogResponse,
  MirrorSyncRequest,
  MirrorSyncResponse,
  NewCommitRequest,
  RebaseRequest,
  RepoSummary,
  ReportCheckRequest,
  SearchResponse,
  SetBookmarkRequest,
  SetGitHubMirrorRequest,
  SnapshotRequest,
  SnapshotResponse,
  SquashRequest,
  StorageStatsResponse,
  TreeListResponse,
  WhoAmIResponse,
  WorkspaceSummary,
} from "./types.ts";

export interface TandemClientOptions {
  baseUrl: string;
  asIdentity?: string;
  fetch?: typeof globalThis.fetch;
  singleRepo?: boolean;
}

export interface ReadFileResult {
  commitId: string;
  fileId: string;
  executable: boolean;
  data: Uint8Array;
}

export class TandemApiError extends Error {
  readonly status: number;
  readonly conflictedPaths?: string[];

  constructor(message: string, status: number, conflictedPaths?: string[]) {
    super(message);
    this.name = "TandemApiError";
    this.status = status;
    this.conflictedPaths = conflictedPaths;
  }
}

type QueryScalar = string | number | boolean | undefined | null;
type QueryValue = QueryScalar | readonly QueryScalar[];
type QueryParams = Record<string, QueryValue>;

interface RequestOptions {
  query?: QueryParams;
  body?: unknown;
  signal?: AbortSignal;
  accept?: string;
}

const BASE64_ALPHABET =
  "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/**
 * Encode arbitrary bytes as standard padded base64 without relying on
 * Latin1-only `btoa`.
 */
export function bytesToBase64(bytes: Uint8Array): string {
  let output = "";
  for (let index = 0; index < bytes.length; index += 3) {
    const first = bytes[index] ?? 0;
    const hasSecond = index + 1 < bytes.length;
    const hasThird = index + 2 < bytes.length;
    const second = hasSecond ? (bytes[index + 1] ?? 0) : 0;
    const third = hasThird ? (bytes[index + 2] ?? 0) : 0;

    output += BASE64_ALPHABET[first >> 2] ?? "";
    output += BASE64_ALPHABET[((first & 0x03) << 4) | (second >> 4)] ?? "";
    output += hasSecond
      ? (BASE64_ALPHABET[((second & 0x0f) << 2) | (third >> 6)] ?? "")
      : "=";
    output += hasThird ? (BASE64_ALPHABET[third & 0x3f] ?? "") : "=";
  }
  return output;
}

/** UTF-8 encode text and then base64 encode the resulting bytes. */
export function textToBase64(text: string): string {
  return bytesToBase64(new TextEncoder().encode(text));
}

function appendQuery(url: string, query?: QueryParams): string {
  if (query === undefined) {
    return url;
  }
  const params = new URLSearchParams();
  for (const [key, rawValue] of Object.entries(query)) {
    if (rawValue === undefined || rawValue === null) {
      continue;
    }
    if (typeof rawValue === "object") {
      for (const item of rawValue) {
        if (item === undefined || item === null) {
          continue;
        }
        params.append(key, String(item));
      }
    } else {
      params.append(key, String(rawValue));
    }
  }
  const serialized = params.toString();
  return serialized.length > 0 ? `${url}?${serialized}` : url;
}

function encodePathSegments(value: string): string {
  return value
    .split("/")
    .filter((segment) => segment.length > 0)
    .map((segment) => encodeURIComponent(segment))
    .join("/");
}

function isAbortError(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    "name" in error &&
    (error as { name?: unknown }).name === "AbortError"
  );
}

function parseBooleanHeader(value: string | null): boolean {
  if (value === null) {
    return false;
  }
  const normalized = value.trim().toLowerCase();
  return normalized === "true" || normalized === "1";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

class ApiTransport {
  readonly baseUrl: string;
  private readonly asIdentity: string | undefined;
  private readonly fetchImpl: typeof globalThis.fetch;

  constructor(
    baseUrl: string,
    asIdentity: string | undefined,
    fetchImpl: typeof globalThis.fetch,
  ) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    const trimmedIdentity = asIdentity?.trim();
    this.asIdentity =
      trimmedIdentity !== undefined && trimmedIdentity.length > 0
        ? trimmedIdentity
        : undefined;
    this.fetchImpl = fetchImpl;
  }

  withBase(baseUrl: string): ApiTransport {
    return new ApiTransport(baseUrl, this.asIdentity, this.fetchImpl);
  }

  private headers(
    accept = "application/json",
    includeJsonBody = false,
  ): Record<string, string> {
    const headers: Record<string, string> = { Accept: accept };
    if (includeJsonBody) {
      headers["Content-Type"] = "application/json";
    }
    if (this.asIdentity !== undefined) {
      headers["X-Tandem-As"] = this.asIdentity;
    }
    return headers;
  }

  private async fail(response: Response): Promise<never> {
    let raw = "";
    try {
      raw = await response.text();
    } catch {
      // The response body may already be unreadable.
    }
    let message = raw.trim();
    let conflictedPaths: string[] | undefined;
    if (message.length > 0) {
      try {
        const parsed: unknown = JSON.parse(message);
        if (isRecord(parsed)) {
          if (typeof parsed.error === "string") {
            message = parsed.error;
          }
          if (Array.isArray(parsed.conflictedPaths)) {
            conflictedPaths = parsed.conflictedPaths.filter(
              (path): path is string => typeof path === "string",
            );
          }
        }
      } catch {
        // Keep the plain-text error body.
      }
    }
    if (message.length === 0) {
      message = `HTTP ${response.status}${
        response.statusText.length > 0 ? ` ${response.statusText}` : ""
      }`;
    }
    throw new TandemApiError(message, response.status, conflictedPaths);
  }

  async request<T>(
    method: string,
    path: string,
    options: RequestOptions = {},
  ): Promise<T> {
    const url = appendQuery(`${this.baseUrl}${path}`, options.query);
    const hasBody = options.body !== undefined;
    const init: RequestInit = {
      method,
      headers: this.headers(options.accept, hasBody),
    };
    if (options.signal !== undefined) {
      init.signal = options.signal;
    }
    if (hasBody) {
      init.body = JSON.stringify(options.body);
    }
    const response = await this.fetchImpl(url, init);
    if (!response.ok) {
      await this.fail(response);
    }
    if (response.status === 204) {
      return undefined as T;
    }
    const text = await response.text();
    if (text.length === 0) {
      return undefined as T;
    }
    return JSON.parse(text) as T;
  }

  async requestVoid(
    method: string,
    path: string,
    options: RequestOptions = {},
  ): Promise<void> {
    const url = appendQuery(`${this.baseUrl}${path}`, options.query);
    const hasBody = options.body !== undefined;
    const init: RequestInit = {
      method,
      headers: this.headers(options.accept, hasBody),
    };
    if (options.signal !== undefined) {
      init.signal = options.signal;
    }
    if (hasBody) {
      init.body = JSON.stringify(options.body);
    }
    const response = await this.fetchImpl(url, init);
    if (!response.ok) {
      await this.fail(response);
    }
    try {
      await response.arrayBuffer();
    } catch {
      // An empty response body is expected for most void endpoints.
    }
  }

  async readFile(path: string, rev?: string): Promise<ReadFileResult> {
    const url = appendQuery(
      `${this.baseUrl}${path}`,
      rev !== undefined ? { rev } : undefined,
    );
    const init: RequestInit = {
      method: "GET",
      headers: this.headers("application/octet-stream"),
    };
    const response = await this.fetchImpl(url, init);
    if (!response.ok) {
      await this.fail(response);
    }
    const data = new Uint8Array(await response.arrayBuffer());
    return {
      commitId: response.headers.get("Tandem-Commit-Id") ?? "",
      fileId: response.headers.get("Tandem-File-Id") ?? "",
      executable: parseBooleanHeader(
        response.headers.get("Tandem-Executable"),
      ),
      data,
    };
  }

  openEventStream(signal?: AbortSignal): Promise<Response> {
    const init: RequestInit = {
      method: "GET",
      headers: this.headers("text/event-stream"),
    };
    if (signal !== undefined) {
      init.signal = signal;
    }
    return this.fetchImpl(`${this.baseUrl}/api/events`, init);
  }

  binaryHeaders(contentType?: string): Record<string, string> {
    const headers: Record<string, string> = { Accept: "application/json" };
    if (contentType !== undefined) {
      headers["Content-Type"] = contentType;
    }
    if (this.asIdentity !== undefined) {
      headers["X-Tandem-As"] = this.asIdentity;
    }
    return headers;
  }

  rawFetch(url: string, init: RequestInit): Promise<Response> {
    return this.fetchImpl(url, init);
  }

  async exportGitBundle(
    options: { rev?: string; branch?: string } = {},
  ): Promise<Uint8Array> {
    const url = appendQuery(`${this.baseUrl}/api/export/git-bundle`, {
      rev: options.rev,
      branch: options.branch,
    });
    const response = await this.fetchImpl(url, {
      method: "GET",
      headers: this.headers("application/octet-stream"),
    });
    if (!response.ok) {
      await this.fail(response);
    }
    return new Uint8Array(await response.arrayBuffer());
  }

  async failResponse(response: Response): Promise<never> {
    return this.fail(response);
  }
}

export class TandemClient {
  private readonly transport: ApiTransport;
  private readonly singleRepo: boolean;

  constructor(options: TandemClientOptions) {
    const fetchOption = options.fetch;
    const fetchImpl: typeof globalThis.fetch = fetchOption
      ? (input, init) => fetchOption(input, init)
      : (input, init) => globalThis.fetch(input, init);
    this.transport = new ApiTransport(
      options.baseUrl,
      options.asIdentity,
      fetchImpl,
    );
    this.singleRepo = options.singleRepo ?? false;
  }

  whoami(): Promise<WhoAmIResponse> {
    return this.transport.request<WhoAmIResponse>("GET", "/api/whoami");
  }

  async listRepos(): Promise<RepoSummary[]> {
    const response = await this.transport.request<ListReposResponse>(
      "GET",
      "/api/repos",
    );
    return response.repos;
  }

  createRepo(
    name: string,
    description?: string | null,
  ): Promise<RepoSummary> {
    const body: CreateRepoRequest = { name };
    if (description !== undefined) {
      body.description = description;
    }
    return this.transport.request<RepoSummary>("POST", "/api/repos", {
      body,
    });
  }

  async deleteRepo(
    name: string,
    options: { purge?: boolean } = {},
  ): Promise<void> {
    await this.transport.requestVoid(
      "DELETE",
      `/api/repos/${encodeURIComponent(name)}`,
      { query: options.purge ? { purge: true } : undefined },
    );
  }

  importLocalGit(
    name: string,
    req: ImportLocalGitRequest,
  ): Promise<ImportLocalGitResponse> {
    return this.transport.request<ImportLocalGitResponse>(
      "POST",
      `/api/repos/${encodeURIComponent(name)}/import-local`,
      { body: req },
    );
  }

  async importGitBundle(
    name: string,
    bundle: Uint8Array,
    options: { branch?: string } = {},
  ): Promise<ImportLocalGitResponse> {
    const url = appendQuery(
      `${this.transport.baseUrl}/api/repos/${encodeURIComponent(name)}/import-bundle`,
      { branch: options.branch },
    );
    const body = new Uint8Array(bundle);
    const headers = this.transport.binaryHeaders("application/octet-stream");
    const response = await this.transport.rawFetch(url, {
      method: "POST",
      headers,
      body,
    });
    if (!response.ok) {
      await this.transport.failResponse(response);
    }
    return (await response.json()) as ImportLocalGitResponse;
  }

  importGithub(
    name: string,
    req: ImportGitHubRequest,
  ): Promise<ImportGitHubResponse> {
    return this.transport.request<ImportGitHubResponse>(
      "POST",
      `/api/repos/${encodeURIComponent(name)}/import-github`,
      { body: req },
    );
  }

  githubAppStatus(): Promise<GitHubAppStatusResponse> {
    return this.transport.request<GitHubAppStatusResponse>(
      "GET",
      "/api/github/app",
    );
  }

  async disconnectGithubApp(): Promise<void> {
    await this.transport.requestVoid("DELETE", "/api/github/app");
  }

  openApiSpec(): Promise<Record<string, unknown>> {
    return this.transport.request<Record<string, unknown>>(
      "GET",
      "/api/openapi.json",
    );
  }

  repo(name?: string): RepoClient {
    if (this.singleRepo || name === undefined) {
      return new RepoClient(this.transport);
    }
    return new RepoClient(
      this.transport.withBase(
        `${this.transport.baseUrl}/repos/${encodeURIComponent(name)}`,
      ),
    );
  }
}

export class RepoClient {
  private readonly transport: ApiTransport;

  constructor(transport: ApiTransport) {
    this.transport = transport;
  }

  log(
    options: { revset?: string; limit?: number } = {},
  ): Promise<LogResponse> {
    return this.transport.request<LogResponse>("GET", "/api/log", {
      query: { revset: options.revset, limit: options.limit },
    });
  }

  diff(options: {
    rev?: string;
    to?: string;
    from?: string;
    path?: string;
  } = {}): Promise<DiffResponse> {
    return this.transport.request<DiffResponse>("GET", "/api/diff", {
      query: {
        rev: options.rev,
        to: options.to,
        from: options.from,
        path: options.path,
      },
    });
  }

  tree(
    options: { rev?: string; path?: string; sparse?: string[] } = {},
  ): Promise<TreeListResponse> {
    return this.transport.request<TreeListResponse>("GET", "/api/tree", {
      query: {
        rev: options.rev,
        path: options.path,
        sparse: options.sparse,
      },
    });
  }

  readFile(path: string, rev?: string): Promise<ReadFileResult> {
    const encodedPath = encodePathSegments(path);
    return this.transport.readFile(`/api/files/${encodedPath}`, rev);
  }

  async readFileText(path: string, rev?: string): Promise<string> {
    const result = await this.readFile(path, rev);
    return new TextDecoder("utf-8").decode(result.data);
  }

  search(
    query: string,
    options: {
      rev?: string;
      path?: string;
      regex?: boolean;
      limit?: number;
    } = {},
  ): Promise<SearchResponse> {
    return this.transport.request<SearchResponse>("GET", "/api/search", {
      query: {
        q: query,
        rev: options.rev,
        path: options.path,
        regex: options.regex,
        limit: options.limit,
      },
    });
  }

  async workspaces(): Promise<WorkspaceSummary[]> {
    const response = await this.transport.request<ListWorkspacesResponse>(
      "GET",
      "/api/workspaces",
    );
    return response.workspaces;
  }

  workspace(name: string): Promise<WorkspaceSummary> {
    return this.transport.request<WorkspaceSummary>(
      "GET",
      `/api/workspaces/${encodeURIComponent(name)}`,
    );
  }

  snapshot(
    workspace: string,
    req: SnapshotRequest,
  ): Promise<SnapshotResponse> {
    return this.transport.request<SnapshotResponse>(
      "POST",
      `/api/workspaces/${encodeURIComponent(workspace)}/snapshot`,
      { body: req },
    );
  }

  newCommit(
    workspace: string,
    req: NewCommitRequest = {},
  ): Promise<SnapshotResponse> {
    return this.transport.request<SnapshotResponse>(
      "POST",
      `/api/workspaces/${encodeURIComponent(workspace)}/new`,
      { body: req },
    );
  }

  describe(
    workspace: string,
    req: DescribeRequest,
  ): Promise<SnapshotResponse> {
    return this.transport.request<SnapshotResponse>(
      "POST",
      `/api/workspaces/${encodeURIComponent(workspace)}/describe`,
      { body: req },
    );
  }

  squash(
    workspace: string,
    req: SquashRequest = {},
  ): Promise<SnapshotResponse> {
    return this.transport.request<SnapshotResponse>(
      "POST",
      `/api/workspaces/${encodeURIComponent(workspace)}/squash`,
      { body: req },
    );
  }

  rebase(
    workspace: string,
    req: RebaseRequest,
  ): Promise<SnapshotResponse> {
    return this.transport.request<SnapshotResponse>(
      "POST",
      `/api/workspaces/${encodeURIComponent(workspace)}/rebase`,
      { body: req },
    );
  }

  async bookmarks(): Promise<BookmarkSummary[]> {
    const response = await this.transport.request<ListBookmarksResponse>(
      "GET",
      "/api/bookmarks",
    );
    return response.bookmarks;
  }

  async setBookmark(name: string, rev: string): Promise<void> {
    const body: SetBookmarkRequest = { rev };
    await this.transport.requestVoid(
      "POST",
      `/api/bookmarks/${encodePathSegments(name)}`,
      { body },
    );
  }

  async deleteBookmark(name: string): Promise<void> {
    await this.transport.requestVoid(
      "DELETE",
      `/api/bookmarks/${encodePathSegments(name)}`,
    );
  }

  land(req: LandRequest): Promise<LandResponse> {
    return this.transport.request<LandResponse>("POST", "/api/land", {
      body: req,
    });
  }

  async checks(
    options: { changeId?: string; commitId?: string; rev?: string } = {},
  ): Promise<CheckRun[]> {
    const response = await this.transport.request<ListChecksResponse>(
      "GET",
      "/api/checks",
      {
        query: {
          change_id: options.changeId,
          commit_id: options.commitId,
          rev: options.rev,
        },
      },
    );
    return response.checks;
  }

  reportCheck(req: ReportCheckRequest): Promise<CheckRun> {
    return this.transport.request<CheckRun>("POST", "/api/checks", {
      body: req,
    });
  }

  storageStats(): Promise<StorageStatsResponse> {
    return this.transport.request<StorageStatsResponse>("GET", "/api/storage");
  }

  compact(req: CompactRequest = {}): Promise<CompactResponse> {
    return this.transport.request<CompactResponse>("POST", "/api/compact", {
      body: { gc: Boolean(req.gc) },
    });
  }

  githubMirror(): Promise<GitHubMirrorResponse> {
    return this.transport.request<GitHubMirrorResponse>(
      "GET",
      "/api/mirror/github",
    );
  }

  setGithubMirror(
    req: SetGitHubMirrorRequest,
  ): Promise<GitHubMirrorResponse> {
    return this.transport.request<GitHubMirrorResponse>(
      "PUT",
      "/api/mirror/github",
      { body: req },
    );
  }

  async deleteGithubMirror(): Promise<void> {
    await this.transport.requestVoid("DELETE", "/api/mirror/github");
  }

  syncGithubMirror(
    req: MirrorSyncRequest = {},
  ): Promise<MirrorSyncResponse> {
    return this.transport.request<MirrorSyncResponse>(
      "POST",
      "/api/mirror/github/sync",
      { body: { force: Boolean(req.force) } },
    );
  }

  exportGitBundle(
    options: { rev?: string; branch?: string } = {},
  ): Promise<Uint8Array> {
    return this.transport.exportGitBundle(options);
  }

  events(signal?: AbortSignal): AsyncGenerator<ForgeEvent> {
    return this.iterateEvents(signal);
  }

  private async *iterateEvents(
    signal?: AbortSignal,
  ): AsyncGenerator<ForgeEvent> {
    if (signal?.aborted) {
      return;
    }
    let response: Response;
    try {
      response = await this.transport.openEventStream(signal);
    } catch (error) {
      if (signal?.aborted || isAbortError(error)) {
        return;
      }
      throw error;
    }
    if (!response.ok) {
      await this.transport.failResponse(response);
    }
    if (response.body === null) {
      return;
    }
    try {
      yield* parseSseStream(response.body, signal);
    } catch (error) {
      if (signal?.aborted || isAbortError(error)) {
        return;
      }
      throw error;
    }
  }
}
