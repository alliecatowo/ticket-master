import { describe, expect, it } from "vitest";
import { normalizeWorkers, ProjectStore } from "./store";
import type { StateSnapshot } from "./types";
import { event, stateSnapshot } from "../test/fixtures";

const snapshot = stateSnapshot();

describe("ProjectStore", () => {
  it("seeds tickets from a GET /state snapshot", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    const view = store.snapshot();
    expect(view.head).toBe(0);
    expect(view.tickets.get("T-1")?.state).toBe("ready");
  });

  it("applies a ticket.state_changed event to an existing ticket", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    const applied = store.apply(event({ seq: 1 }));
    expect(applied).toBe(true);
    expect(store.snapshot().tickets.get("T-1")?.state).toBe("leased");
    expect(store.snapshot().head).toBe(1);
  });

  it("folds an event at or below the snapshot head into history only, never the projection", () => {
    const store = new ProjectStore();
    store.seed({ ...snapshot, head: 5 });
    // The snapshot already includes seq 3; the replay still delivers it for the timeline.
    const applied = store.apply(event({ seq: 3 }));
    expect(applied).toBe(true);
    const view = store.snapshot();
    expect(view.tickets.get("T-1")?.state).toBe("ready");
    expect(view.head).toBe(5);
    expect(view.timelines.get("T-1")?.map((e) => e.seq)).toEqual([3]);
    expect(store.cursor()).toBe(3);
  });

  it("reports history ready only once the replay reaches the first snapshot's head", () => {
    const store = new ProjectStore();
    expect(store.snapshot().historyReady).toBe(false);
    store.seed({ ...snapshot, head: 2 });
    expect(store.snapshot().historyReady).toBe(false);
    store.apply(event({ seq: 1 }));
    expect(store.snapshot().historyReady).toBe(false);
    store.apply(event({ seq: 2, payload: { ticket: "T-1", from: "leased", to: "running" } }));
    expect(store.snapshot().historyReady).toBe(true);
    // An empty log has nothing to read.
    const empty = new ProjectStore();
    empty.seed({ ...snapshot, head: 0 });
    expect(empty.snapshot().historyReady).toBe(true);
  });

  it("replays when the log moves backward during a partial history replay", () => {
    const store = new ProjectStore();
    store.seed({ ...snapshot, head: 10 });
    store.apply(event({ seq: 1 }));
    expect(store.seed({ ...snapshot, head: 2 })).toBe("replay");
    expect(store.cursor()).toBe(0);
    store.apply(event({ seq: 1 }));
    store.apply(event({ seq: 2 }));
    // A live event after the new head reaches the projection immediately.
    expect(
      store.apply(event({ seq: 3, payload: { ticket: "T-1", from: "leased", to: "running" } })),
    ).toBe(true);
    expect(store.snapshot().tickets.get("T-1")?.state).toBe("running");
  });

  it("never folds the same event twice (a replayed overlap after a reconnect)", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    expect(store.apply(event({ seq: 1 }))).toBe(true);
    // Reconnect: a fresh snapshot, then the stream resumes from the cursor and may overlap.
    store.seed({ ...snapshot, head: 1, tickets: [{ ...snapshot.tickets[0], state: "leased" }] });
    expect(store.apply(event({ seq: 1 }))).toBe(false);
    expect(store.snapshot().timelines.get("T-1")).toHaveLength(1);
  });

  it("clears history when the server's log is behind the cursor (a different or reset project)", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    store.apply(event({ seq: 1 }));
    store.apply(event({ seq: 2, payload: { ticket: "T-1", from: "leased", to: "running" } }));
    expect(store.seed({ ...snapshot, head: 1 })).toBe("replay");
    expect(store.cursor()).toBe(0);
    expect(store.snapshot().timelines.size).toBe(0);
  });

  it("folds submission, escalation and approval activity from the log", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    store.apply(event({ seq: 1, kind: "ticket.submitted", payload: { ticket: "T-1", summary: "did it" } }));
    store.apply(
      event({ seq: 2, kind: "approval.requested", payload: { ticket: "T-1", requested_of: "agent:w", note: "rm -rf" } }),
    );
    let act = store.snapshot().activity.get("T-1");
    expect(act?.submission).toBe("did it");
    expect(act?.submissionSeq).toBe(1);
    expect(act?.pendingApproval?.note).toBe("rm -rf");
    store.apply(event({ seq: 3, kind: "approval.decided", payload: { ticket: "T-1", approved: true } }));
    store.apply(event({ seq: 4, kind: "ticket.escalated", payload: { ticket: "T-1", reason: "out of attempts" } }));
    act = store.snapshot().activity.get("T-1");
    expect(act?.pendingApproval).toBeUndefined();
    expect(act?.escalation?.reason).toBe("out of attempts");
    expect(act?.submissionSeq).toBe(1);
  });

  it("advances submissionSeq on newer ticket.submitted events and clears it on replay reset", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    store.apply(event({ seq: 4, kind: "ticket.submitted", payload: { ticket: "T-1", summary: "candidate A" } }));
    expect(store.snapshot().activity.get("T-1")?.submissionSeq).toBe(4);
    store.apply(event({ seq: 9, kind: "ticket.submitted", payload: { ticket: "T-1", summary: "candidate B" } }));
    expect(store.snapshot().activity.get("T-1")?.submissionSeq).toBe(9);
    expect(store.snapshot().activity.get("T-1")?.submission).toBe("candidate B");
    expect(store.seed({ ...snapshot, head: 2 })).toBe("replay");
    expect(store.snapshot().activity.get("T-1")).toBeUndefined();
  });

  it("applies events strictly in increasing seq order and keeps head monotonic", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    store.apply(event({ seq: 1, payload: { ticket: "T-1", from: "ready", to: "leased" } }));
    store.apply(
      event({
        seq: 2,
        kind: "ticket.closed",
        payload: { ticket: "T-1", reason: "done" },
      }),
    );
    const view = store.snapshot();
    expect(view.head).toBe(2);
    expect(view.tickets.get("T-1")?.state).toBe("closed");
    expect(view.recentEvents).toHaveLength(2);
  });

  it("adds a minimal partial ticket on ticket.created for an unseen id", () => {
    const store = new ProjectStore();
    store.seed({ ...snapshot, tickets: [] });
    store.apply(
      event({
        seq: 1,
        kind: "ticket.created",
        subject: "T-2",
        payload: { ticket: "T-2", title: "new work", parent: null },
      }),
    );
    const created = store.snapshot().tickets.get("T-2");
    expect(created?.objective).toBe("new work");
    expect(created?.state).toBe("draft");
  });

  it("marks a ticket escalated on ticket.escalated", () => {
    const store = new ProjectStore();
    store.seed(snapshot);
    store.apply(
      event({ seq: 1, kind: "ticket.escalated", payload: { ticket: "T-1", reason: "stuck" } }),
    );
    expect(store.snapshot().tickets.get("T-1")?.state).toBe("escalated");
  });

  it("upserts live ticket.updated evidence_attached by (ticket, artifact) without duplicates", () => {
    const store = new ProjectStore();
    store.seed({
      ...snapshot,
      head: 2,
      evidence: [
        {
          ticket: "T-1",
          kind: "command_output",
          artifact: "ART-000000000001",
          produced_by: "agent:w1",
          ts: "2026-01-01T00:00:00Z",
          summary: "initial output",
        },
      ],
    });
    // Live update re-attaching the same (T-1, ART-000000000001) replaces in place rather than duplicating.
    store.apply(
      event({
        seq: 3,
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
              summary: "submission evidence",
            },
          },
        },
      }),
    );
    // Live update attaching a new artifact appends cleanly; re-attaching it again still upserts.
    store.apply(
      event({
        seq: 4,
        kind: "ticket.updated",
        subject: "T-1",
        actor: "agent:w1",
        ts: "2026-01-01T00:02:00Z",
        payload: {
          ticket: "T-1",
          fields: {
            evidence_attached: {
              kind: "review",
              artifact: "ART-000000000002",
              summary: "second artifact",
            },
          },
        },
      }),
    );
    store.apply(
      event({
        seq: 5,
        kind: "ticket.updated",
        subject: "T-1",
        actor: "agent:w1",
        ts: "2026-01-01T00:03:00Z",
        payload: {
          ticket: "T-1",
          fields: {
            evidence_attached: {
              kind: "review",
              artifact: "ART-000000000002",
              summary: "updated second artifact",
            },
          },
        },
      }),
    );
    // The same artifact on a different ticket stays a distinct row.
    store.apply(
      event({
        seq: 6,
        kind: "ticket.updated",
        subject: "T-2",
        actor: "agent:w2",
        ts: "2026-01-01T00:04:00Z",
        payload: {
          ticket: "T-2",
          fields: {
            evidence_attached: {
              kind: "review",
              artifact: "ART-000000000001",
              summary: "other ticket reference",
            },
          },
        },
      }),
    );

    const evidence = store.snapshot().evidence;
    expect(evidence).toHaveLength(3);
    expect(evidence).toEqual([
      {
        ticket: "T-1",
        kind: "review",
        artifact: "ART-000000000001",
        produced_by: "agent:w1",
        ts: "2026-01-01T00:01:00Z",
        summary: "submission evidence",
      },
      {
        ticket: "T-1",
        kind: "review",
        artifact: "ART-000000000002",
        produced_by: "agent:w1",
        ts: "2026-01-01T00:03:00Z",
        summary: "updated second artifact",
      },
      {
        ticket: "T-2",
        kind: "review",
        artifact: "ART-000000000001",
        produced_by: "agent:w2",
        ts: "2026-01-01T00:04:00Z",
        summary: "other ticket reference",
      },
    ]);
  });

  it("flips historyReady false when reconnect seed advances head past historySeq until SSE replay catches up without timeline duplicates", () => {
    const store = new ProjectStore();
    store.seed({ ...snapshot, head: 2 });
    store.apply(event({ seq: 1, payload: { ticket: "T-1", from: "ready", to: "leased" } }));
    store.apply(event({ seq: 2, payload: { ticket: "T-1", from: "leased", to: "running" } }));
    expect(store.snapshot().historyReady).toBe(true);
    expect(store.snapshot().timelines.get("T-1")?.map((e) => e.seq)).toEqual([1, 2]);

    // Server restarts after committing offline events 3 and 4.
    expect(store.seed({ ...snapshot, head: 4 })).toBe("resume");
    expect(store.snapshot().historyReady).toBe(false);

    // Overlapping replay of seq 2 is ignored (no duplicate timeline event).
    expect(store.apply(event({ seq: 2, payload: { ticket: "T-1", from: "leased", to: "running" } }))).toBe(false);
    expect(store.snapshot().historyReady).toBe(false);
    expect(store.snapshot().timelines.get("T-1")?.map((e) => e.seq)).toEqual([1, 2]);

    // Catching up through seq 3 keeps historyReady false until seq 4 reaches head.
    expect(
      store.apply(event({ seq: 3, kind: "ticket.submitted", payload: { ticket: "T-1", summary: "offline work" } })),
    ).toBe(true);
    expect(store.snapshot().historyReady).toBe(false);

    expect(store.apply(event({ seq: 4, payload: { ticket: "T-1", from: "running", to: "submitted" } }))).toBe(true);
    const view = store.snapshot();
    expect(view.historyReady).toBe(true);
    expect(view.timelines.get("T-1")?.map((e) => e.seq)).toEqual([1, 2, 3, 4]);
    expect(view.activity.get("T-1")?.submissionSeq).toBe(3);
  });

  it("starts with workers === null before the first seed", () => {
    const store = new ProjectStore();
    expect(store.snapshot().workers).toBeNull();
  });

  it("seeds authoritative workers booleans (true and false for --no-workers)", () => {
    const enabled = new ProjectStore();
    enabled.seed({ ...snapshot, workers: true });
    expect(enabled.snapshot().workers).toBe(true);

    const disabled = new ProjectStore();
    disabled.seed({ ...snapshot, workers: false });
    expect(disabled.snapshot().workers).toBe(false);
  });

  it("fails closed to workers === null when GET /state omits workers or sends malformed values", () => {
    const omitted = new ProjectStore();
    omitted.seed(stateSnapshot({ workers: undefined }));
    expect(omitted.snapshot().workers).toBeNull();

    const explicitUndefined = new ProjectStore();
    explicitUndefined.seed({ ...snapshot, workers: undefined });
    expect(explicitUndefined.snapshot().workers).toBeNull();

    for (const malformed of ["true", "false", 1, 0, null, {}, [], Number.NaN]) {
      const store = new ProjectStore();
      store.seed({ ...snapshot, workers: malformed } as unknown as StateSnapshot);
      expect(store.snapshot().workers).toBeNull();
    }
  });

  it("updates workers across reconnect seeds and never carries over stale true", () => {
    const store = new ProjectStore();
    expect(store.seed({ ...snapshot, head: 1, workers: true })).toBe("resume");
    expect(store.snapshot().workers).toBe(true);

    // Server restarted with --no-workers.
    expect(store.seed({ ...snapshot, head: 2, workers: false })).toBe("resume");
    expect(store.snapshot().workers).toBe(false);

    // Workers restored.
    expect(store.seed({ ...snapshot, head: 3, workers: true })).toBe("resume");
    expect(store.snapshot().workers).toBe(true);

    // Missing workers must fail closed to null rather than keeping stale true.
    expect(store.seed(stateSnapshot({ head: 4, workers: undefined }))).toBe("resume");
    expect(store.snapshot().workers).toBeNull();

    // Malformed workers must also fail closed to null rather than keeping stale true.
    expect(store.seed({ ...snapshot, head: 5, workers: true })).toBe("resume");
    expect(store.snapshot().workers).toBe(true);
    expect(store.seed({ ...snapshot, head: 6, workers: "true" } as unknown as StateSnapshot)).toBe("resume");
    expect(store.snapshot().workers).toBeNull();

    expect(store.seed({ ...snapshot, head: 7, workers: true })).toBe("resume");
    expect(store.seed({ ...snapshot, head: 8, workers: 1 } as unknown as StateSnapshot)).toBe("resume");
    expect(store.snapshot().workers).toBeNull();
  });

  it("updates workers cleanly on replay reset while clearing history", () => {
    const store = new ProjectStore();
    store.seed({ ...snapshot, head: 0, workers: true });
    store.apply(event({ seq: 1, kind: "ticket.submitted", payload: { ticket: "T-1", summary: "first run" } }));
    store.apply(event({ seq: 2, payload: { ticket: "T-1", from: "ready", to: "submitted" } }));
    expect(store.snapshot().workers).toBe(true);
    expect(store.cursor()).toBe(2);

    // Server reset with smaller head and --no-workers.
    expect(store.seed({ ...snapshot, head: 1, workers: false })).toBe("replay");
    const afterReplay = store.snapshot();
    expect(afterReplay.workers).toBe(false);
    expect(afterReplay.head).toBe(1);
    expect(afterReplay.historyReady).toBe(false);
    expect(afterReplay.timelines.size).toBe(0);
    expect(afterReplay.activity.size).toBe(0);
    expect(afterReplay.recentEvents).toEqual([]);
    expect(store.cursor()).toBe(0);

    // Catch up then reset again with missing/malformed workers: never keeps stale true.
    store.apply(event({ seq: 1 }));
    store.apply(event({ seq: 2 }));
    expect(store.seed({ ...snapshot, head: 1, workers: true })).toBe("replay");
    expect(store.snapshot().workers).toBe(true);
    store.apply(event({ seq: 1 }));
    store.apply(event({ seq: 2 }));
    expect(store.seed({ ...snapshot, head: 0, workers: null } as unknown as StateSnapshot)).toBe("replay");
    expect(store.snapshot().workers).toBeNull();
    expect(store.snapshot().historyReady).toBe(true);
  });

  it("preserves workers, revision ordering, and #89 evidence deduplication across SSE apply events", () => {
    const store = new ProjectStore();
    store.seed({
      ...snapshot,
      head: 2,
      workers: false,
      evidence: [
        {
          ticket: "T-1",
          kind: "command_output",
          artifact: "ART-000000000001",
          produced_by: "agent:w1",
          ts: "2026-01-01T00:00:00Z",
          summary: "initial output",
        },
      ],
    });

    // Replay up to head leaves projection & workers untouched.
    expect(store.apply(event({ seq: 1, payload: { ticket: "T-1", from: "ready", to: "leased" } }))).toBe(true);
    expect(store.apply(event({ seq: 2, payload: { ticket: "T-1", from: "leased", to: "running" } }))).toBe(true);
    expect(store.snapshot().workers).toBe(false);
    expect(store.snapshot().historyReady).toBe(true);
    expect(store.snapshot().head).toBe(2);

    // Live SSE update upserts evidence by (ticket, artifact) without overwriting workers.
    expect(
      store.apply(
        event({
          seq: 3,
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
                summary: "deduped submission evidence",
              },
            },
          },
        }),
      ),
    ).toBe(true);
    expect(store.apply(event({ seq: 4, payload: { ticket: "T-1", from: "running", to: "submitted" } }))).toBe(true);

    // Duplicate and out-of-order events are ignored without mutating head, timelines, evidence, or workers.
    expect(store.apply(event({ seq: 4, payload: { ticket: "T-1", from: "submitted", to: "closed" } }))).toBe(false);
    expect(store.apply(event({ seq: 3, payload: { ticket: "T-1", from: "ready", to: "cancelled" } }))).toBe(false);

    const view = store.snapshot();
    expect(view.workers).toBe(false);
    expect(view.head).toBe(4);
    expect(store.cursor()).toBe(4);
    expect(view.tickets.get("T-1")?.state).toBe("submitted");
    expect(view.timelines.get("T-1")?.map((e) => e.seq)).toEqual([1, 2, 3, 4]);
    expect(view.evidence).toEqual([
      {
        ticket: "T-1",
        kind: "review",
        artifact: "ART-000000000001",
        produced_by: "agent:w1",
        ts: "2026-01-01T00:01:00Z",
        summary: "deduped submission evidence",
      },
    ]);
  });

  it("fails closed to NaN expiresAt on malformed lease timestamps without corrupting store invariants", () => {
    const store = new ProjectStore();
    const baseLease = {
      ticket: "T-1",
      holder: "agent:w1",
      authority: null,
      resources: [],
      acquired: "2026-01-01T00:00:00Z",
      heartbeat: "2026-01-01T00:00:00Z",
      ttl_seconds: 600,
      epoch: 1,
    };
    store.seed({
      ...snapshot,
      head: 1,
      workers: true,
      leases: [
        { ...baseLease, id: "L-valid" },
        { ...baseLease, id: "L-bad-heartbeat", heartbeat: "not-a-timestamp" },
        { ...baseLease, id: "L-bad-ttl-null", ttl_seconds: null as unknown as number },
        { ...baseLease, id: "L-bad-ttl-str", ttl_seconds: "600" as unknown as number },
        { ...baseLease, id: "L-bad-ttl-nan", ttl_seconds: Number.NaN },
        { ...baseLease, id: "L-bad-ttl-inf", ttl_seconds: Number.POSITIVE_INFINITY },
        { ...baseLease, id: "L-bad-ttl-neg", ttl_seconds: -30 },
      ],
    });

    const view = store.snapshot();
    expect(view.workers).toBe(true);
    expect(view.head).toBe(1);
    expect(view.leases.get("L-valid")?.expiresAt).toBe(Date.parse("2026-01-01T00:10:00Z"));
    for (const id of [
      "L-bad-heartbeat",
      "L-bad-ttl-null",
      "L-bad-ttl-str",
      "L-bad-ttl-nan",
      "L-bad-ttl-inf",
      "L-bad-ttl-neg",
    ]) {
      const expiresAt = view.leases.get(id)?.expiresAt;
      expect(Number.isNaN(expiresAt)).toBe(true);
    }

    // Live malformed heartbeat timestamp also yields NaN without corrupting workers or throwing.
    store.apply(
      event({
        seq: 2,
        kind: "ticket.heartbeat",
        payload: { ticket: "T-1", lease: "L-valid", holder: "agent:w1", expires_at: "not-a-date" },
      }),
    );
    expect(Number.isNaN(store.snapshot().leases.get("L-valid")?.expiresAt)).toBe(true);
    expect(store.snapshot().workers).toBe(true);
  });
});

describe("normalizeWorkers", () => {
  it("accepts only strict booleans and fails closed to null", () => {
    expect(normalizeWorkers(true)).toBe(true);
    expect(normalizeWorkers(false)).toBe(false);
    expect(normalizeWorkers(undefined)).toBeNull();
    expect(normalizeWorkers(null)).toBeNull();
    expect(normalizeWorkers("true")).toBeNull();
    expect(normalizeWorkers("false")).toBeNull();
    expect(normalizeWorkers(1)).toBeNull();
    expect(normalizeWorkers(0)).toBeNull();
    expect(normalizeWorkers({})).toBeNull();
    expect(normalizeWorkers([])).toBeNull();
  });
});
