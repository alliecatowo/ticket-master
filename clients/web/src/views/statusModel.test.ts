import { createElement } from "react";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { TicketmasterClient } from "../api/client";
import { ProjectStore, type LiveLease, type ProjectStoreSnapshot } from "../api/store";
import type { Lease, StateSnapshot, WireEvent } from "../api/types";
import { TicketmasterProvider } from "../hooks/useTicketmaster";
import { event, stateSnapshot, ticket, type WireStateSnapshot } from "../test/fixtures";
import { StatusView } from "./StatusView";
import { buildStatusReport, buildStatusSummary, serverWorkersOf } from "./statusModel";

function ev(seq: number, kind: string): WireEvent {
  return {
    seq,
    ts: "2026-01-01T00:00:00Z",
    kind,
    subject: "T-1",
    actor: "human:allie",
    session: null,
    causation: null,
    correlation: null,
    payload: {},
  };
}

function makeLease(overrides: Partial<Lease> = {}): Lease {
  return {
    id: "L-1",
    ticket: "T-1",
    holder: "agent:worker-1",
    authority: null,
    resources: [],
    acquired: "2026-01-01T00:50:00Z",
    heartbeat: "2026-01-01T00:55:00Z",
    ttl_seconds: 600,
    epoch: 1,
    ...overrides,
  };
}

function seededStore(
  snapOverrides: Partial<WireStateSnapshot> = {},
  events: WireEvent[] = [],
): ProjectStoreSnapshot {
  const store = new ProjectStore();
  store.seed(stateSnapshot({ head: 0, tickets: [], leases: [], ...snapOverrides }));
  for (const e of events) store.apply(e);
  return store.snapshot();
}

function withRawWorkers(base: ProjectStoreSnapshot, workers: unknown): ProjectStoreSnapshot {
  return { ...base, workers } as unknown as ProjectStoreSnapshot;
}

function withoutWorkers(base: ProjectStoreSnapshot): ProjectStoreSnapshot {
  const copy = { ...base } as Record<string, unknown>;
  delete copy.workers;
  return copy as unknown as ProjectStoreSnapshot;
}

describe("stateSnapshot fixture", () => {
  it("defaults to fail-closed workers: false matching tm-server wire shape", () => {
    const snap = stateSnapshot();
    expect(Object.prototype.hasOwnProperty.call(snap, "workers")).toBe(true);
    expect(snap.workers).toBe(false);
    expect(JSON.parse(JSON.stringify(snap)).workers).toBe(false);
  });

  it("omits workers when overrides specifies workers: undefined", () => {
    const snap = stateSnapshot({ workers: undefined });
    expect(Object.prototype.hasOwnProperty.call(snap, "workers")).toBe(false);
    expect(snap.workers).toBeUndefined();
    expect("workers" in JSON.parse(JSON.stringify(snap))).toBe(false);
  });
});

describe("buildStatusReport", () => {
  it("buckets known event kinds into the right section", () => {
    const report = buildStatusReport([
      ev(1, "ticket.closed"),
      ev(2, "ticket.reopened"),
      ev(3, "ticket.audit_rejected"),
      ev(4, "ticket.retry_scheduled"),
      ev(5, "doc.reconciled"),
      ev(6, "harness.benchmarked"),
      ev(7, "ticket.escalated"),
      ev(8, "approval.requested"),
      ev(9, "ticket.budget_exhausted"),
    ]);
    expect(report.closed).toHaveLength(1);
    expect(report.repaired).toHaveLength(3);
    expect(report.reconciled).toHaveLength(1);
    expect(report.benchmarked).toHaveLength(1);
    expect(report.needsYou).toHaveLength(3);
  });

  it("ignores event kinds it doesn't classify", () => {
    const report = buildStatusReport([ev(1, "ticket.heartbeat"), ev(2, "presence.updated")]);
    expect(Object.values(report).every((bucket) => bucket.length === 0)).toBe(true);
  });

  it("returns empty buckets for an empty event list", () => {
    const report = buildStatusReport([]);
    expect(report.closed).toEqual([]);
    expect(report.repaired).toEqual([]);
    expect(report.reconciled).toEqual([]);
    expect(report.benchmarked).toEqual([]);
    expect(report.needsYou).toEqual([]);
  });
});

describe("serverWorkersOf", () => {
  const base = seededStore({ workers: undefined });

  it("returns true or false for strict booleans on the store", () => {
    expect(serverWorkersOf(withRawWorkers(base, true))).toBe(true);
    expect(serverWorkersOf(withRawWorkers(base, false))).toBe(false);
  });

  it("returns null for missing, undefined, null, or malformed store values", () => {
    expect(serverWorkersOf(withoutWorkers(base))).toBeNull();
    expect(serverWorkersOf(withRawWorkers(base, undefined))).toBeNull();
    expect(serverWorkersOf(withRawWorkers(base, null))).toBeNull();
    for (const malformed of ["true", "false", 1, 0, {}]) {
      expect(serverWorkersOf(withRawWorkers(base, malformed))).toBeNull();
    }
  });

  it("accepts strict boolean overrides and rejects missing/null/malformed overrides", () => {
    const missing = withoutWorkers(base);
    expect(serverWorkersOf(missing, true)).toBe(true);
    expect(serverWorkersOf(missing, false)).toBe(false);
    expect(serverWorkersOf(missing, undefined)).toBeNull();
    expect(serverWorkersOf(missing, null)).toBeNull();
    for (const malformed of ["true", "false", 1, 0, {}]) {
      expect(serverWorkersOf(missing, malformed as unknown as boolean)).toBeNull();
    }
  });
});

describe("buildStatusSummary", () => {
  const NOW = Date.parse("2026-01-01T01:00:00Z");

  it("reports initialError and bad tone when unloaded with an error, never faking event #0", () => {
    const empty = new ProjectStore().snapshot();
    const summary = buildStatusSummary({
      store: empty,
      status: "connecting",
      loaded: false,
      now: NOW,
      error: "Couldn't reach tm serve. Is it still running?",
    });
    expect(summary.initialError).toBe(true);
    expect(summary.stale).toBe(false);
    expect(summary.subtitle).not.toContain("At event #0");
    expect(summary.emptySectionHint).not.toBe("Nothing here yet.");
    expect(summary.workers.state).toBe("error");
    expect(summary.workers.tone).toBe("bad");
    expect(summary.workers.serverWorkers).toBeNull();
    expect(summary.workers.activeLeases).toEqual([]);
  });

  it("reports connecting with muted tone before initial load when there is no error, never faking event #0", () => {
    const empty = new ProjectStore().snapshot();
    const summary = buildStatusSummary({
      store: empty,
      status: "connecting",
      loaded: false,
      now: NOW,
      error: null,
      serverWorkers: true,
    });
    expect(summary.initialError).toBe(false);
    expect(summary.stale).toBe(false);
    expect(summary.subtitle).not.toContain("At event #0");
    expect(summary.emptySectionHint).not.toBe("Nothing here yet.");
    expect(summary.workers.state).toBe("connecting");
    expect(summary.workers.tone).toBe("muted");
    expect(summary.workers.serverWorkers).toBeNull();
    expect(summary.workers.activeLeases).toEqual([]);
  });

  it("marks loaded non-live status stale, clears serverWorkers even if store.workers was true, and uses warn tone", () => {
    const store = seededStore({
      head: 12,
      workers: true,
      tickets: [ticket({ id: "T-1", state: "running" })],
      leases: [makeLease({ ticket: "T-1", heartbeat: "2026-01-01T00:59:00Z", ttl_seconds: 600 })],
    });
    const summary = buildStatusSummary({
      store,
      status: "reconnecting",
      loaded: true,
      now: NOW,
      error: "The event stream closed.",
    });
    expect(summary.stale).toBe(true);
    expect(summary.initialError).toBe(false);
    expect(summary.workers.state).toBe("stale");
    expect(summary.workers.serverWorkers).toBeNull();
    expect(summary.workers.tone).toBe("warn");
    expect(summary.emptySectionHint).not.toBe("Nothing here yet.");
    expect(summary.emptySectionHint).toMatch(/reconnect|disconnect|stale|out of date|paused/i);
    expect(summary.subtitle).toMatch(/reconnect|stale|out of date/i);

    // Same fail-closed stale behavior when historyReady is already true before drop.
    const caughtUpStore = seededStore({
      head: 0,
      workers: true,
      tickets: [],
      leases: [],
    });
    expect(caughtUpStore.historyReady).toBe(true);
    const staleCaughtUp = buildStatusSummary({
      store: caughtUpStore,
      status: "reconnecting",
      loaded: true,
      now: NOW,
      serverWorkers: true,
    });
    expect(staleCaughtUp.stale).toBe(true);
    expect(staleCaughtUp.initialError).toBe(false);
    expect(staleCaughtUp.workers.state).toBe("stale");
    expect(staleCaughtUp.workers.serverWorkers).toBeNull();
    expect(staleCaughtUp.workers.tone).toBe("warn");
    expect(staleCaughtUp.emptySectionHint).not.toBe("Nothing here yet.");
  });

  it("reports live catch-up while historyReady is false and does not emit good tone for idle until caught up", () => {
    const store = seededStore({ head: 25, workers: true, tickets: [] });
    expect(store.historyReady).toBe(false);
    const catchingUp = buildStatusSummary({
      store,
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(catchingUp.stale).toBe(false);
    expect(catchingUp.initialError).toBe(false);
    expect(catchingUp.catchingUp).toBe(true);
    expect(catchingUp.connectionLabel).toBe("Live (catching up)");
    expect(catchingUp.emptySectionHint).not.toBe("Nothing here yet.");
    expect(catchingUp.emptySectionHint).toMatch(/catch(?:ing)? up/i);
    expect(catchingUp.workers.state).toBe("idle");
    expect(catchingUp.workers.tone).not.toBe("good");
  });

  it("reports --no-workers (workers: false) with no leases as disabled with muted tone when empty and warn tone when ready tickets exist", () => {
    const emptyDisabled = buildStatusSummary({
      store: seededStore({ workers: false, tickets: [ticket({ id: "T-1", state: "closed" })] }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(emptyDisabled.stale).toBe(false);
    expect(emptyDisabled.catchingUp).toBe(false);
    expect(emptyDisabled.workers.state).toBe("disabled");
    expect(emptyDisabled.workers.tone).toBe("muted");
    expect(emptyDisabled.workers.serverWorkers).toBe(false);
    expect(emptyDisabled.workers.readyTicketIds).toEqual([]);

    const queuedDisabled = buildStatusSummary({
      store: seededStore({ workers: false, tickets: [ticket({ id: "T-1", state: "ready" })] }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(queuedDisabled.workers.state).toBe("disabled");
    expect(queuedDisabled.workers.tone).toBe("warn");
    expect(queuedDisabled.workers.serverWorkers).toBe(false);
    expect(queuedDisabled.workers.readyTicketIds).toEqual(["T-1"]);
  });

  it("reports external_working with warn tone when workers: false has an active external lease", () => {
    const store = seededStore({
      workers: false,
      tickets: [ticket({ id: "T-1", state: "running" })],
      leases: [makeLease({ id: "L-ext", ticket: "T-1", heartbeat: "2026-01-01T00:59:00Z", ttl_seconds: 600 })],
    });
    const summary = buildStatusSummary({
      store,
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(summary.workers.state).toBe("external_working");
    expect(summary.workers.tone).toBe("warn");
    expect(summary.workers.serverWorkers).toBe(false);
    expect(summary.workers.activeLeases.map((l: LiveLease) => l.id)).toEqual(["L-ext"]);
    expect(summary.workers.expiredLeases).toEqual([]);
    expect(summary.workers.lapsedTicketIds).toEqual([]);
  });

  it("fails closed to unknown with warn tone (never idle/good) when /state.workers is missing or malformed", () => {
    const missingEmpty = buildStatusSummary({
      store: seededStore({ workers: undefined, tickets: [] }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(missingEmpty.workers.state).toBe("unknown");
    expect(missingEmpty.workers.tone).toBe("warn");
    expect(missingEmpty.workers.serverWorkers).toBeNull();

    const missingQueued = buildStatusSummary({
      store: seededStore({ workers: undefined, tickets: [ticket({ id: "T-1", state: "ready" })] }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(missingQueued.workers.state).toBe("unknown");
    expect(missingQueued.workers.tone).toBe("warn");
    expect(missingQueued.workers.serverWorkers).toBeNull();
    expect(missingQueued.workers.readyTicketIds).toEqual(["T-1"]);

    const base = seededStore({ workers: undefined, tickets: [] });
    for (const malformed of ["true", "false", 1, 0, {}]) {
      const fromMalformed = buildStatusSummary({
        store: withRawWorkers(base, malformed),
        status: "live",
        loaded: true,
        now: NOW,
      });
      expect(fromMalformed.workers.state).toBe("unknown");
      expect(fromMalformed.workers.tone).toBe("warn");
      expect(fromMalformed.workers.serverWorkers).toBeNull();
    }
  });

  it("reports lapsed with bad tone for expired leases (at/past now or NaN expiresAt) and lease-less leased/running tickets, even when workers: true and other active leases exist", () => {
    // 1. Exact expiry boundary (00:50:00Z + 600s === 01:00:00Z === NOW) is expired.
    const exactBoundary = seededStore({
      workers: true,
      tickets: [ticket({ id: "T-1", state: "running" })],
      leases: [makeLease({ id: "L-exp", ticket: "T-1", heartbeat: "2026-01-01T00:50:00Z", ttl_seconds: 600 })],
    });
    const boundarySummary = buildStatusSummary({
      store: exactBoundary,
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(boundarySummary.workers.state).toBe("lapsed");
    expect(boundarySummary.workers.tone).toBe("bad");
    expect(boundarySummary.workers.activeLeases).toEqual([]);
    expect(boundarySummary.workers.expiredLeases.map((l: LiveLease) => l.id)).toEqual(["L-exp"]);

    // 2. NaN expiresAt (invalid heartbeat timestamp) is treated as expired/lapsed, never active.
    const nanStore = seededStore({
      workers: true,
      tickets: [ticket({ id: "T-1", state: "running" })],
      leases: [makeLease({ id: "L-nan", ticket: "T-1", heartbeat: "not-a-timestamp", ttl_seconds: 600 })],
    });
    expect(Number.isNaN(nanStore.leases.get("L-nan")!.expiresAt)).toBe(true);
    const nanSummary = buildStatusSummary({
      store: nanStore,
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(nanSummary.workers.state).toBe("lapsed");
    expect(nanSummary.workers.tone).toBe("bad");
    expect(nanSummary.workers.activeLeases).toEqual([]);
    expect(nanSummary.workers.expiredLeases.map((l: LiveLease) => l.id)).toEqual(["L-nan"]);

    // 3. leased/running tickets without any lease record produce lapsedTicketIds and lapsed/bad.
    const noLeaseStore = seededStore({
      workers: true,
      tickets: [
        ticket({ id: "T-1", state: "leased" }),
        ticket({ id: "T-2", state: "running" }),
      ],
      leases: [],
    });
    const noLeaseSummary = buildStatusSummary({
      store: noLeaseStore,
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(noLeaseSummary.workers.state).toBe("lapsed");
    expect(noLeaseSummary.workers.tone).toBe("bad");
    expect(noLeaseSummary.workers.lapsedTicketIds).toEqual(["T-1", "T-2"]);

    // 4. Even when workers: true AND another active lease exists, expired/lapsed still yields lapsed + bad!
    const mixedStore = seededStore({
      workers: true,
      tickets: [
        ticket({ id: "T-1", state: "closed" }),
        ticket({ id: "T-2", state: "running" }),
        ticket({ id: "T-3", state: "running" }),
        ticket({ id: "T-4", state: "running" }),
      ],
      leases: [
        // Live lease on already-closed ticket is ignored.
        makeLease({ id: "L-closed", ticket: "T-1", heartbeat: "2026-01-01T00:59:00Z", ttl_seconds: 600 }),
        // Active live lease on T-2.
        makeLease({ id: "L-live", ticket: "T-2", heartbeat: "2026-01-01T00:59:00Z", ttl_seconds: 600 }),
        // Past-now expired lease on T-4.
        makeLease({ id: "L-old", ticket: "T-4", heartbeat: "2026-01-01T00:00:00Z", ttl_seconds: 60 }),
      ],
    });
    const mixedSummary = buildStatusSummary({
      store: mixedStore,
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(mixedSummary.workers.state).toBe("lapsed");
    expect(mixedSummary.workers.tone).toBe("bad");
    expect(mixedSummary.workers.activeLeases.map((l: LiveLease) => l.id)).toEqual(["L-live"]);
    expect(mixedSummary.workers.expiredLeases.map((l: LiveLease) => l.id)).toEqual(["L-old"]);
    expect(mixedSummary.workers.lapsedTicketIds).toContain("T-3");
  });

  it("distinguishes workers: true queued (warn), active working (good), and caught-up idle (good)", () => {
    const queued = buildStatusSummary({
      store: seededStore({ workers: true, tickets: [ticket({ id: "T-2", state: "ready" })] }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(queued.workers.state).toBe("queued");
    expect(queued.workers.tone).toBe("warn");
    expect(queued.workers.serverWorkers).toBe(true);
    expect(queued.workers.readyTicketIds).toEqual(["T-2"]);

    const working = buildStatusSummary({
      store: seededStore({
        workers: true,
        tickets: [ticket({ id: "T-2", state: "running" })],
        leases: [makeLease({ id: "L-live", ticket: "T-2", heartbeat: "2026-01-01T00:55:00Z", ttl_seconds: 600 })],
      }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(working.workers.state).toBe("working");
    expect(working.workers.tone).toBe("good");
    expect(working.workers.activeLeases.map((l: LiveLease) => l.id)).toEqual(["L-live"]);

    const idle = buildStatusSummary({
      store: seededStore({ workers: true, head: 0, tickets: [] }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(idle.stale).toBe(false);
    expect(idle.initialError).toBe(false);
    expect(idle.catchingUp).toBe(false);
    expect(idle.workers.state).toBe("idle");
    expect(idle.workers.tone).toBe("good");
    expect(idle.workers.serverWorkers).toBe(true);
  });

  it("supports explicit serverWorkers override when store.workers is unreported", () => {
    const unreported = seededStore({ workers: undefined, head: 0, tickets: [] });
    const enabled = buildStatusSummary({
      store: unreported,
      status: "live",
      loaded: true,
      now: NOW,
      serverWorkers: true,
    });
    expect(enabled.workers.state).toBe("idle");
    expect(enabled.workers.tone).toBe("good");
    expect(enabled.workers.serverWorkers).toBe(true);

    const disabled = buildStatusSummary({
      store: unreported,
      status: "live",
      loaded: true,
      now: NOW,
      serverWorkers: false,
    });
    expect(disabled.workers.state).toBe("disabled");
    expect(disabled.workers.tone).toBe("muted");
    expect(disabled.workers.serverWorkers).toBe(false);
  });

  it("ignores leftover lease rows on submitted or non-execution tickets so --no-workers does not falsely report external_working or lapsed", () => {
    // Real `Store::submit` transitions `running -> submitted` without deleting the lease row in
    // SQLite (`crates/tm-core/src/materialize.rs`), so `GET /state` returns prior lease rows for
    // `submitted` tickets. Neither an unexpired nor an expired submitted-ticket lease means a
    // worker is currently running or lapsed.
    const submittedUnexpired = buildStatusSummary({
      store: seededStore({
        workers: false,
        tickets: [
          ticket({ id: "T-1", state: "ready" }),
          ticket({ id: "T-2", state: "submitted" }),
        ],
        leases: [
          makeLease({
            id: "L-sub-fresh",
            ticket: "T-2",
            holder: "human:operator",
            heartbeat: "2026-01-01T00:59:00Z",
            ttl_seconds: 600,
          }),
        ],
      }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(submittedUnexpired.workers.state).toBe("disabled");
    expect(submittedUnexpired.workers.tone).toBe("warn");
    expect(submittedUnexpired.workers.activeLeases).toEqual([]);
    expect(submittedUnexpired.workers.expiredLeases).toEqual([]);
    expect(submittedUnexpired.workers.readyTicketIds).toEqual(["T-1"]);

    const submittedExpired = buildStatusSummary({
      store: seededStore({
        workers: true,
        tickets: [ticket({ id: "T-2", state: "submitted" })],
        leases: [
          makeLease({
            id: "L-sub-old",
            ticket: "T-2",
            holder: "worker:1",
            heartbeat: "2026-01-01T00:00:00Z",
            ttl_seconds: 60,
          }),
        ],
      }),
      status: "live",
      loaded: true,
      now: NOW,
    });
    expect(submittedExpired.workers.state).toBe("idle");
    expect(submittedExpired.workers.tone).toBe("good");
    expect(submittedExpired.workers.activeLeases).toEqual([]);
    expect(submittedExpired.workers.expiredLeases).toEqual([]);
  });
});

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function renderStatusWithFetch(fetchImpl: typeof fetch) {
  const client = new TicketmasterClient({ fetchImpl });
  return render(
    createElement(
      MemoryRouter,
      { initialEntries: ["/status"] },
      createElement(TicketmasterProvider, { client, children: createElement(StatusView) }),
    ),
  );
}

interface FakeServerHarness {
  fetchImpl: typeof fetch;
  requestedUrls: string[];
  getStateCalls: () => number;
  pushEvent: (ev: WireEvent) => void;
  closeLatestSse: () => void;
  closeAllSse: () => void;
  hasOpenSse: () => boolean;
}

function createFakeServer(options: {
  getState: (callNumber: number) => Response | Promise<Response>;
  healthResponse?: () => Response;
  presenceResponse?: () => Response | Promise<Response>;
}): FakeServerHarness {
  const requestedUrls: string[] = [];
  let stateCalls = 0;
  let latestPush: ((ev: WireEvent) => void) | null = null;
  let latestClose: (() => void) | null = null;
  const openClosers = new Set<() => void>();

  const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    requestedUrls.push(url);
    if (url.startsWith("/state")) {
      stateCalls += 1;
      return await options.getState(stateCalls);
    }
    if (url.startsWith("/health")) {
      return options.healthResponse ? options.healthResponse() : jsonResponse({ status: "ok", workers: true });
    }
    if (url.startsWith("/presence")) {
      return options.presenceResponse
        ? await options.presenceResponse()
        : jsonResponse({ participants: [], path_leases: [] });
    }
    if (url.startsWith("/events")) {
      const encoder = new TextEncoder();
      let closed = false;
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          const close = () => {
            if (closed) return;
            closed = true;
            openClosers.delete(close);
            if (latestClose === close) {
              latestClose = null;
              latestPush = null;
            }
            try {
              controller.close();
            } catch {
              // already closed
            }
          };
          latestClose = close;
          latestPush = (ev: WireEvent) => {
            if (closed) return;
            controller.enqueue(
              encoder.encode(`id: ${ev.seq}\nevent: ${ev.kind}\ndata: ${JSON.stringify(ev)}\n\n`),
            );
          };
          openClosers.add(close);
          init?.signal?.addEventListener("abort", close);
        },
        cancel() {
          closed = true;
        },
      });
      return new Response(stream, {
        status: 200,
        headers: { "content-type": "text/event-stream" },
      });
    }
    return jsonResponse({});
  }) as unknown as typeof fetch;

  return {
    fetchImpl,
    requestedUrls,
    getStateCalls: () => stateCalls,
    pushEvent(ev: WireEvent) {
      if (!latestPush) throw new Error("No open SSE stream to push event into");
      latestPush(ev);
    },
    closeLatestSse() {
      latestClose?.();
    },
    closeAllSse() {
      for (const close of [...openClosers]) close();
    },
    hasOpenSse: () => latestPush !== null,
  };
}

function assertFocusableTicketLink(container: HTMLElement, ticketId: string): HTMLElement {
  const matches = within(container)
    .getAllByRole("link")
    .filter((el) => el.getAttribute("href") === `/ticket/${ticketId}`);
  expect(matches.length).toBeGreaterThan(0);
  const link = matches[0];
  expect(link).toHaveTextContent(ticketId);
  link.focus();
  expect(document.activeElement).toBe(link);
  return link;
}

describe("StatusView DOM rendering & lifecycle", () => {
  const activeHarnesses: FakeServerHarness[] = [];

  afterEach(() => {
    for (const h of activeHarnesses) h.closeAllSse();
    activeHarnesses.length = 0;
    vi.restoreAllMocks();
  });

  function track(harness: FakeServerHarness): FakeServerHarness {
    activeHarnesses.push(harness);
    return harness;
  }

  it("does not misreport event #0 or 'Nothing here yet.' while connecting before GET /state resolves", () => {
    const server = track(
      createFakeServer({
        getState: () => new Promise<Response>(() => {}),
      }),
    );
    renderStatusWithFetch(server.fetchImpl);
    const view = screen.getByTestId("status-view");
    expect(view.textContent).not.toContain("At event #0");
    expect(view.textContent).not.toContain("Nothing here yet.");
    expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/connecting/i);
    expect(screen.queryByTestId("status-error-notice")).toBeNull();
    expect(screen.queryByTestId("status-stale-notice")).toBeNull();
    expect(server.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
  });

  it("renders status-error-notice and a focusable status-retry button on initial error that triggers reconnect without /health", async () => {
    let online = false;
    const server = track(
      createFakeServer({
        getState: (attempt) => {
          if (attempt === 1) throw new TypeError("Failed to fetch");
          online = true;
          return jsonResponse(stateSnapshot({ head: 0, workers: true, tickets: [], leases: [] }));
        },
        presenceResponse: () => {
          if (!online) throw new TypeError("Failed to fetch");
          return jsonResponse({ participants: [], path_leases: [] });
        },
      }),
    );

    renderStatusWithFetch(server.fetchImpl);

    const errorNotice = await screen.findByTestId("status-error-notice");
    expect(errorNotice).toBeInTheDocument();
    const view = screen.getByTestId("status-view");
    expect(view.textContent).not.toContain("At event #0");
    expect(view.textContent).not.toContain("Nothing here yet.");
    expect(server.getStateCalls()).toBe(1);

    const retryBtn = screen.getByTestId("status-retry");
    expect(retryBtn.tagName).toBe("BUTTON");
    expect(retryBtn).toBeEnabled();
    retryBtn.focus();
    expect(document.activeElement).toBe(retryBtn);

    fireEvent.click(retryBtn);

    await waitFor(() => expect(server.getStateCalls()).toBeGreaterThanOrEqual(2));
    await waitFor(() => expect(screen.queryByTestId("status-error-notice")).toBeNull());
    await waitFor(() => expect(screen.getByTestId("status-server-workers")).toHaveTextContent(/enabled/i));
    expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/idle/i);
    expect(server.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
  });

  it("uses authoritative GET /state workers: false (--no-workers) without fetching or deferring to /health", async () => {
    const snap = stateSnapshot({
      head: 0,
      workers: false,
      tickets: [ticket({ id: "T-1", state: "ready" })],
      leases: [],
    });
    const server = track(
      createFakeServer({
        getState: () => jsonResponse(snap),
        // Conflicting /health payload that must NEVER be fetched or used to override /state.
        healthResponse: () => jsonResponse({ status: "ok", workers: true }),
      }),
    );

    renderStatusWithFetch(server.fetchImpl);

    await waitFor(() => {
      expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/disabled|--no-workers/i);
    });
    expect(screen.getByTestId("status-server-workers")).toHaveTextContent(/disabled|--no-workers/i);
    expect(server.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
    assertFocusableTicketLink(screen.getByTestId("status-view"), "T-1");
  });

  it("fails closed when GET /state omits workers or sends malformed workers: 'yes' without fetching /health", async () => {
    // 1. Missing `workers` field in GET /state JSON payload.
    const missingPayload = stateSnapshot({ head: 0, workers: undefined, tickets: [], leases: [] });
    expect("workers" in JSON.parse(JSON.stringify(missingPayload))).toBe(false);
    const missingServer = track(
      createFakeServer({
        getState: () => jsonResponse(missingPayload),
        healthResponse: () => jsonResponse({ status: "ok", workers: true }),
      }),
    );

    const first = renderStatusWithFetch(missingServer.fetchImpl);
    await waitFor(() => {
      expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/unknown|unavailable/i);
    });
    const missingBadge = screen.getByTestId("worker-readiness-badge");
    expect(missingBadge.textContent).not.toMatch(/\bidle\b|\bworking\b|\benabled\b|\bworkers ready\b/i);
    expect(missingBadge).not.toHaveClass("badge--closed");
    expect(missingBadge).not.toHaveClass("badge--running");
    expect(screen.getByTestId("status-server-workers")).toHaveTextContent(
      /not reported|unreported|unknown|unavailable/i,
    );
    expect(missingServer.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
    first.unmount();

    // 2. Malformed `workers: "yes"` in GET /state JSON payload.
    const malformedPayload = {
      ...stateSnapshot({ head: 0, tickets: [], leases: [] }),
      workers: "yes",
    } as unknown as StateSnapshot;
    const malformedServer = track(
      createFakeServer({
        getState: () => jsonResponse(malformedPayload),
        healthResponse: () => jsonResponse({ status: "ok", workers: true }),
      }),
    );

    renderStatusWithFetch(malformedServer.fetchImpl);
    await waitFor(() => {
      expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/unknown|unavailable/i);
    });
    const malformedBadge = screen.getByTestId("worker-readiness-badge");
    expect(malformedBadge.textContent).not.toMatch(/\bidle\b|\bworking\b|\benabled\b|\bworkers ready\b/i);
    expect(malformedBadge).not.toHaveClass("badge--closed");
    expect(malformedBadge).not.toHaveClass("badge--running");
    expect(screen.getByTestId("status-server-workers")).toHaveTextContent(
      /not reported|unreported|unknown|unavailable/i,
    );
    expect(malformedServer.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
  });

  it("renders status-stale-notice + focusable status-retry on disconnect, drops healthy badge, and updates cleanly on reconnect from workers: true to --no-workers", async () => {
    const futureHeartbeat = new Date(Date.now() + 60_000).toISOString();
    let currentSnap: WireStateSnapshot = stateSnapshot({
      head: 0,
      workers: true,
      tickets: [ticket({ id: "T-1", state: "running" })],
      leases: [makeLease({ id: "L-1", ticket: "T-1", holder: "agent:worker-1", heartbeat: futureHeartbeat, ttl_seconds: 600 })],
    });
    const server = track(
      createFakeServer({
        getState: () => jsonResponse(currentSnap),
        healthResponse: () => jsonResponse({ status: "ok", workers: true }),
      }),
    );

    renderStatusWithFetch(server.fetchImpl);

    await waitFor(() => expect(screen.getByTestId("status-server-workers")).toHaveTextContent(/enabled/i));
    expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/working/i);
    expect(screen.queryByTestId("status-stale-notice")).toBeNull();
    await waitFor(() => expect(server.hasOpenSse()).toBe(true));

    // Simulate `tm serve` stopping and restarting with `--no-workers`.
    currentSnap = stateSnapshot({
      head: 0,
      workers: false,
      tickets: [ticket({ id: "T-1", state: "ready" })],
      leases: [],
    });
    act(() => {
      server.closeLatestSse();
    });

    const staleNotice = await screen.findByTestId("status-stale-notice");
    expect(staleNotice).toBeInTheDocument();
    const staleBadge = screen.getByTestId("worker-readiness-badge");
    expect(staleBadge).toHaveTextContent(/stale|reconnecting|disconnected/i);
    expect(staleBadge.textContent).not.toMatch(/\bworking\b|\bidle\b/i);
    expect(staleBadge).not.toHaveClass("badge--running");
    expect(staleBadge).not.toHaveClass("badge--closed");
    const staleWorkersCell = screen.getByTestId("status-server-workers");
    expect(staleWorkersCell.textContent).not.toMatch(/\benabled\b|\bdisabled\b/i);
    expect(staleWorkersCell).toHaveTextContent(/unverified|stale|reconnecting|unknown|disconnected|offline|—/i);

    const retryBtn = screen.getByTestId("status-retry");
    expect(retryBtn.tagName).toBe("BUTTON");
    expect(retryBtn).toBeEnabled();
    retryBtn.focus();
    expect(document.activeElement).toBe(retryBtn);

    fireEvent.click(retryBtn);

    await waitFor(() => expect(screen.queryByTestId("status-stale-notice")).toBeNull());
    await waitFor(() => {
      expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/disabled|--no-workers/i);
    });
    expect(screen.getByTestId("status-server-workers")).toHaveTextContent(/disabled|--no-workers/i);
    expect(server.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
  });

  it("renders status-catchup-notice without 'Nothing here yet.' while historyReady is false, then clears once replay catches up", async () => {
    const snap = stateSnapshot({
      head: 10,
      workers: true,
      tickets: [ticket({ id: "T-1", state: "ready" })],
      leases: [],
    });
    const server = track(
      createFakeServer({
        getState: () => jsonResponse(snap),
      }),
    );

    renderStatusWithFetch(server.fetchImpl);

    await waitFor(() => expect(server.hasOpenSse()).toBe(true));
    const catchupNotice = await screen.findByTestId("status-catchup-notice");
    expect(catchupNotice).toBeInTheDocument();
    const view = screen.getByTestId("status-view");
    expect(view.textContent).toContain("Live (catching up)");
    expect(view.textContent).not.toContain("Nothing here yet.");

    act(() => {
      server.pushEvent(event({ seq: 10, kind: "ticket.updated", subject: "T-1", payload: { ticket: "T-1", fields: {} } }));
    });

    await waitFor(() => expect(screen.queryByTestId("status-catchup-notice")).toBeNull());
    expect(view.textContent).not.toContain("Live (catching up)");

    act(() => {
      server.pushEvent(event({ seq: 11, kind: "ticket.closed", subject: "T-1", payload: { ticket: "T-1" } }));
    });
    await waitFor(() => expect(view).toHaveTextContent("ticket.closed"));
    expect(server.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
  });

  it("renders focusable <a href='/ticket/...'> links across ready queue, active/lapsed leases, and recent events, plus actionable navigation links", async () => {
    const futureHeartbeat = new Date(Date.now() + 60_000).toISOString();
    const expiredHeartbeat = new Date(Date.now() - 30 * 60_000).toISOString();
    const snap = stateSnapshot({
      head: 0,
      workers: true,
      tickets: [
        ticket({ id: "T-1", state: "ready" }),
        ticket({ id: "T-2", state: "running" }),
        ticket({ id: "T-3", state: "running" }),
        ticket({ id: "T-4", state: "closed" }),
        ticket({ id: "T-5", state: "running" }),
      ],
      leases: [
        makeLease({
          id: "L-active",
          ticket: "T-2",
          holder: "agent:worker-live",
          heartbeat: futureHeartbeat,
          ttl_seconds: 600,
        }),
        makeLease({
          id: "L-expired",
          ticket: "T-3",
          holder: "agent:worker-dead",
          heartbeat: expiredHeartbeat,
          ttl_seconds: 60,
        }),
      ],
    });
    const server = track(
      createFakeServer({
        getState: () => jsonResponse(snap),
      }),
    );

    renderStatusWithFetch(server.fetchImpl);

    await waitFor(() => expect(server.hasOpenSse()).toBe(true));
    await waitFor(() => {
      expect(screen.getByTestId("worker-readiness-badge")).toHaveTextContent(/lapsed|expired/i);
    });

    act(() => {
      server.pushEvent(event({ seq: 1, kind: "ticket.closed", subject: "T-4", payload: { ticket: "T-4" } }));
    });
    await waitFor(() => expect(screen.getByTestId("status-view")).toHaveTextContent("ticket.closed"));

    const view = screen.getByTestId("status-view");
    // Ready queue ticket link (T-1)
    assertFocusableTicketLink(view, "T-1");
    // Active lease ticket link (T-2)
    assertFocusableTicketLink(view, "T-2");
    // Expired lease ticket link (T-3) and lease-less lapsed ticket link (T-5)
    assertFocusableTicketLink(view, "T-3");
    assertFocusableTicketLink(view, "T-5");
    // Recent event ticket link (T-4)
    assertFocusableTicketLink(view, "T-4");

    // Actionable navigation links (e.g. Tickets `/`, Review `/review`, Backlog `/backlog`)
    const navLinks = within(view)
      .getAllByRole("link")
      .filter((el) => {
        const href = el.getAttribute("href") ?? "";
        return (
          href === "/" ||
          href.startsWith("/?") ||
          href.startsWith("/tickets") ||
          href.startsWith("/review") ||
          href.startsWith("/backlog")
        );
      });
    expect(navLinks.length).toBeGreaterThan(0);
    for (const navLink of navLinks) {
      navLink.focus();
      expect(document.activeElement).toBe(navLink);
    }

    expect(server.requestedUrls.filter((u) => u.startsWith("/health"))).toEqual([]);
  });
});
