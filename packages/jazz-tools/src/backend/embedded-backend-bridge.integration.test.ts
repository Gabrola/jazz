import { mkdtemp, rm } from "node:fs/promises";
import { createServer, type Server } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PersistedWriteRejectedError } from "../runtime/client.js";
import { testApp, testPermissions } from "../testing/index.js";
import {
  acceptDeviceAccounts,
  createJazz,
  createJazzClient,
  files,
  memory,
  sqlite,
  type Jazz,
} from "./index.js";
import { generateMonotonicUuidv7 } from "./embedded-backend-runtime.js";

const cleanups: Array<() => Promise<unknown>> = [];
afterEach(async () => {
  while (cleanups.length) await cleanups.pop()!().catch(() => undefined);
});

async function serve(jazz: Jazz): Promise<string> {
  const server: Server = createServer((req, res) =>
    jazz.nodeHandler(req, res, () => {
      res.statusCode = 404;
      res.end("not found");
    }),
  );
  await jazz.attach(server);
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  cleanups.push(
    () =>
      new Promise((resolve) => {
        server.closeAllConnections();
        server.close(resolve);
      }),
  );
  const { port } = server.address() as { port: number };
  return `http://127.0.0.1:${port}`;
}

describe("embedded direct backend bridge (memory & sqlite)", () => {
  it("isolates concurrent forReqUser requests with distinct claims for the same user", async () => {
    const app = testApp({
      tables: {
        notes: { columns: { owner: "uuid", org: "string", body: "string" } },
      },
    });
    const permissions = {
      format: 1,
      tables: {
        notes: {
          read: "owner = session.user and org = session.claims.org",
          insert: "owner = session.user and org = session.claims.org",
          update: "owner = session.user and org = session.claims.org",
        },
      },
    };
    const jazz = await createJazz({
      app,
      permissions,
      store: memory(),
      authenticate(request) {
        const userId = request.headers.get("x-user");
        const org = request.headers.get("x-org");
        if (!userId) return null;
        return {
          userId,
          claims: org ? { org } : {},
          expiresAt: Math.floor(Date.now() / 1000) + 3600,
        };
      },
    }).ready();
    cleanups.push(() => jazz.close());

    const aliceId = await jazz.createAccountFor("alice");
    const req = (org?: string) =>
      new Request("http://app/x", {
        headers: { "x-user": "alice", ...(org ? { "x-org": org } : {}) },
      });

    const [asAlpha, asBeta, asNone] = await Promise.all([
      jazz.forReqUser(req("alpha")),
      jazz.forReqUser(req("beta")),
      jazz.forReqUser(req()),
    ]);

    const [alphaRow, betaRow] = await Promise.all([
      asAlpha
        .insert(app.notes, { owner: aliceId, org: "alpha", body: "a" })
        .wait({ tier: "global" }),
      asBeta.insert(app.notes, { owner: aliceId, org: "beta", body: "b" }).wait({ tier: "global" }),
    ]);

    // Cross-org write is refused with permission_denied.
    await expect(
      asAlpha
        .insert(app.notes, { owner: aliceId, org: "beta", body: "nope" })
        .wait({ tier: "global" }),
    ).rejects.toMatchObject({ code: "permission_denied" });

    // Concurrent reads observe only their own request's claims.
    const [alphaRows, betaRows, noneRows, systemRows] = await Promise.all([
      asAlpha.all(app.notes),
      asBeta.all(app.notes),
      asNone.all(app.notes),
      jazz.db.all(app.notes),
    ]);
    expect(alphaRows.map((r) => r.id)).toEqual([alphaRow.id]);
    expect(betaRows.map((r) => r.id)).toEqual([betaRow.id]);
    expect(noneRows).toEqual([]);
    expect(systemRows.map((r) => r.id).sort()).toEqual([alphaRow.id, betaRow.id].sort());

    // Permission advice respects per-request claims too.
    expect(await asAlpha.canRead(app.notes, alphaRow.id)).toBe("allowed");
    expect(await asAlpha.canRead(app.notes, betaRow.id)).toBe("denied");
    expect(await asBeta.canRead(app.notes, betaRow.id)).toBe("allowed");
    expect(await asBeta.canRead(app.notes, alphaRow.id)).toBe("denied");
  });

  it("routes unawaited rejections only to the offending session facade on embedded memory()", async () => {
    const app = testApp({
      tables: { notes: { columns: { body: "string" } } },
    });
    const permissions = {
      format: 1,
      tables: { notes: { read: "true", insert: "true" } },
    };
    const jazz = await createJazz({
      app,
      permissions,
      store: memory(),
      authenticate(request) {
        const userId = request.headers.get("x-user");
        return userId ? { userId, expiresAt: Math.floor(Date.now() / 1000) + 3600 } : null;
      },
    }).ready();
    cleanups.push(() => jazz.close());

    await jazz.createAccountFor("alice");
    await jazz.createAccountFor("bob");
    const note = await jazz.db.insert(app.notes, { body: "v1" }).wait({ tier: "global" });

    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined);
    cleanups.push(async () => consoleError.mockRestore());

    const asAlice = await jazz.forReqUser(
      new Request("http://app/x", { headers: { "x-user": "alice" } }),
    );
    const asBob = await jazz.forReqUser(
      new Request("http://app/x", { headers: { "x-user": "bob" } }),
    );
    const seenByAlice = vi.fn();
    const seenByBob = vi.fn();
    asAlice.onMutationError(seenByAlice);
    asBob.onMutationError(seenByBob);

    const write = asBob.update(app.notes, note.id, { body: "blocked" });
    const txId = await write.txId;
    await vi.waitFor(() => expect(seenByBob).toHaveBeenCalledTimes(1), { timeout: 5_000 });
    expect(seenByBob.mock.calls[0]![0]).toMatchObject({
      code: "permission_denied",
      transaction: { transactionId: txId },
    });
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(seenByAlice).not.toHaveBeenCalled();
  });

  it("enforces serializable transactions and persists across sqlite() restarts", async () => {
    const dir = await mkdtemp(join(tmpdir(), "jazz-embedded-bridge-"));
    cleanups.push(() => rm(dir, { recursive: true, force: true }));
    const app = testApp({
      tables: {
        counters: { columns: { name: "string", value: "int" } },
      },
    });
    const permissions = {
      format: 1,
      tables: {
        counters: { read: "true", insert: "true", update: "true" },
      },
    };
    const open = () =>
      createJazz({
        app,
        permissions,
        store: sqlite({ path: dir, blobs: files() }),
      }).ready();

    const jazz = await open();
    cleanups.push(() => jazz.close());
    const counter = await jazz.db
      .insert(app.counters, { name: "hits", value: 1 })
      .wait({ tier: "global" });

    // Conflict when the read row changes concurrently before commit.
    await expect(
      jazz.db
        .serializableTransaction(async (tx) => {
          const row = await tx.one(app.counters.where({ id: counter.id }));
          expect(row?.value).toBe(1);
          await jazz.db.update(app.counters, counter.id, { value: 10 }).wait({ tier: "global" });
          tx.update(app.counters, counter.id, { value: (row?.value ?? 0) + 1 });
        })
        .then((result) => result.wait({ tier: "global" })),
    ).rejects.toMatchObject({ code: "transaction_conflict" });

    // Clean commit succeeds and persists across reopen.
    await (
      await jazz.db.serializableTransaction(async (tx) => {
        const row = await tx.one(app.counters.where({ id: counter.id }));
        tx.update(app.counters, counter.id, { value: (row?.value ?? 0) + 5 });
      })
    ).wait({ tier: "global" });
    await jazz.close();

    const reopened = await open();
    cleanups.push(() => reopened.close());
    const reloaded = await reopened.db.one(app.counters.where({ id: counter.id }));
    expect(reloaded?.value).toBe(15);
  });

  it("fans out live subscriptions bidirectionally between jazz.db and a connected client", async () => {
    const app = testApp({
      tables: {
        messages: { columns: { text: "string" } },
      },
    });
    const permissions = {
      format: 1,
      tables: {
        messages: { read: "true", insert: "true", update: "true" },
      },
    };
    const jazz = await createJazz({
      app,
      permissions,
      store: memory(),
      authenticate(request) {
        return acceptDeviceAccounts(request);
      },
    }).ready();
    cleanups.push(() => jazz.close());
    const origin = await serve(jazz);

    const client = await createJazzClient({
      app,
      permissions: testPermissions(app, permissions),
      serverUrl: `${origin}/jazz`,
      driver: { type: "memory" },
      initial: "device",
    });
    cleanups.push(() => client.close());

    const clientSeen: string[][] = [];
    const backendSeen: string[][] = [];
    const clientSub = client.db.subscribe(app.messages, (rows) => {
      clientSeen.push(rows.map((r) => r.text).sort());
    });
    const backendSub = jazz.db.subscribe(app.messages, (rows) => {
      backendSeen.push(rows.map((r) => r.text).sort());
    });
    cleanups.push(async () => {
      clientSub.unsubscribe();
      backendSub.unsubscribe();
    });

    // Write from backend direct bridge -> fans out to connected WebSocket client.
    await jazz.db.insert(app.messages, { text: "from-backend" }).wait({ tier: "global" });
    await vi.waitFor(() => expect(clientSeen.at(-1)).toEqual(["from-backend"]), { timeout: 5_000 });
    await vi.waitFor(() => expect(backendSeen.at(-1)).toEqual(["from-backend"]), {
      timeout: 5_000,
    });

    // Write from connected WebSocket client -> fans out to backend direct bridge subscription.
    await client.db.insert(app.messages, { text: "from-client" }).wait({ tier: "global" });
    await vi.waitFor(() => expect(backendSeen.at(-1)).toEqual(["from-backend", "from-client"]), {
      timeout: 5_000,
    });
  });

  it("keeps a retiring forReqUser handle usable across reload() and serves inspect explain", async () => {
    const dir = await mkdtemp(join(tmpdir(), "jazz-embedded-reload-"));
    cleanups.push(() => rm(dir, { recursive: true, force: true }));
    const app = testApp({
      tables: {
        items: { columns: { owner: "uuid", title: "string" } },
      },
    });
    const permsV1 = {
      format: 1,
      tables: {
        items: { read: "true", insert: "owner = session.user" },
      },
    };
    const permsV2 = {
      format: 1,
      tables: {
        items: { read: "owner = session.user", insert: "owner = session.user" },
      },
    };
    const auth = (request: Request) => {
      const userId = request.headers.get("x-user");
      return userId ? { userId, expiresAt: Math.floor(Date.now() / 1000) + 3600 } : null;
    };
    const store = sqlite({ path: dir, blobs: files() });

    const jazz1 = await createJazz({
      app,
      permissions: permsV1,
      store,
      authenticate: auth,
      inspect: () => ({ by: "ops@example.com", write: false }),
    }).ready();
    cleanups.push(() => jazz1.close());

    const aliceId = await jazz1.createAccountFor("alice");
    const bobId = await jazz1.createAccountFor("bob");
    const aliceRow = await jazz1.db
      .insert(app.items, { owner: aliceId, title: "alice-item" })
      .wait({ tier: "global" });
    const bobRow = await jazz1.db
      .insert(app.items, { owner: bobId, title: "bob-item" })
      .wait({ tier: "global" });

    // Grab a v1 handle (read: "true") before reload switches to v2 (read: "owner = session.user").
    const reqAlice = () => new Request("http://app/x", { headers: { "x-user": "alice" } });
    const aliceV1 = await jazz1.forReqUser(reqAlice());
    expect((await aliceV1.all(app.items)).length).toBe(2);

    // Hot-reload on the same sqlite() store key with tightened v2 permissions.
    const jazz2 = await createJazz({
      app,
      permissions: permsV2,
      store,
      authenticate: auth,
      inspect: () => ({ by: "ops@example.com", write: false }),
    }).ready();
    expect(jazz2).toBe(jazz1);

    // Retiring v1 handle still works cleanly on its pinned v1 bundle.
    expect((await aliceV1.all(app.items)).length).toBe(2);
    // Fresh v2 handle sees only Alice's row.
    const aliceV2 = await jazz2.forReqUser(reqAlice());
    expect((await aliceV2.all(app.items)).map((r) => r.id)).toEqual([aliceRow.id]);

    // Inspector explain works over the direct embedded bridge.
    const explainRes = await jazz2.handle(
      new Request("http://app/jazz/inspect/api", {
        method: "POST",
        headers: { "content-type": "application/json", origin: "http://app" },
        body: JSON.stringify({
          op: "explain",
          query: { table: "items" },
          as: "alice",
        }),
      }),
    );
    expect(explainRes.status).toBe(200);
    const body = (await explainRes.json()) as {
      clauses: Array<{ index: number; text: string }>;
      rows: Array<{ row: { id: string; title: string }; allowed: boolean; by: number[] }>;
    };
    expect(body.clauses).toEqual([{ index: 0, text: "owner = session.user" }]);
    const byId = new Map(body.rows.map((entry) => [entry.row.id, entry]));
    expect(byId.get(aliceRow.id)).toMatchObject({ allowed: true, by: [0] });
    expect(byId.get(bobRow.id)).toMatchObject({ allowed: false, by: [] });
  });

  it("matches history.$transactionId on standalone and transactional writes and rejects denied tx writes with permission_denied", async () => {
    const app = testApp({
      tables: {
        notes: {
          columns: {
            owner: "uuid",
            editableByGuest: "boolean",
            body: "string",
          },
        },
      },
    });
    const permissions = {
      format: 1,
      tables: {
        notes: {
          read: "true",
          insert: "owner = session.user",
          update: "owner = session.user or editableByGuest = true",
        },
      },
    };
    const jazz = await createJazz({
      app,
      permissions,
      store: memory(),
      authenticate(request) {
        const userId = request.headers.get("x-user");
        return userId ? { userId, expiresAt: Math.floor(Date.now() / 1000) + 3600 } : null;
      },
    }).ready();
    cleanups.push(() => jazz.close());

    const aliceId = await jazz.createAccountFor("alice");
    await jazz.createAccountFor("bob");
    const asAlice = await jazz.forReqUser(
      new Request("http://app/x", { headers: { "x-user": "alice" } }),
    );
    const asBob = await jazz.forReqUser(
      new Request("http://app/x", { headers: { "x-user": "bob" } }),
    );

    // 1. Standalone insert txId matches history.$transactionId.
    const insertHandle = asAlice.insert(app.notes, {
      owner: aliceId,
      editableByGuest: false,
      body: "v1",
    });
    const note = await insertHandle.wait({ tier: "global" });
    const insertTxId = await insertHandle.txId;
    expect(insertTxId).toMatch(/^[0-9a-f]{32}$/);

    // 2. Mergeable transaction txId matches history.$transactionId.
    const txResult = await asAlice.transaction((tx) => {
      tx.update(app.notes, note.id, { body: "v2" });
    });
    await txResult.wait({ tier: "global" });
    const txCommitId = await txResult.txId;
    expect(txCommitId).toMatch(/^[0-9a-f]{32}$/);
    expect(txCommitId).not.toBe(insertTxId);

    // 3. Serializable transaction txId matches history.$transactionId.
    const serResult = await asAlice.serializableTransaction(async (tx) => {
      const current = await tx.one(app.notes.where({ id: note.id }));
      expect(current?.body).toBe("v2");
      tx.update(app.notes, note.id, { body: "v3" });
    });
    await serResult.wait();
    const serCommitId = await serResult.txId;
    expect(serCommitId).toMatch(/^[0-9a-f]{32}$/);

    const history = await jazz.db.all(app.$history.notes.where({ id: note.id }));
    const historyVersions = new Set(history.map((entry) => entry.$transactionId));
    expect(historyVersions).toEqual(new Set([insertTxId, txCommitId, serCommitId]));

    // 4. Denied update inside serializableTransaction rejects with PersistedWriteRejectedError(permission_denied).
    const deniedSer = await asBob
      .serializableTransaction(async (tx) => {
        const current = await tx.one(app.notes.where({ id: note.id }));
        expect(current?.body).toBe("v3");
        tx.update(app.notes, note.id, { body: "unauthorized" });
      })
      .then((res) => res.wait())
      .then(
        () => undefined,
        (error: unknown) => error,
      );
    expect(deniedSer).toBeInstanceOf(PersistedWriteRejectedError);
    expect(deniedSer).toMatchObject({ code: "permission_denied" });

    // 5. Denied insert inside mergeable transaction rejects with PersistedWriteRejectedError(permission_denied).
    const deniedMerge = await asBob
      .transaction((tx) => {
        tx.insert(app.notes, { owner: aliceId, editableByGuest: false, body: "forged" });
      })
      .then((res) => res.wait({ tier: "global" }))
      .then(
        () => undefined,
        (error: unknown) => error,
      );
    expect(deniedMerge).toBeInstanceOf(PersistedWriteRejectedError);
    expect(deniedMerge).toMatchObject({ code: "permission_denied" });

    // Verify neither denied write mutated the stored row.
    const after = await jazz.db.all(app.notes);
    expect(after.map((r) => r.body)).toEqual(["v3"]);
  });

  it("parses runtime queryJson at most once per embedded query and subscription", async () => {
    const app = testApp({
      tables: {
        items: { columns: { title: "string" } },
      },
    });
    const jazz = await createJazz({
      app,
      permissions: { format: 1, tables: { items: { read: "true", insert: "true" } } },
      store: memory(),
    }).ready();
    cleanups.push(() => jazz.close());

    const row = await jazz.db.insert(app.items, { title: "hello" }).wait({ tier: "global" });

    // Warm one read so any one-time initialization is excluded.
    expect((await jazz.db.one(app.items.where({ id: row.id })))?.title).toBe("hello");

    const parseSpy = vi.spyOn(JSON, "parse");
    const stringifySpy = vi.spyOn(JSON, "stringify");
    try {
      parseSpy.mockClear();
      stringifySpy.mockClear();
      const fetched = await jazz.db.one(app.items.where({ id: row.id }));
      expect(fetched?.title).toBe("hello");
      // Flat reads on embedded backend avoid both builder and runtime JSON round-trips.
      expect(parseSpy.mock.calls.length).toBe(0);
      expect(stringifySpy.mock.calls.length).toBe(0);

      parseSpy.mockClear();
      const unsub = jazz.db.subscribe(app.items.where({ id: row.id }), () => {});
      try {
        expect(parseSpy.mock.calls.length).toBeLessThanOrEqual(1);
      } finally {
        unsub();
      }
    } finally {
      parseSpy.mockRestore();
      stringifySpy.mockRestore();
    }
  });

  it("delivers live subscription deltas caused by a write before that write's promise resolves", async () => {
    const app = testApp({
      tables: {
        items: {
          columns: {
            label: "string",
          },
        },
      },
    });
    const permissions = {
      format: 1,
      tables: {
        items: {
          read: "true",
          insert: "true",
          update: "true",
          delete: "true",
        },
      },
    };
    const jazz = await createJazz({
      app,
      permissions,
      store: memory(),
    }).ready();
    cleanups.push(() => jazz.close());

    const seen: string[][] = [];
    const unsubscribe = jazz.db.subscribe(app.items, (rows) => {
      seen.push(rows.map((row) => row.label).sort());
    });
    cleanups.push(async () => {
      unsubscribe();
    });

    // Wait for initial empty snapshot, then issue back-to-back writes and
    // assert immediately after each `await wait()` (with zero extra delay)
    // that the live subscription callback has already observed the write.
    const first = await jazz.db.insert(app.items, { label: "alpha" }).wait({ tier: "global" });
    expect(seen.at(-1)).toEqual(["alpha"]);

    await jazz.db.update(app.items, first.id, { label: "alpha-v2" }).wait({ tier: "global" });
    expect(seen.at(-1)).toEqual(["alpha-v2"]);

    const tx = await jazz.db.transaction((t) => {
      t.insert(app.items, { label: "beta" });
    });
    await tx.wait({ tier: "global" });
    expect(seen.at(-1)).toEqual(["alpha-v2", "beta"]);
  });

  it("mints strictly monotonic RFC 9562 UUIDv7s across same-ms bursts, rollovers, and clock steps", () => {
    const format = (b: Uint8Array) =>
      Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
    const baseMs = Date.now();
    let prev = "";
    // 5,000 IDs at a frozen timestamp exercises both same-ms increment and >4096 rollover carry.
    for (let i = 0; i < 5_000; i += 1) {
      const bytes = generateMonotonicUuidv7(baseMs);
      expect(bytes[6]! >>> 4).toBe(7);
      expect(bytes[8]! >>> 6).toBe(2);
      const hex = format(bytes);
      if (prev) expect(hex > prev).toBe(true);
      prev = hex;
    }
    // Clock step backwards must remain strictly monotonic.
    const afterStepBack = format(generateMonotonicUuidv7(baseMs - 5_000));
    expect(afterStepBack > prev).toBe(true);
  });

  it.each(["memory", "sqlite"] as const)(
    "preserves insertion order for unordered reads of same-transaction inserts on %s",
    async (kind) => {
      const app = testApp({
        tables: {
          asks: {
            columns: {
              groupKey: "string",
              label: "string",
            },
            indexes: ["groupKey"],
          },
        },
      });
      const permissions = {
        format: 1,
        tables: {
          asks: {
            read: "true",
            insert: "true",
            update: "true",
            delete: "true",
          },
        },
      };
      const dir =
        kind === "sqlite" ? await mkdtemp(join(tmpdir(), "jazz-uuidv7-order-")) : undefined;
      if (dir) cleanups.push(() => rm(dir, { recursive: true, force: true }));
      const jazz = await createJazz({
        app,
        permissions,
        store: dir ? sqlite({ path: join(dir, "store"), blobs: files() }) : memory(),
      }).ready();
      cleanups.push(() => jazz.close());

      for (let i = 0; i < 30; i += 1) {
        const groupKey = `g-${i}`;
        let firstId = "";
        let secondId = "";
        const res = await jazz.db.transaction((tx) => {
          firstId = tx.insert(app.asks, { groupKey, label: "first" }).id;
          secondId = tx.insert(app.asks, { groupKey, label: "second" }).id;
        });
        await res.wait({ tier: "global" });
        expect(firstId < secondId).toBe(true);
        const rows = await jazz.db.all(app.asks.where({ groupKey }));
        expect(rows.map((r) => r.label)).toEqual(["first", "second"]);
      }
    },
  );
});
