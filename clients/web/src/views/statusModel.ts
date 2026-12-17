import type { ConnectionStatus } from "../api/live";
import type { LiveLease, ProjectStoreSnapshot } from "../api/store";
import type { TicketId, WireEvent } from "../api/types";

export interface StatusReport {
  closed: WireEvent[];
  repaired: WireEvent[];
  reconciled: WireEvent[];
  benchmarked: WireEvent[];
  needsYou: WireEvent[];
}

export type WorkerReadinessState =
  | "connecting"
  | "error"
  | "stale"
  | "working"
  | "external_working"
  | "disabled"
  | "queued"
  | "lapsed"
  | "idle"
  | "unknown";

export type StatusTone = "normal" | "good" | "warn" | "bad" | "muted";

export interface StatusSummaryInput {
  store: ProjectStoreSnapshot;
  status: ConnectionStatus;
  loaded: boolean;
  /** Epoch millis for lease expiry checks (`lease.expiresAt > now`). */
  now: number;
  /** Connection or initial-load error message from `LiveProject`, if any. */
  error?: string | null;
  /**
   * Optional explicit override for server built-in worker status (used by tests); when omitted,
   * read strictly from `store.workers` plumbed from `GET /state`.
   */
  serverWorkers?: boolean | null;
}

export interface WorkerReadiness {
  state: WorkerReadinessState;
  label: string;
  detail: string;
  tone: StatusTone;
  /**
   * Authoritative server built-in worker setting on a live connection (`true` = enabled,
   * `false` = `--no-workers` / disabled), or `null` while connecting, errored, stale, or
   * unreported/malformed in `GET /state`.
   */
  serverWorkers: boolean | null;
  /** Active execution leases (`leased`/`running` or orphan) whose expiry is strictly in the future (`expiresAt > now`). */
  activeLeases: LiveLease[];
  /** Active execution leases (`leased`/`running` or orphan) whose expiry is at or before `now` (or invalid), excluding superseded ones. */
  expiredLeases: LiveLease[];
  /** Non-terminal `leased` / `running` tickets that currently have no active lease. */
  lapsedTicketIds: TicketId[];
  /** Tickets currently in `ready` state waiting to be picked up. */
  readyTicketIds: TicketId[];
}

export interface StatusSummary {
  /** True when a prior snapshot is loaded but the connection is not currently live. */
  stale: boolean;
  /** True when live and loaded, but history replay has not yet caught up to `store.head`. */
  catchingUp: boolean;
  /** True when initial snapshot load has not succeeded yet and an error is present. */
  initialError: boolean;
  /** Human-readable connection state label. */
  connectionLabel: string;
  /** Subtitle describing snapshot freshness, event head, and history replay status. */
  subtitle: string;
  /** Empty-state text for each "since you left" bucket when it has zero events. */
  emptySectionHint: string;
  /** Derived worker readiness, active vs expired leases, and queued ready tickets. */
  workers: WorkerReadiness;
}

/**
 * Derive the "since you left" report (SPEC.md §18.2: "closed, repaired, reconciled,
 * benchmarked, needs-you") from the store's recent-events buffer.
 *
 * This is a heuristic grouping over `EventKind` (see `crates/tm-events/src/kind.rs`), not a
 * dedicated server-side report endpoint — `tm-server` doesn't expose one, so the web app builds
 * it client-side from the same event log every other view reconciles against. Kept as a pure
 * function of `WireEvent[]` so it's unit-testable without a store or a client.
 */
export function buildStatusReport(events: WireEvent[]): StatusReport {
  const report: StatusReport = {
    closed: [],
    repaired: [],
    reconciled: [],
    benchmarked: [],
    needsYou: [],
  };
  for (const event of events) {
    switch (event.kind) {
      case "ticket.closed":
        report.closed.push(event);
        break;
      case "ticket.reopened":
      case "ticket.audit_rejected":
      case "ticket.retry_scheduled":
        report.repaired.push(event);
        break;
      case "doc.reconciled":
        report.reconciled.push(event);
        break;
      case "harness.benchmarked":
        report.benchmarked.push(event);
        break;
      case "ticket.escalated":
      case "approval.requested":
      case "ticket.budget_exhausted":
        report.needsYou.push(event);
        break;
      default:
        break;
    }
  }
  return report;
}

/**
 * Read the authoritative `workers: boolean` flag from `store` (plumbed from `GET /state`), or an
 * explicit `override` when supplied. Fail-closed: non-boolean values return `null` without
 * coercion so missing or malformed server fields never look healthy or disabled by mistake.
 */
export function serverWorkersOf(
  store: ProjectStoreSnapshot,
  override?: boolean | null,
): boolean | null {
  if (override !== undefined) {
    return typeof override === "boolean" ? override : null;
  }
  const raw = (store as ProjectStoreSnapshot & { workers?: unknown }).workers;
  return typeof raw === "boolean" ? raw : null;
}

const PARSED_TICKET_ID = /^([A-Za-z]+)-(\d+)$/;

function plural(n: number, singular: string, pluralForm = `${singular}s`): string {
  return n === 1 ? singular : pluralForm;
}

function compareTicketId(a: TicketId, b: TicketId): number {
  const ma = PARSED_TICKET_ID.exec(a);
  const mb = PARSED_TICKET_ID.exec(b);
  if (ma && mb) {
    if (ma[1] !== mb[1]) return ma[1].localeCompare(mb[1]);
    return Number(ma[2]) - Number(mb[2]);
  }
  return a.localeCompare(b);
}

function formatIdList(ids: TicketId[], limit = 4): string {
  if (ids.length <= limit) return ids.join(", ");
  return `${ids.slice(0, limit).join(", ")} +${ids.length - limit} more`;
}

function uniqueSortedIds(ids: TicketId[]): TicketId[] {
  return [...new Set(ids)].sort(compareTicketId);
}

/**
 * Derive connection freshness, history catch-up state, and worker readiness for the Status view.
 * Pure: clock (`now`), error, and optional server `workers` override are explicit inputs so every
 * lifecycle transition (`error`, `connecting`, `stale`, `catchingUp`, `lapsed`, `--no-workers`,
 * `unknown`, `queued`, `working`, `idle`) is directly unit-testable.
 */
export function buildStatusSummary(input: StatusSummaryInput): StatusSummary {
  const { store, status, loaded, now, error } = input;

  if (!loaded && Boolean(error)) {
    return {
      stale: false,
      catchingUp: false,
      initialError: true,
      connectionLabel: "Connection failed",
      subtitle:
        "Could not load initial state from tm serve. Worker readiness and recent activity are unavailable until connected.",
      emptySectionHint: "Events are unavailable until connected to tm serve.",
      workers: {
        state: "error",
        label: "Server unreachable",
        detail: `Could not reach tm serve to load worker readiness: ${error}`,
        tone: "bad",
        serverWorkers: null,
        activeLeases: [],
        expiredLeases: [],
        lapsedTicketIds: [],
        readyTicketIds: [],
      },
    };
  }

  if (!loaded) {
    return {
      stale: false,
      catchingUp: false,
      initialError: false,
      connectionLabel: "Connecting",
      subtitle:
        "Connecting to tm serve… Status and activity will appear once the initial snapshot loads.",
      emptySectionHint: "Waiting for initial snapshot from tm serve…",
      workers: {
        state: "connecting",
        label: "Connecting",
        detail: "Waiting for tm serve to report worker readiness and active leases.",
        tone: "muted",
        serverWorkers: null,
        activeLeases: [],
        expiredLeases: [],
        lapsedTicketIds: [],
        readyTicketIds: [],
      },
    };
  }

  const activeLeases: LiveLease[] = [];
  const candidateExpiredLeases: LiveLease[] = [];
  for (const lease of store.leases.values()) {
    const ticket = store.tickets.get(lease.ticket);
    // `tm-core`'s `leases` table has no liveness flag; `Store::submit` transitions
    // `running -> submitted` without deleting the prior lease row, so effective lease liveness
    // follows ticket state (`leased` or `running`). Retain orphan rows (`!ticket`) defensively.
    if (ticket && ticket.state !== "leased" && ticket.state !== "running") continue;
    if (Number.isFinite(lease.expiresAt) && lease.expiresAt > now) {
      activeLeases.push(lease);
    } else {
      candidateExpiredLeases.push(lease);
    }
  }
  activeLeases.sort((a, b) => compareTicketId(a.ticket, b.ticket) || a.id.localeCompare(b.id));

  const activeLeaseTickets = new Set(activeLeases.map((l) => l.ticket));
  const expiredLeases = candidateExpiredLeases
    .filter((lease) => !activeLeaseTickets.has(lease.ticket))
    .sort((a, b) => compareTicketId(a.ticket, b.ticket) || a.id.localeCompare(b.id));

  const lapsedTicketIds: TicketId[] = [];
  const readyTicketIds: TicketId[] = [];
  for (const ticket of store.tickets.values()) {
    if (ticket.state === "ready") {
      readyTicketIds.push(ticket.id);
    } else if (
      (ticket.state === "leased" || ticket.state === "running") &&
      !activeLeaseTickets.has(ticket.id)
    ) {
      lapsedTicketIds.push(ticket.id);
    }
  }
  lapsedTicketIds.sort(compareTicketId);
  readyTicketIds.sort(compareTicketId);

  if (status !== "live") {
    const eventCount = store.recentEvents.length;
    const statusWord = status === "reconnecting" ? "reconnecting" : "connecting";
    const detailParts = [
      activeLeases.length > 0
        ? `Connection lost — worker status and ${activeLeases.length} last-known ${plural(activeLeases.length, "lease")} from event #${store.head} may be out of date until reconnected.`
        : `Connection lost — worker status from event #${store.head} may be out of date until reconnected.`,
    ];
    if (error) {
      detailParts.push(`Last error: ${error}`);
    }
    return {
      stale: true,
      catchingUp: false,
      initialError: false,
      connectionLabel:
        status === "reconnecting" ? "Reconnecting (stale snapshot)" : "Connecting (stale snapshot)",
      subtitle: store.historyReady
        ? `Last-known stale snapshot from event #${store.head} (${statusWord}). Showing ${eventCount} ${plural(eventCount, "event")} seen before disconnect (the last 200 at most).`
        : `Last-known stale snapshot from event #${store.head} (${statusWord} — event history catch-up paused).`,
      emptySectionHint: store.historyReady
        ? "Nothing recorded before disconnect (stale last-known snapshot)."
        : "Event history catch-up paused while disconnected (stale snapshot).",
      workers: {
        state: "stale",
        label: "Stale — reconnecting",
        detail: detailParts.join(" "),
        tone: "warn",
        serverWorkers: null,
        activeLeases,
        expiredLeases,
        lapsedTicketIds,
        readyTicketIds,
      },
    };
  }

  const catchingUp = !store.historyReady;
  const eventCount = store.recentEvents.length;
  const connectionLabel = catchingUp ? "Live (catching up)" : "Live";
  const emptySectionHint = catchingUp ? "Catching up on recent events…" : "Nothing here yet.";
  const subtitle = catchingUp
    ? `At event #${store.head} (live — catching up on event history). Recent activity sections will finish populating once replay reaches event #${store.head}.`
    : `At event #${store.head} (live). Built from the ${eventCount} ${plural(eventCount, "event")} seen since this page connected (the last 200 at most); reloading the page starts over.`;

  const sw = serverWorkersOf(store, input.serverWorkers);
  const lapsedIds = uniqueSortedIds([...expiredLeases.map((l) => l.ticket), ...lapsedTicketIds]);
  const expiredTicketSet = new Set(expiredLeases.map((l) => l.ticket));
  const onlyExpiredLeases =
    expiredLeases.length > 0 && lapsedTicketIds.every((id) => expiredTicketSet.has(id));
  const lapsedPhrase =
    lapsedIds.length === 0
      ? ""
      : onlyExpiredLeases
        ? `${expiredLeases.length} expired ${plural(expiredLeases.length, "lease")} (${formatIdList(lapsedIds)})`
        : expiredLeases.length === 0
          ? `${lapsedTicketIds.length} ${plural(lapsedTicketIds.length, "ticket")} with no active lease (${formatIdList(lapsedIds)})`
          : `${lapsedIds.length} lapsed ${plural(lapsedIds.length, "lease")} (${formatIdList(lapsedIds)})`;
  const readyPhrase =
    readyTicketIds.length === 0
      ? ""
      : `${readyTicketIds.length} ready ${plural(readyTicketIds.length, "ticket")} (${formatIdList(readyTicketIds)})`;

  let workers: WorkerReadiness;

  if (expiredLeases.length > 0 || lapsedTicketIds.length > 0) {
    const parts = [
      expiredLeases.length === 0
        ? `${lapsedPhrase}.`
        : `${lapsedPhrase} with no active worker.`,
    ];
    if (activeLeases.length > 0) {
      parts.push(
        `${activeLeases.length} other active ${plural(activeLeases.length, "lease")} still running.`,
      );
    }
    if (sw === false) {
      parts.push(
        "Built-in workers are disabled (--no-workers) — start an external worker (tm sched run) or restart tm serve without --no-workers to reclaim lapsed work.",
      );
    } else if (sw === true) {
      parts.push("Built-in workers are enabled; awaiting reclaim or operator intervention.");
    } else {
      parts.push("Server did not report whether built-in workers are enabled.");
    }
    if (readyPhrase) {
      parts.push(`${readyPhrase} queued.`);
    }
    workers = {
      state: "lapsed",
      label: lapsedIds.length === 1 ? "Lease lapsed" : "Lapsed leases",
      detail: parts.join(" "),
      tone: "bad",
      serverWorkers: sw,
      activeLeases,
      expiredLeases,
      lapsedTicketIds,
      readyTicketIds,
    };
  } else if (sw === false) {
    if (activeLeases.length > 0) {
      const parts = [
        `Built-in server workers are disabled (--no-workers), while ${activeLeases.length} active ${plural(activeLeases.length, "lease")} ${activeLeases.length === 1 ? "is held by an external worker" : "are held by external workers"}.`,
      ];
      if (readyPhrase) parts.push(`${readyPhrase} queued.`);
      workers = {
        state: "external_working",
        label:
          activeLeases.length === 1
            ? "External worker active (--no-workers)"
            : "External workers active (--no-workers)",
        detail: parts.join(" "),
        tone: "warn",
        serverWorkers: false,
        activeLeases,
        expiredLeases,
        lapsedTicketIds,
        readyTicketIds,
      };
    } else {
      const detail = readyPhrase
        ? `Built-in workers are disabled (--no-workers). ${readyPhrase} queued with no active worker — start an external worker (tm sched run) or restart tm serve without --no-workers.`
        : "Built-in workers are disabled (--no-workers). Ready tickets will stay queued unless an external worker (tm sched run) is running.";
      workers = {
        state: "disabled",
        label: "Workers disabled (--no-workers)",
        detail,
        tone: readyTicketIds.length > 0 ? "warn" : "muted",
        serverWorkers: false,
        activeLeases,
        expiredLeases,
        lapsedTicketIds,
        readyTicketIds,
      };
    }
  } else if (activeLeases.length > 0) {
    const parts = [
      sw === true
        ? `Built-in workers enabled; ${activeLeases.length} active ${plural(activeLeases.length, "lease")} in progress.`
        : `${activeLeases.length} active ${plural(activeLeases.length, "lease")} in progress (built-in server worker setting not reported).`,
    ];
    if (readyPhrase) parts.push(`${readyPhrase} queued.`);
    if (catchingUp) parts.push("Event history is still catching up.");
    workers = {
      state: "working",
      label: "Working",
      detail: parts.join(" "),
      tone: catchingUp ? "normal" : "good",
      serverWorkers: sw,
      activeLeases,
      expiredLeases,
      lapsedTicketIds,
      readyTicketIds,
    };
  } else if (sw === null) {
    const detail = readyPhrase
      ? `Server did not report built-in worker availability; no active leases and ${readyPhrase} queued.`
      : "Server did not report built-in worker availability; unable to confirm whether workers are enabled or idle.";
    workers = {
      state: "unknown",
      label: "Worker status unknown",
      detail,
      tone: "warn",
      serverWorkers: null,
      activeLeases,
      expiredLeases,
      lapsedTicketIds,
      readyTicketIds,
    };
  } else if (readyTicketIds.length > 0) {
    workers = {
      state: "queued",
      label: "Waiting for worker pickup",
      detail: `Built-in workers are enabled, with no active lease yet. ${readyPhrase} queued for pickup.`,
      tone: "warn",
      serverWorkers: true,
      activeLeases,
      expiredLeases,
      lapsedTicketIds,
      readyTicketIds,
    };
  } else {
    workers = {
      state: "idle",
      label: catchingUp ? "Idle (catching up)" : "Idle (workers ready)",
      detail: catchingUp
        ? "Built-in workers are enabled with no active leases or queued tickets in this snapshot; event history is still catching up."
        : "Built-in workers are enabled and ready for work.",
      tone: catchingUp ? "muted" : "good",
      serverWorkers: true,
      activeLeases,
      expiredLeases,
      lapsedTicketIds,
      readyTicketIds,
    };
  }

  return {
    stale: false,
    catchingUp,
    initialError: false,
    connectionLabel,
    subtitle,
    emptySectionHint,
    workers,
  };
}
