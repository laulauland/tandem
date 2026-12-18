# WAL and reliability

This document owns Tandem's durability contract. [ARCHITECTURE.md](../ARCHITECTURE.md)
owns component boundaries; [operations.md](operations.md) owns operator
procedures.

## Durable state

The bucket is the source of truth for published work:

- Each non-root operation has one immutable WAL entry keyed by operation ID.
  The entry contains its parent IDs, operation, view, and a set of
  content-addressed records. New entries are written as zstd-compressed WAL v2
  frames; decoders remain backward-compatible with uncompressed v1 frames.
- One mutable index at `index/heads.json` contains the versioned operation-head
  set and repository workspace pointers. Its update is compare-and-swap when
  the object store supports it.
- Storage v2 adds a compare-and-swapped manifest at `manifest/v2.json`, an
  immutable zstd checkpoint at `checkpoints/<id>.chk`, and immutable zstd CAS
  segments at `segments/<id>.seg`. The manifest names the active checkpoint and
  live segments; the checkpoint carries the object-to-segment index, jj index
  files, and head operation/view records.
- Private workspace state is sharded: `workspaces/<name>.json` is a
  versioned per-workspace pointer and `shards/<commit_hex>` is the immutable
  WAL-framed commit bundle it references. These saves do not update the global
  operation-head index.
- The server's colocated jj/Git repository, local metadata sidecar, and bounded
  NVMe LRU object cache are materializations. They may lag the bucket during a
  crash and must never be treated as more durable than it.

The WAL framing is independent of the HTTP representation because stored
history must outlive a transport implementation. Decoders reject bad magic,
truncation, trailing bytes, unknown record kinds, and hostile length claims.

## Storage v2 formats

A WAL v2 frame is the v2 magic, a 16-byte BLAKE2b-128 checksum of the
uncompressed v1 payload, a big-endian 32-bit uncompressed length, and a zstd
payload. The length is bounded before decompression and must match the decoded
size; the checksum is verified before the v1 record decoder runs. Decoding
accepts both v1 and v2 frames, so older bucket entries replay unchanged.

A CAS segment (`TDMSEG\0\x01`) stores content-addressed records sorted by
`(kind, id)` so lookups use binary search. Each entry has its own zstd payload,
raw length, and BLAKE2b-128 checksum; the segment index is also zstd-compressed
with its own checksum and bounds. The segment ID is the BLAKE2b-256 hash of the
whole segment. Readers reject bad magic, truncation, overlapping or out-of-order
entries, trailing bytes, decompression-length mismatches, and checksum
failures.

The local NVMe cache stores unpacked objects in the disposable repository cache
bounded by `TANDEM_NVME_CACHE_MAX_BYTES` (2 GiB by default) with LRU eviction and
its own BLAKE2b-128 file checksum. An object is cached only after its segment
checksum verifies. Losing or wiping this cache changes performance, not durable
state or correctness.

## Publish ordering and acknowledgement

After the expected version and publish scope are validated, one head update
crosses these boundaries in order:

1. Ensure missing operation ancestry has WAL entries, parent before child.
2. Write the proposed operation's immutable WAL entry (a zstd WAL v2 frame),
   including its view and the currently staged blobs.
3. Compute the prospective head set and commit it, with workspace pointers, to
   the bucket index using the observed index version.
4. Apply the operation-head update to jj's local op-heads store.
5. Reconcile concurrent heads through jj, repair interrupted-clone pointers,
   and write the local metadata sidecar.
6. If reconciliation derived a new operation, make that operation durable and
   best-effort mirror the settled head set into the index.
7. Notify watchers and acknowledge the request.

Steps 1–3 are the durable commit. Step 4 is the last operation allowed to fail
the request. Once the operation is durable and locally applied, later cleanup
must degrade to a state already known to be durable; returning an error then
would make the client repeat an operation that already landed and could create
divergent commits for one change ID.

An acknowledgement promises that every object reachable from the acknowledged
head set can be recovered from the bucket. It does not promise that every
object ever uploaded has been published: uploads staged in memory belong to no
successful operation until a head update carries them.

## Blob attribution

The client may buffer files until a dependent tree or commit is written. The
buffer has bounded bytes and item count; a file larger than its budget uses the
ordinary single-object upload. A buffered file is readable in its originating
backend, but returning its ID is not a durability acknowledgement. Dropping the
client before publishing can discard those unacknowledged bytes.

The client sends a complete batch before sending dependent objects. A partial
failure, lost response, or mismatched ID or file bytes leaves the buffered
batch intact and fails the dependent write. A later attempt may resend the
same files; only a fully validated response releases the buffer and populates
the immutable read cache. This changes upload timing, not the index commit
point or the acknowledgement guarantee.

Backend objects, operations, and heads travel through separate jj store
connections, so the server has no trustworthy per-client session with which to
say which upload belongs to which operation. A WAL entry therefore carries
"objects received since the last publish," not "objects introduced by this
operation."

This loose attribution is intentional and safe because objects are
content-addressed. Under concurrency one agent's entry may carry another
agent's not-yet-published blob; replaying or storing it twice is harmless. The
required relationship is reachability before acknowledgement, not one-to-one
ownership.

The staging buffer deduplicates IDs, warns as it grows, and eventually applies
backpressure rather than risking an unbounded server process. Drained objects
remain charged against its limit until the index commits. A WAL entry alone
does not release them: after an index conflict or write failure, that entry
may remain outside every indexed head's ancestry. Every pre-commit exit restores
the drained objects ahead of newer uploads, so another workspace can publish
without depending on the failed caller's retry. Identical uploads consume no
extra capacity while the original bytes are pending or held by a publish.

When a publish is retried after its immutable entry already exists, staged
objects remain for the next fresh publish instead of being discarded into an
entry that cannot be overwritten. A successful index commit releases only the
batch written by that attempt; distinct uploads received during it remain
staged. Duplicate retries of records in the committed batch need no further
publication.

## CAS and concurrent writers

The client publishes against the version it read. A stale version or bucket
index conflict is a normal concurrency result, not storage failure: the server
adopts any newer durable index it can replay and reports the current state. The
client op-heads adapter then retries the same operation against the refreshed
version; it does not rerun the jj transaction. No writer may replace the head
set with only its own head.

Head reads never reconcile. Reconciliation during a read previously moved the
version inside a client command, causing a needless transaction retry and the
possibility of divergent change IDs. Mutation is confined to the write path.

## Sharded workspace state

Server-evaluated workspace mutations write an immutable `shards/<commit_hex>`
bundle before compare-and-swapping the versioned `workspaces/<name>.json`
pointer. The bundle is a WAL-framed set of content-addressed records, so
replaying it is idempotent and verifies that each object hashes to its recorded
ID. A crash can leave an unreferenced shard, which is harmless; recovery scans
workspace pointers and replays each referenced shard chain. A pointer naming a
missing or corrupt shard is a hard recovery failure.

Per-workspace locks serialize mutations for one workspace identity. Private
workspace saves never touch global `index/heads.json`, while landing onto a
shared bookmark or updating a bookmark remains a repository-level operation
that publishes through the WAL and index commit path.

## Checkpoints and O(1) cold recovery

A Storage v2 checkpoint is a zstd-compressed JSON payload containing the durable
bucket index version, operation heads, workspace pointers, object-to-segment
index, jj index files, and the head operation/view bytes. `manifest/v2.json`
names the checkpoint and live segments and is updated by compare-and-swap after
the checkpoint and any new segment are durable.

On a cold boot with a manifest, restoration installs the object index and live
segments, writes the jj index files and head operation/view records, sets the
exact checkpoint operation heads, and records the checkpoint version. The
current bucket index is then adopted: heads already restored locally need no WAL
replay, and any post-checkpoint head walks WAL ancestry only until it reaches an
operation present locally. Thus a clean checkpoint boot replays only the
post-checkpoint WAL delta rather than full operation history. Without a
manifest, the server falls back to the full WAL ancestry walk.

## Compaction and garbage collection

`td repo compact [--gc]` (through `POST /api/compact`, requiring admin
authority) compacts reachable state and optionally sweeps garbage:

1. **Mark:** compute reachability from the durable roots: the bucket index's
   current operation heads and all operation ancestry, view references
   (workspaces, bookmarks, tags, remote/Git refs), workspace shard pointers in
   the bucket and in memory, bookmarks, and the existing manifest. Pack any
   reachable object missing from live segments into a new immutable zstd
   segment.
2. **Publish checkpoint and manifest:** write a new zstd checkpoint and then
   compare-and-swap the manifest naming that checkpoint and all live segments.
   The manifest update is the mark publication point.
3. **Sweep (only with `--gc`):** after the manifest is durable, delete segments
   not named by the live manifest, checkpoints other than the active one, and
   WAL entries not named by the current index operation heads. New objects stay
   reachable through the checkpoint/segments before any sweep can remove old
   copies.

Because marking precedes sweeping, an interrupted compaction leaves either
unreferenced immutable objects (harmless) or the old and new durable sets; it
never deletes a reachable object. External bucket lifecycle expiration remains
unsafe because it does not participate in this mark-before-sweep protocol.

## Crash windows

| Stop point | Durable state | Recovery consequence |
| --- | --- | --- |
| Before WAL write | Nothing from this attempt | Client may retry the whole transaction |
| After WAL write | Entry exists; index still names old heads | Unreferenced entry is harmless; retry reuses it |
| After workspace shard write | Shard exists; pointer names old commit | Unreferenced shard is harmless; retry reuses it |
| After index or pointer write | Bucket names new state; local repo may not | Startup adopts the index or recovers shard chains before serving |
| After local apply | Local jj heads moved; sidecar may lag | Startup adopts the bucket version and repairs metadata |
| After metadata write | Publish landed; derived reconciliation may be absent | The indexed head set remains valid and the next publish can settle it |
| During compaction before manifest | New segment/checkpoint exists; old manifest still roots live set | Unreferenced immutable objects remain; old checkpoint and segments still recover |
| During GC after manifest | New manifest is durable; some stale objects may remain | Startup recovers from the new checkpoint and live segments; sweep can resume |

The deterministic simulation exercises every boundary. Its closing phase
destroys the server materialization and verifies the same bytes from the bucket
alone, which prevents a locally readable but non-durable object from hiding.

## Replay and startup recovery

Startup reads the local metadata and bucket index before serving:

- On a cold materialization with a Storage v2 manifest, it restores the
  checkpoint (object index, live segments, jj index files, head operation/view
  records, and exact operation heads), retires only synthetic init heads minted
  by that boot, and then adopts the current index. Heads restored by the
  checkpoint need no WAL replay; only post-checkpoint WAL entries replay.
- Without a checkpoint manifest, a cold materialization walks every indexed
  head's ancestry, applies parents before children, retires only the synthetic
  init heads created by that boot, then records the bucket version.
- Before jj initialization begins, the cache records an initialization intent.
  It then records the exact synthetic init heads before replay. A restart
  discards a cache whose initialization intent remains, while an interrupted
  replay retains the recorded identities until those heads are retired. This
  prevents a local initializer from being reconciled into durable history.
- On a warm restart with a newer bucket version, it replays only the missing
  ancestry or post-checkpoint delta.
- If local metadata is newer than the bucket index, it republishes local heads.
  This supports a pre-index crash or a newly attached bucket, but it is not a
  full historical backfill for an existing repository.
- Sharded workspace recovery lists `workspaces/*.json`, verifies each referenced
  `shards/<commit_hex>` chain, and restores the workspace pointer map.
- Replay writes are idempotent: stored content is addressed by hash, operations
  have stable IDs, and making an existing operation a head is a no-op.

Before replay trusts an entry's ancestry or writes its records, it verifies
that the bucket key, operation header, operation record, and semantic jj
operation hash agree. The ordered parent list must match that operation.
Records must contain only blobs followed by exactly one view and one operation;
the view record and its semantic hash must match the operation's view ID.
These are jj content hashes, not hashes of the protobuf encoding.

Writing the operation last is also the replay completion boundary. An operation
file lets a later boot stop walking that ancestry, so an entry with an early
operation record must fail before it writes anything. Retrying recovery over a
partially rebuilt disk cannot skip that corrupt entry. Malformed operation or
view data fails recovery instead of being accepted under a claimed ID.

An index version is adopted only after every named non-root head's operation
and view have been verified locally, including heads whose markers already
existed. The synthetic root requires only its head marker.
The head set must be nonempty and use canonical operation IDs of jj's full
length; abbreviated zero IDs are not accepted as the synthetic root.
Adopting a version without its heads would allow the next writer to pass CAS
while silently dropping history.

## Recovery limits and retention

- A consistent bucket recovery point needs the head index, active checkpoint
  manifest and checkpoint, live segments, post-checkpoint WAL entries, and
  workspace shard metadata/bundles together. Copying only the index creates
  unreplayable heads; copying only WAL entries loses the current authority;
  copying the index and manifest without the named checkpoint or segments
  leaves objects unreachable.
- Pointing an established repo at an empty bucket does not backfill its entire
  history. Migrate or seed durable storage with a separately designed and
  verified procedure.
- Workspace uploads that have not reached a successful publish live only in
  the server process and remain the client's responsibility to retry.
- Corrupt or missing WAL ancestry, a missing/corrupt checkpoint or live segment,
  or a workspace pointer naming a missing shard is a hard recovery failure.
  Preserve the bucket and logs before attempting repair.
- Compaction and mark-before-sweep garbage collection are implemented through
  `td repo compact [--gc]` (`POST /api/compact`). GC retains objects reachable
  from `index/heads.json`, sharded workspaces, bookmarks and other view
  references, and the active manifest, and sweeps only after the new manifest
  is durable. Bucket lifecycle expiration remains unsafe because it bypasses
  these roots and the mark-before-sweep protocol; operators should use Tandem's
  compaction GC instead.

The executable evidence for these claims is routed in
[testing.md](testing.md#reliability-coverage).
