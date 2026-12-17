import { describe, expect, it } from "vitest";
import { ProjectStore } from "./store";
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
});
