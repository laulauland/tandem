import type { ForgeEvent } from "./types.ts";

type RecordValue = Record<string, unknown>;

function isRecord(value: unknown): value is RecordValue {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

const EVENT_NAME_TO_KIND: Record<string, ForgeEvent["kind"]> = {
  heads: "headsUpdated",
  headsUpdated: "headsUpdated",
  workspace_updated: "workspaceUpdated",
  workspaceUpdated: "workspaceUpdated",
  repo_landed: "repoLanded",
  repoLanded: "repoLanded",
  check_updated: "checkUpdated",
  checkUpdated: "checkUpdated",
};

function toForgeEvent(eventName: string, payload: unknown): ForgeEvent | null {
  if (!isRecord(payload)) return null;
  const kind = payload.kind !== undefined
    ? payload.kind
    : eventName === "" || eventName === "message"
      ? "headsUpdated"
      : EVENT_NAME_TO_KIND[eventName];

  if (typeof kind !== "string") return null;
  switch (kind) {
    case "headsUpdated":
      return isNumber(payload.version) ? { kind, version: payload.version } : null;
    case "workspaceUpdated":
      if (
        typeof payload.workspace !== "string" ||
        typeof payload.commitId !== "string" ||
        typeof payload.changeId !== "string" ||
        !isNumber(payload.shardVersion)
      ) return null;
      break;
    case "repoLanded":
      if (
        typeof payload.targetBookmark !== "string" ||
        typeof payload.landedCommitId !== "string" ||
        typeof payload.changeId !== "string" ||
        !isNumber(payload.headVersion)
      ) return null;
      break;
    case "checkUpdated": {
      const check = payload.check;
      if (
        !isRecord(check) ||
        typeof check.name !== "string" ||
        typeof check.changeId !== "string" ||
        typeof check.commitId !== "string" ||
        typeof check.reporter !== "string" ||
        !isNumber(check.updatedAt) ||
        typeof check.status !== "string" ||
        !["queued", "running", "passed", "failed", "cancelled"].includes(check.status)
      ) return null;
      break;
    }
    default:
      return null;
  }
  return { ...payload, kind } as ForgeEvent;
}

/**
 * Parse a `text/event-stream` body into normalized forge events.
 *
 * Legacy `event: heads` records carrying only `{ "version": N }` become
 * `{ kind: "headsUpdated", version: N }`. Records whose JSON already includes
 * a `kind` field pass through as the matching `ForgeEvent`.
 */
export async function* parseSseStream(
  stream: ReadableStream<Uint8Array>,
  signal?: AbortSignal,
): AsyncGenerator<ForgeEvent> {
  const reader = stream.getReader();

  if (signal?.aborted) {
    try {
      await reader.cancel(signal.reason);
    } catch {
      // The stream may already be closed.
    }
    try {
      reader.releaseLock();
    } catch {
      // Ignore an already-released reader.
    }
    return;
  }

  const decoder = new TextDecoder("utf-8");
  let buffer = "";
  let eventName = "";
  let dataLines: string[] = [];
  let finished = false;

  const onAbort = (): void => {
    void reader.cancel(signal?.reason).catch(() => {
      // Cancellation errors are not actionable for a closed stream.
    });
  };
  signal?.addEventListener("abort", onAbort, { once: true });

  const consumeLine = (line: string): ForgeEvent | null => {
    if (line === "") {
      const name = eventName;
      const lines = dataLines;
      eventName = "";
      dataLines = [];
      if (lines.length === 0) {
        return null;
      }
      const data = lines.join("\n");
      if (data.trim().length === 0) {
        return null;
      }
      let payload: unknown;
      try {
        payload = JSON.parse(data);
      } catch {
        return null;
      }
      return toForgeEvent(name, payload);
    }

    if (line.startsWith(":")) {
      return null;
    }

    const colon = line.indexOf(":");
    let field: string;
    let value: string;
    if (colon === -1) {
      field = line;
      value = "";
    } else {
      field = line.slice(0, colon);
      value = line.slice(colon + 1);
      if (value.startsWith(" ")) {
        value = value.slice(1);
      }
    }

    if (field === "event") {
      eventName = value;
    } else if (field === "data") {
      dataLines.push(value);
    }
    return null;
  };

  // CR ends a line immediately, even when the stream stays open. If the
  // next byte is LF (possibly in another chunk), it belongs to that CR.
  let afterCR = false;
  try {
    while (!signal?.aborted) {
      const { done, value } = await reader.read();
      if (done) {
        finished = true;
        break; // An event without a terminating blank line is incomplete.
      }
      const chunk = decoder.decode(value, { stream: true });
      let start = 0;
      for (let i = 0; i < chunk.length; i++) {
        const char = chunk[i];
        if (afterCR) {
          afterCR = false;
          if (char === "\n") {
            start = i + 1;
            continue;
          }
        }
        if (char !== "\r" && char !== "\n") continue;
        afterCR = char === "\r";
        const event = consumeLine(buffer + chunk.slice(start, i));
        buffer = "";
        start = i + 1;
        if (event !== null) {
          if (signal?.aborted) return;
          yield event;
        }
      }
      buffer += chunk.slice(start);
    }
  } catch (error) {
    if (!signal?.aborted) throw error;
  } finally {
    signal?.removeEventListener("abort", onAbort);
    if (!finished) {
      try {
        await reader.cancel();
      } catch {
        // Ignore cancellation races.
      }
    }
    try {
      reader.releaseLock();
    } catch {
      // Ignore an already-released reader.
    }
  }
}
