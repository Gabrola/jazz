import { randomUUID } from "node:crypto";
import { afterEach, describe, expect, it, vi } from "vitest";
import { deploy, startLocalJazzServer, startTestJazz, testApp } from "../../testing/index.js";

// A Node client connected to a server, with nothing to sync, must go idle.
// Its server pump used to re-arm itself after every core tick, so an idle
// client kept ticking and arming timers/microtasks forever.

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

afterEach(() => {
  vi.restoreAllMocks();
});

describe("an idle Node client", () => {
  it("stops pumping once a connected client has nothing to sync", async () => {
    const app = testApp({ tables: { notes: { columns: { label: "string" } } } });
    const permissions = { format: 1, tables: {} };
    const server = await startLocalJazzServer({ appId: randomUUID(), inMemory: true });
    const session = await startTestJazz({ app, permissions, core: server });
    try {
      await deploy({
        serverUrl: server.url,
        appId: server.appId,
        adminSecret: server.adminSecret,
        app,
        permissions,
      });
      const db = session.jazz.db;
      await db.insert(app.notes, { label: "first" }).wait({ tier: "global" });

      // The runtime calls the global `setTimeout` and `queueMicrotask` at each use.
      const timers = vi.spyOn(globalThis, "setTimeout");
      const microtasks = vi.spyOn(globalThis, "queueMicrotask");
      const expectIdle = async (when: string) => {
        await sleep(1_000); // let the last write's follow-up traffic settle
        const beforeTimers = timers.mock.calls.length;
        const beforeMicrotasks = microtasks.mock.calls.length;
        await sleep(2_000);
        // Subtract the one sleep(2_000) timer we just armed above.
        const armedTimers = timers.mock.calls.length - beforeTimers - 1;
        const armedMicrotasks = microtasks.mock.calls.length - beforeMicrotasks;
        expect(armedTimers, `${when}: timers armed while idle`).toBeLessThanOrEqual(3);
        expect(armedMicrotasks, `${when}: microtasks queued while idle`).toBeLessThanOrEqual(3);
      };

      await expectIdle("after the first write settled");

      // Real work still reaches the server, and the client goes idle again.
      await db.insert(app.notes, { label: "second" }).wait({ tier: "global" });
      expect(await db.all(app.notes, { tier: "remote" })).toHaveLength(2);
      await expectIdle("after the second write settled");
    } finally {
      await session.stop();
      await server.stop();
    }
  }, 30_000);
});
