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

function isKnownEventKind(kind: unknown): kind is ForgeEvent["kind"] {
  return (
    kind === "headsUpdated" ||
    kind === "workspaceUpdated" ||
    kind === "repoLanded" ||
    kind === "checkUpdated"
  );
}

function toForgeEvent(eventName: string, payload: unknown): ForgeEvent | null {
  if (!isRecord(payload)) {
    return null;
  }
  if (typeof payload.kind === "string") {
    if (!isKnownEventKind(payload.kind)) {
      return null;
    }
    if (payload.kind === "headsUpdated" && !isNumber(payload.version)) {
      return null;
    }
    return payload as unknown as ForgeEvent;
  }

  const kind = EVENT_NAME_TO_KIND[eventName];
  if (kind === undefined) {
    if (isNumber(payload.version)) {
      return { kind: "headsUpdated", version: payload.version };
    }
    return null;
  }
  if (kind === "headsUpdated") {
    if (!isNumber(payload.version)) {
      return null;
    }
    return { kind: "headsUpdated", version: payload.version };
  }
  return { ...payload, kind } as unknown as ForgeEvent;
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

  const takeLine = (): string | null => {
    if (buffer.length === 0) {
      return null;
    }
    for (let index = 0; index < buffer.length; index += 1) {
      const char = buffer[index];
      if (char === "\n") {
        const line = buffer.slice(0, index);
        buffer = buffer.slice(index + 1);
        return line;
      }
      if (char === "\r") {
        if (index === buffer.length - 1) {
          // A trailing CR may pair with an LF in the next chunk.
          return null;
        }
        const line = buffer.slice(0, index);
        const consume = buffer[index + 1] === "\n" ? index + 2 : index + 1;
        buffer = buffer.slice(consume);
        return line;
      }
    }
    return null;
  };

  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) {
        finished = true;
        buffer += decoder.decode();
        let line = takeLine();
        while (line !== null) {
          const event = consumeLine(line);
          if (event !== null) {
            yield event;
          }
          line = takeLine();
        }
        if (buffer.length > 0) {
          const event = consumeLine(buffer);
          buffer = "";
          if (event !== null) {
            yield event;
          }
        }
        break;
      }
      if (value !== undefined) {
        buffer += decoder.decode(value, { stream: true });
        let line = takeLine();
        while (line !== null) {
          const event = consumeLine(line);
          if (event !== null) {
            yield event;
          }
          line = takeLine();
        }
      }
    }
  } catch (error) {
    if (
      signal?.aborted ||
      (typeof error === "object" &&
        error !== null &&
        "name" in error &&
        (error as { name?: unknown }).name === "AbortError")
    ) {
      return;
    }
    throw error;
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
