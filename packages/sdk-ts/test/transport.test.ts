import { expect, test } from "bun:test";
import {
  parseSseStream,
  TandemApiError,
  TandemClient,
  type ForgeEvent,
} from "../src/index.ts";

function streamOf(...chunks: string[]): ReadableStream<Uint8Array> {
  return new ReadableStream({
    start(controller) {
      for (const chunk of chunks) {
        controller.enqueue(new TextEncoder().encode(chunk));
      }
      controller.close();
    },
  });
}

test("SSE recognizes CR records, split CRLF and incomplete trailing records", async () => {
  const events: ForgeEvent[] = [];
  const stream = streamOf(
    'data: {"version":1}\r',
    '\ndata: \r\n\r',
    '\nevent: heads\rdata: {"version":2}\r\r',
    'data: {"version":3}\r\r',
  );
  for await (const event of parseSseStream(stream)) events.push(event);
  expect(events).toEqual([1, 2, 3].map((version) => ({ kind: "headsUpdated", version })));

  const incomplete = parseSseStream(streamOf('data: {"version":4}\r'));
  expect((await incomplete.next()).done).toBe(true);
});

test("aborting between buffered events stops delivery and unlocks the stream", async () => {
  const controller = new AbortController();
  const stream = streamOf('data: {"version":1}\n\ndata: {"version":2}\n\n');
  const events = parseSseStream(stream, controller.signal);
  expect((await events.next()).value).toEqual({ kind: "headsUpdated", version: 1 });
  controller.abort();
  expect((await events.next()).done).toBe(true);
  expect(stream.locked).toBe(false);
});

test("SSE skips unknown event names and malformed forge payloads", async () => {
  const stream = streamOf(
    'event: constructor\ndata: {}\n\n',
    'event: future\ndata: {"version":1}\n\n',
    'event: workspace_updated\ndata: {}\n\n',
    'data: {"kind":"repoLanded"}\n\n',
    'data: {"kind":"checkUpdated","check":{}}\n\n',
    'data: {"kind":"headsUpdated","version":2}\n\n',
  );
  const events: ForgeEvent[] = [];
  for await (const event of parseSseStream(stream)) events.push(event);
  expect(events).toEqual([{ kind: "headsUpdated", version: 2 }]);
});

function clientWith(fetch: typeof globalThis.fetch): TandemClient {
  return new TandemClient({ baseUrl: "https://forge.example", fetch });
}

test("events propagate transport aborts unrelated to the caller's signal", async () => {
  const error = new DOMException("transport aborted", "AbortError");
  const client = clientWith(async () => { throw error; });
  await expect(client.repo().events().next()).rejects.toBe(error);
  const stream = new ReadableStream<Uint8Array>({ start(c) { c.error(error); } });
  await expect(parseSseStream(stream).next()).rejects.toBe(error);
});

test("empty or malformed JSON successes fail with the response status", async () => {
  for (const body of ["", "<html>gateway</html>"]) {
    const client = clientWith(async () => new Response(body));
    await expect(client.whoami()).rejects.toMatchObject({
      name: "TandemApiError",
      status: 200,
    });
    await expect(client.importGitBundle("repo", new Uint8Array())).rejects.toBeInstanceOf(TandemApiError);
  }
});

test("URL path segments cannot silently address another resource", async () => {
  let requests = 0;
  const client = clientWith(async () => {
    requests++;
    return new Response(null, { status: 204 });
  });
  const repo = client.repo("project");
  for (const name of ["release/../main", "release//main", "./main"]) {
    await expect(repo.deleteBookmark(name)).rejects.toThrow("path segment");
  }
  expect(() => client.repo("..")).toThrow("path segment");
  await expect(client.deleteRepo(".")).rejects.toThrow("path segment");
  expect(requests).toBe(0);
});

test("base URL query strings and fragments cannot swallow API paths", () => {
  for (const baseUrl of ["https://forge.example?x", "https://forge.example#x"]) {
    expect(() => new TandemClient({ baseUrl })).toThrow("baseUrl");
  }
});
