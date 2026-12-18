import { describe, expect, it } from "vitest";
import type { TicketmasterClient } from "./client";
import { LiveProject, type LiveState } from "./live";
import type { StateSnapshot, WireEvent } from "./types";
import { event, stateSnapshot, ticket } from "../test/fixtures";

/**
 * A stand-in for `TicketmasterClient`: each `streamEvents` call plays the next scripted
 * connection (yield these events, then fail or hang), and records the `from` it was asked for.
 */
interface ScriptedConnection {
  events: WireEvent[];
  then: "fail" | "close" | "hang";
  /** Optional gate that holds the connection open after yielding `events` until resolved. */
  hold?: Promise<void>;
}

function fakeClient(snapshots: StateSnapshot[], connections: ScriptedConnection[]) {
  const froms: number[] = [];
  let states = 0;
  let conns = 0;
  const client = {
    async getState() {
      return snapshots[Math.min(states++, snapshots.length - 1)];
    },
    async *streamEvents(from: number, signal?: AbortSignal) {
      froms.push(from);
      const conn = connections[Math.min(conns++, connections.length - 1)];
      for (const e of conn.events) if (e.seq > from) yield e;
      if (conn.hold) await conn.hold;
      if (conn.then === "fail") throw new TypeError("network error");
      if (conn.then === "close") return;
      await new Promise<void>((resolve) => signal?.addEventListener("abort", () => resolve()));
    },
  };
  return { client: client as unknown as TicketmasterClient, froms };
}

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

async function until(check: () => boolean, ms = 1000) {
  const start = Date.now();
  while (!check()) {
    if (Date.now() - start > ms) throw new Error("timed out");
    await new Promise((r) => setTimeout(r, 2));
  }
}

describe("LiveProject", () => {
  it("goes live, reconnects after a dropped stream, and resumes without duplicating history", async () => {
    const e1 = event({ seq: 1 });
    const e2 = event({ seq: 2, payload: { ticket: "T-1", from: "leased", to: "running" } });
    const e3 = event({ seq: 3, kind: "ticket.submitted", payload: { ticket: "T-1", summary: "done" } });
    const { client, froms } = fakeClient(
      [
        stateSnapshot({ head: 0 }),
        stateSnapshot({ head: 3, tickets: [ticket({ state: "submitted" })] }),
      ],
      [
        { events: [e1, e2], then: "fail" },
        // The server replays from the requested seq; an overlapping e2 must not be folded twice.
        { events: [e2, e3], then: "hang" },
      ],
    );
    const live = new LiveProject(client, { backoffMs: [5], flushMs: 1 });
    const states: LiveState[] = [];
    const stop = live.start((s) => states.push(s));

    await until(() => states.some((s) => s.status === "reconnecting"));
    const dropped = states.find((s) => s.status === "reconnecting")!;
    expect(dropped.error).toMatch(/Couldn't reach tm serve/);
    expect(dropped.loaded).toBe(true);

    await until(() => froms.length === 2 && states[states.length - 1].store.timelines.get("T-1")?.length === 3);
    expect(froms).toEqual([0, 2]);
    const last = states[states.length - 1];
    expect(last.status).toBe("live");
    expect(last.store.timelines.get("T-1")!.map((e) => e.seq)).toEqual([1, 2, 3]);
    expect(last.store.tickets.get("T-1")?.state).toBe("submitted");
    expect(last.store.activity.get("T-1")?.submission).toBe("done");
    stop();
  });

  it("retryNow skips the rest of the backoff", async () => {
    let calls = 0;
    const client = {
      async getState(): Promise<StateSnapshot> {
        calls++;
        throw new TypeError("Failed to fetch");
      },
    } as unknown as TicketmasterClient;
    const live = new LiveProject(client, { backoffMs: [60_000] });
    const stop = live.start(() => {});
    await until(() => calls === 1);
    live.retryNow();
    await until(() => calls === 2);
    stop();
  });

  it("backs off with increasing capped delays when /state works but the stream keeps ending, and resets after a healthy event", async () => {
    const e1 = event({ seq: 1 });
    const { client } = fakeClient(
      [stateSnapshot({ head: 0 })],
      [
        { events: [], then: "close" },
        { events: [], then: "close" },
        { events: [], then: "close" },
        { events: [], then: "close" },
        { events: [e1], then: "close" },
        { events: [], then: "close" },
        { events: [], then: "hang" },
      ],
    );
    const live = new LiveProject(client, {
      backoffMs: [10, 20, 30],
      // Keep the store flush from re-emitting a "reconnecting" state and duplicating a retry.
      flushMs: 60_000,
      now: () => 0,
    });
    const retries: number[] = [];
    const stop = live.start((s) => {
      if (s.status === "reconnecting" && s.retryAt !== null) retries.push(s.retryAt);
    });
    await until(() => retries.length >= 6);
    // 10, 20, 30, 30 (capped), then the healthy event resets to 10, and the next failure is 20.
    expect(retries.slice(0, 6)).toEqual([10, 20, 30, 30, 10, 20]);
    stop();
  });

  it("resets the backoff when a quiet stream stayed open long enough before dropping", async () => {
    const hold = deferred();
    const { client, froms } = fakeClient(
      [stateSnapshot({ head: 0 })],
      [
        { events: [], then: "close" },
        { events: [], then: "close" },
        { events: [], then: "close" },
        { events: [], hold: hold.promise, then: "fail" },
        { events: [], then: "hang" },
      ],
    );
    let clock = 0;
    const live = new LiveProject(client, {
      backoffMs: [10, 20, 30],
      flushMs: 60_000,
      healthyAfterMs: 10_000,
      now: () => clock,
    });
    const retries: number[] = [];
    const stop = live.start((s) => {
      if (s.status === "reconnecting" && s.retryAt !== null) retries.push(s.retryAt);
    });
    await until(() => froms.length === 4);
    // The fourth stream is open and quiet; an hour passes, then it drops.
    clock = 3_600_000;
    hold.resolve();
    await until(() => retries.length >= 4);
    // Without the reset this would wait the capped 30ms.
    expect(retries.slice(0, 4)).toEqual([10, 20, 30, 3_600_010]);
    stop();
  });

  it("cancels a pending retry when stopped",async () => {
    let calls = 0;
    const client = {
      async getState(): Promise<StateSnapshot> {
        calls++;
        throw new TypeError("Failed to fetch");
      },
    } as unknown as TicketmasterClient;
    const stop = new LiveProject(client, { backoffMs: [20] }).start(() => {});
    await until(() => calls === 1);
    stop();
    await new Promise((r) => setTimeout(r, 60));
    expect(calls).toBe(1);
  });

  it("says connecting, not reconnecting, until the first snapshot loads", async () => {
    const client = {
      async getState(): Promise<StateSnapshot> {
        throw new TypeError("Failed to fetch");
      },
    } as unknown as TicketmasterClient;
    const states: LiveState[] = [];
    const stop = new LiveProject(client, { backoffMs: [1000] }).start((s) => states.push(s));
    await until(() => states.length > 0);
    expect(states[0]).toMatchObject({ status: "connecting", loaded: false });
    expect(states[0].retryAt).not.toBeNull();
    expect(states[0].store.workers).toBeNull();
    stop();
  });

  it("updates store.workers atomically across reconnects (true -> false -> malformed/missing -> true) without stale healthy state or lost review evidence", async () => {
    const initialEvidence = {
      ticket: "T-1",
      kind: "command_output",
      artifact: "ART-000000000001",
      produced_by: "agent:w1",
      ts: "2026-01-01T00:00:00Z",
      summary: "initial output",
    };
    const updatedEvidence = {
      ticket: "T-1",
      kind: "review",
      artifact: "ART-000000000001",
      produced_by: "agent:w1",
      ts: "2026-01-01T00:01:00Z",
      summary: "submission review evidence",
    };
    const e1 = event({
      seq: 1,
      kind: "ticket.updated",
      subject: "T-1",
      actor: "agent:w1",
      ts: "2026-01-01T00:01:00Z",
      payload: {
        ticket: "T-1",
        fields: {
          evidence_attached: {
            kind: "review",
            artifact: "ART-000000000001",
            summary: "submission review evidence",
          },
        },
      },
    });
    const e2 = event({
      seq: 2,
      kind: "ticket.submitted",
      subject: "T-1",
      actor: "agent:w1",
      ts: "2026-01-01T00:02:00Z",
      payload: { ticket: "T-1", summary: "ready for review" },
    });

    const hold1 = deferred();
    const hold2 = deferred();
    const hold3 = deferred();
    const hold4 = deferred();

    const { client, froms } = fakeClient(
      [
        stateSnapshot({ head: 0, workers: true, evidence: [initialEvidence] }),
        stateSnapshot({
          head: 2,
          workers: false,
          tickets: [ticket({ state: "submitted" })],
          evidence: [updatedEvidence],
        }),
        {
          ...stateSnapshot({
            head: 2,
            tickets: [ticket({ state: "submitted" })],
            evidence: [updatedEvidence],
          }),
          workers: "true",
        } as unknown as StateSnapshot,
        stateSnapshot({
          head: 2,
          workers: undefined,
          tickets: [ticket({ state: "submitted" })],
          evidence: [updatedEvidence],
        }),
        stateSnapshot({
          head: 2,
          workers: true,
          tickets: [ticket({ state: "submitted" })],
          evidence: [updatedEvidence],
        }),
      ],
      [
        // Live SSE upserts evidence (seq 1) & submits (seq 2), then server closes cleanly for --no-workers restart.
        { events: [e1, e2], hold: hold1.promise, then: "close" },
        // Overlapping e2 must not duplicate timeline/evidence.
        { events: [e2], hold: hold2.promise, then: "fail" },
        { events: [], hold: hold3.promise, then: "close" },
        { events: [], hold: hold4.promise, then: "fail" },
        { events: [], then: "hang" },
      ],
    );

    const live = new LiveProject(client, { backoffMs: [5], flushMs: 1 });
    expect(live.store.snapshot().workers).toBeNull();
    const states: LiveState[] = [];
    const stop = live.start((s) => states.push(s));
    const last = () => states[states.length - 1];

    // 1. Live with workers: true and deduplicated review evidence.
    await until(() => froms.length === 1 && last()?.status === "live" && last()?.store.head === 2);
    expect(last().store.workers).toBe(true);
    expect(last().store.evidence).toEqual([updatedEvidence]);
    expect(last().store.activity.get("T-1")?.submission).toBe("ready for review");

    // 2. Clean stream close -> reconnecting -> live with workers: false (--no-workers).
    hold1.resolve();
    await until(() => froms.length === 2 && last()?.status === "live");
    expect(last().store.workers).toBe(false);
    expect(last().store.evidence).toEqual([updatedEvidence]);

    // 3. Stream drops -> reconnecting -> live with malformed workers ("true") failing closed to null.
    hold2.resolve();
    await until(() => froms.length === 3 && last()?.status === "live");
    expect(last().store.workers).toBeNull();
    expect(last().store.evidence).toEqual([updatedEvidence]);

    // 4. Stream drops -> reconnecting -> live with omitted workers failing closed to null.
    hold3.resolve();
    await until(() => froms.length === 4 && last()?.status === "live");
    expect(last().store.workers).toBeNull();
    expect(last().store.evidence).toEqual([updatedEvidence]);

    // 5. Stream drops -> reconnecting -> live with workers: true restored.
    hold4.resolve();
    await until(() => froms.length === 5 && last()?.status === "live");
    expect(last().store.workers).toBe(true);
    expect(last().store.evidence).toEqual([updatedEvidence]);
    expect(last().store.timelines.get("T-1")?.map((e) => e.seq)).toEqual([1, 2]);
    expect(froms).toEqual([0, 2, 2, 2, 2]);

    // Every status/workers transition is atomic: no reconnect ever emits `live` with stale `workers`.
    const transitions = states.reduce<Array<{ status: LiveState["status"]; workers: boolean | null }>>((acc, s) => {
      const prev = acc[acc.length - 1];
      if (!prev || prev.status !== s.status || prev.workers !== s.store.workers) {
        acc.push({ status: s.status, workers: s.store.workers });
      }
      return acc;
    }, []);
    expect(transitions).toEqual([
      { status: "live", workers: true },
      { status: "reconnecting", workers: true },
      { status: "live", workers: false },
      { status: "reconnecting", workers: false },
      { status: "live", workers: null },
      { status: "reconnecting", workers: null },
      { status: "live", workers: null },
      { status: "reconnecting", workers: null },
      { status: "live", workers: true },
    ]);

    stop();
  });

  it("resets cursor to 0 and updates workers when a reconnect snapshot is behind historySeq (replay)", async () => {
    const e1 = event({ seq: 1, payload: { ticket: "T-1", from: "ready", to: "leased" } });
    const e2 = event({ seq: 2, payload: { ticket: "T-1", from: "leased", to: "running" } });
    const resetEvent = event({ seq: 1, kind: "ticket.submitted", payload: { ticket: "T-1", summary: "fresh log" } });
    const hold1 = deferred();

    const { client, froms } = fakeClient(
      [
        stateSnapshot({ head: 0, workers: true }),
        stateSnapshot({ head: 1, workers: false, tickets: [ticket({ state: "submitted" })] }),
      ],
      [
        { events: [e1, e2], hold: hold1.promise, then: "close" },
        { events: [resetEvent], then: "hang" },
      ],
    );

    const live = new LiveProject(client, { backoffMs: [5], flushMs: 1 });
    const states: LiveState[] = [];
    const stop = live.start((s) => states.push(s));
    const last = () => states[states.length - 1];

    await until(() => froms.length === 1 && last()?.store.head === 2);
    expect(last().store.workers).toBe(true);

    hold1.resolve();
    await until(() => froms.length === 2 && last()?.status === "live" && last()?.store.historyReady === true);

    expect(froms).toEqual([0, 0]);
    expect(last().store.workers).toBe(false);
    expect(last().store.head).toBe(1);
    expect(last().store.timelines.get("T-1")?.map((e) => e.seq)).toEqual([1]);
    expect(last().store.activity.get("T-1")?.submission).toBe("fresh log");
    stop();
  });
});
