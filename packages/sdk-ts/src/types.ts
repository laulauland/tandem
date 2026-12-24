//! TypeScript mirrors of the forge protocol DTOs in `crates/protocol/src/forge.rs`.
//! All JSON field names are camelCase.

// ─── Identity and repository catalog ────────────────────────────────────────

export type ForgeRole = "readonly" | "workspace" | "admin";

export interface ForgeGrant {
  role: ForgeRole;
  repos: string[];
  workspace?: string;
  statusWrite?: boolean;
}

export interface WhoAmIResponse {
  identity: string;
  nodeName: string | null;
  authMode: string;
  role: ForgeRole;
  workspace: string | null;
  repos: string[];
  grants: ForgeGrant[];
  canWriteChecks: boolean;
}

export interface RepoSummary {
  name: string;
  description: string | null;
  createdAt: number;
}

export interface ListReposResponse {
  repos: RepoSummary[];
}

export interface CreateRepoRequest {
  name: string;
  description?: string | null;
}

export interface ImportLocalGitRequest {
  path: string;
  branch?: string | null;
}

export interface ImportLocalGitResponse {
  repo: RepoSummary;
  importedBookmarks: string[];
  headCommitId: string | null;
}

// ─── Object fetch / tree / history DTOs ─────────────────────────────────────

export interface CommitSummary {
  commitId: string;
  changeId: string;
  parents: string[];
  description: string;
  authorName: string;
  authorEmail: string;
  authorTimestamp: number;
  committerTimestamp: number;
  bookmarks: string[];
  workspaces: string[];
  hasConflict: boolean;
  isEmpty: boolean;
}

export interface LogResponse {
  commits: CommitSummary[];
}

export type DiffFileStatus = "added" | "modified" | "removed" | "conflict";

export interface DiffFileEntry {
  path: string;
  status: DiffFileStatus;
  oldId?: string;
  newId?: string;
  patch?: string;
  binary: boolean;
}

export interface DiffResponse {
  fromCommitId: string;
  toCommitId: string;
  files: DiffFileEntry[];
}

export type TreeEntryKind = "file" | "symlink" | "conflict";

export interface TreeEntry {
  path: string;
  kind: TreeEntryKind;
  id?: string;
  executable: boolean;
  conflict: boolean;
}

export interface TreeListResponse {
  commitId: string;
  changeId: string;
  treeId: string;
  entries: TreeEntry[];
}

export interface SearchMatch {
  path: string;
  lineNumber: number;
  line: string;
}

export interface SearchResponse {
  commitId: string;
  query: string;
  matches: SearchMatch[];
  truncated: boolean;
}

export interface BookmarkSummary {
  name: string;
  commitIds: string[];
  isConflicted: boolean;
}

export interface ListBookmarksResponse {
  bookmarks: BookmarkSummary[];
}

export interface WorkspaceSummary {
  name: string;
  commitId: string;
  changeId: string;
  baseCommitId?: string;
  shardVersion?: number;
  description: string;
  sparsePaths: string[];
  hasConflict: boolean;
  sharded: boolean;
  updatedAt?: number;
}

export interface ListWorkspacesResponse {
  workspaces: WorkspaceSummary[];
}

// ─── Mutation DTOs ──────────────────────────────────────────────────────────

export type FileChangeAction = "upsert" | "delete" | "symlink";

export interface FileChange {
  path: string;
  action: FileChangeAction;
  contentBase64?: string;
  fileId?: string;
  executable?: boolean;
  symlinkTarget?: string;
}

export interface SnapshotRequest {
  expectedVersion?: number;
  baseRev?: string;
  description?: string;
  sparsePaths?: string[];
  changes: FileChange[];
}

export interface SnapshotResponse {
  workspace: string;
  commitId: string;
  changeId: string;
  baseCommitId: string;
  shardVersion: number;
  hasConflict: boolean;
}

export interface NewCommitRequest {
  expectedVersion?: number;
  parents?: string[];
  description?: string;
}

export interface DescribeRequest {
  expectedVersion?: number;
  description: string;
}

export interface SquashRequest {
  expectedVersion?: number;
  description?: string;
}

export interface RebaseRequest {
  expectedVersion?: number;
  destination: string;
}

export interface SetBookmarkRequest {
  rev: string;
}

export interface LandRequest {
  /** Every commit of this revision that the target lacks lands with it. */
  source: string;
  targetBookmark?: string;
  /** Land even if the landed tip has conflicts. */
  allowConflicts?: boolean;
  /** Description for the landed tip only. */
  message?: string;
}

export interface LandResponse {
  landedCommitId: string;
  changeId: string;
  targetBookmark: string;
  previousCommitId?: string;
  headVersion: number;
  hasConflict: boolean;
  conflictedPaths: string[];
}

export interface LandConflictBody {
  error: string;
  conflictedPaths: string[];
}

// ─── CI checks ──────────────────────────────────────────────────────────────

export type CheckStatus =
  | "queued"
  | "running"
  | "passed"
  | "failed"
  | "cancelled";

export interface CheckRun {
  name: string;
  changeId: string;
  commitId: string;
  status: CheckStatus;
  summary?: string;
  url?: string;
  reporter: string;
  updatedAt: number;
  durationMs?: number;
}

export interface ReportCheckRequest {
  name: string;
  changeId: string;
  commitId: string;
  status: CheckStatus;
  summary?: string;
  url?: string;
  durationMs?: number;
}

export interface ListChecksResponse {
  checks: CheckRun[];
}

// ─── Storage v2 ─────────────────────────────────────────────────────────────

export interface StorageStatsResponse {
  backend: string;
  location: string;
  checkpointLoaded: boolean;
  checkpointId?: string;
  segmentCount: number;
  indexedObjects: number;
  replayedEntries: number;
  nvmeCacheUsedBytes: number;
  nvmeCacheMaxBytes: number;
  nvmeCacheEntries: number;
  nvmeCacheHits: number;
  nvmeCacheMisses: number;
  nvmeCacheEvictions: number;
}

export interface CompactRequest {
  gc?: boolean;
}

export interface CompactResponse {
  checkpointId: string;
  newSegmentIds: string[];
  packedObjects: number;
  packedRawBytes: number;
  packedCompressedBytes: number;
  liveSegments: number;
  sweptWalEntries: number;
  sweptSegments: number;
  sweptCheckpoints: number;
  /** Set when the checkpoint is in place but not all garbage could be deleted. */
  sweepError?: string;
}

// ─── GitHub push mirror ─────────────────────────────────────────────────────

export type MirrorSyncState = "idle" | "synced" | "error";

export interface GitHubMirrorConfig {
  owner: string;
  repo: string;
  installationId?: number;
  bookmarks: string[];
  force: boolean;
  enabled: boolean;
  updatedAt: number;
}

export interface SetGitHubMirrorRequest {
  owner: string;
  repo: string;
  installationId?: number;
  bookmarks?: string[];
  force?: boolean;
  enabled?: boolean;
}

export interface MirrorSyncStatus {
  state: MirrorSyncState;
  lastAttemptAt?: number;
  lastSuccessAt?: number;
  lastError?: string;
  pushedRefs: Record<string, string>;
}

export interface GitHubMirrorResponse {
  appConfigured: boolean;
  config?: GitHubMirrorConfig;
  status?: MirrorSyncStatus;
}

export interface MirrorSyncRequest {
  force?: boolean;
}

export interface MirrorSyncResponse {
  pushedRefs: Record<string, string>;
  skipped: boolean;
  status: MirrorSyncStatus;
}

export type GitHubAppSource = "none" | "env" | "manifest";

export interface GitHubAppStatusResponse {
  configured: boolean;
  source: GitHubAppSource;
  appId?: number;
  slug?: string;
  name?: string;
  htmlUrl?: string;
  installUrl?: string;
  defaultInstallationId?: number;
  setupUrl?: string;
}

export interface ImportGitHubRequest {
  owner: string;
  repo: string;
  branch?: string;
  installationId?: number;
  mirror?: boolean;
  bookmarks?: string[];
  force?: boolean;
}

export interface ImportGitHubResponse {
  repo: RepoSummary;
  importedBookmarks: string[];
  headCommitId: string | null;
  mirror?: GitHubMirrorConfig;
}

// ─── Events ─────────────────────────────────────────────────────────────────

export type ForgeEvent =
  | { kind: "headsUpdated"; version: number }
  | {
      kind: "workspaceUpdated";
      workspace: string;
      commitId: string;
      changeId: string;
      shardVersion: number;
    }
  | {
      kind: "repoLanded";
      targetBookmark: string;
      landedCommitId: string;
      changeId: string;
      headVersion: number;
    }
  | { kind: "checkUpdated"; check: CheckRun };
