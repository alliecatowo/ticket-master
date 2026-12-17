import { useMemo } from "react";
import { Link } from "react-router-dom";
import type { ConnectionStatus } from "../api/live";
import { PresenceBar } from "../components/PresenceBar";
import { useTicketmaster } from "../hooks/useTicketmaster";
import {
  buildStatusReport,
  buildStatusSummary,
  type StatusSummary,
  type StatusTone,
  type WorkerReadiness,
  type WorkerReadinessState,
} from "./statusModel";

const SECTIONS: Array<{ key: keyof ReturnType<typeof buildStatusReport>; label: string }> = [
  { key: "closed", label: "Closed" },
  { key: "repaired", label: "Repaired" },
  { key: "reconciled", label: "Reconciled" },
  { key: "benchmarked", label: "Benchmarked" },
  { key: "needsYou", label: "Needs you" },
];

const READY_DISPLAY_LIMIT = 10;
const TICKET_ID_RE = /^[TVA]-\d+$/;

function workerBadgeClass(state: WorkerReadinessState, tone: StatusTone): string {
  switch (state) {
    case "error":
    case "lapsed":
      return "badge badge--rework";
    case "working":
      return tone === "good" ? "badge badge--running" : "badge";
    case "idle":
      return tone === "good" ? "badge badge--closed" : "badge";
    case "disabled":
      return tone === "warn" ? "badge badge--escalated" : "badge";
    case "external_working":
    case "stale":
    case "queued":
    case "unknown":
      return "badge badge--escalated";
    case "connecting":
      return "badge";
  }
}

function workerDetailClass(tone: StatusTone): string {
  switch (tone) {
    case "bad":
      return "hint text-bad";
    case "warn":
      return "hint text-warn";
    case "good":
      return "hint tone--good";
    case "normal":
    case "muted":
      return "hint";
  }
}

function formatServerWorkers(summary: StatusSummary, status: ConnectionStatus): string {
  if (summary.initialError) return "unavailable (unreachable)";
  if (summary.workers.state === "connecting") return "unknown (connecting)";
  if (summary.stale) {
    return status === "reconnecting" ? "unverified (reconnecting)" : "unverified (connecting)";
  }
  if (summary.workers.serverWorkers === true) return "enabled";
  if (summary.workers.serverWorkers === false) return "disabled (--no-workers)";
  return "not reported by server";
}

function lapsedItems(
  workers: WorkerReadiness,
): Array<{ key: string; ticket: string; note: string }> {
  const items: Array<{ key: string; ticket: string; note: string }> = [];
  const seenTickets = new Set<string>();
  for (const lease of workers.expiredLeases) {
    seenTickets.add(lease.ticket);
    items.push({
      key: `lease-${lease.id}`,
      ticket: lease.ticket,
      note: `${lease.holder}, expired`,
    });
  }
  for (const id of workers.lapsedTicketIds) {
    if (!seenTickets.has(id)) {
      items.push({
        key: `ticket-${id}`,
        ticket: id,
        note: "no active lease",
      });
    }
  }
  return items;
}

function TicketIdLink({ id }: { id: string }) {
  if (!TICKET_ID_RE.test(id)) {
    return <code>{id}</code>;
  }
  return (
    <Link to={`/ticket/${id}`} style={{ textUnderlineOffset: "2px" }}>
      <code>{id}</code>
    </Link>
  );
}

/** The "since you left" report (SPEC.md §18.2), built from the live event stream. */
export function StatusView() {
  const { store, status, loaded, error, retryNow, now } = useTicketmaster();

  const summary = useMemo(
    () => buildStatusSummary({ store, status, loaded, now, error }),
    [store, status, loaded, now, error],
  );
  const report = useMemo(() => buildStatusReport(store.recentEvents), [store.recentEvents]);
  const lapsed = useMemo(() => lapsedItems(summary.workers), [summary.workers]);
  const submittedCount = useMemo(() => {
    let count = 0;
    for (const ticket of store.tickets.values()) {
      if (ticket.state === "submitted") count += 1;
    }
    return count;
  }, [store.tickets]);

  const visibleReadyIds = summary.workers.readyTicketIds.slice(0, READY_DISPLAY_LIMIT);
  const extraReadyCount = summary.workers.readyTicketIds.length - visibleReadyIds.length;

  return (
    <section className="page" data-testid="status-view">
      <header className="page__header">
        <div style={{ minWidth: 0 }}>
          <h1 className="page__title">Status</h1>
          <p
            className="page__subtitle"
            data-testid="status-subtitle"
            style={{ overflowWrap: "anywhere" }}
          >
            {summary.subtitle}
          </p>
        </div>
      </header>

      {summary.initialError && (
        <div
          className="actions__error"
          role="alert"
          data-testid="status-error-notice"
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: "0.75rem",
            flexWrap: "wrap",
            margin: "0 0 1rem",
            padding: "0.6rem 0.8rem",
            border: "1px solid color-mix(in srgb, var(--bad) 35%, transparent)",
          }}
        >
          <p className="actions__stale-text" style={{ minWidth: 0, overflowWrap: "anywhere" }}>
            Could not reach <code>tm serve</code> to load project status: {error}
          </p>
          <button
            type="button"
            className="btn"
            onClick={retryNow}
            data-testid="status-retry"
          >
            Retry now
          </button>
        </div>
      )}

      {summary.stale && (
        <div
          className="actions__stale"
          role="status"
          data-testid="status-stale-notice"
          style={{ marginBottom: "1rem" }}
        >
          <p className="actions__stale-text" style={{ minWidth: 0, overflowWrap: "anywhere" }}>
            Connection to <code>tm serve</code> dropped. Worker readiness, leases, presence, and
            recent events below are from the last snapshot at event #{store.head} and may be out of
            date.{error ? ` (${error})` : ""}
          </p>
          <button
            type="button"
            className="btn"
            onClick={retryNow}
            data-testid="status-retry"
          >
            Retry now
          </button>
        </div>
      )}

      {summary.catchingUp && (
        <div
          className="actions__notice"
          role="status"
          data-testid="status-catchup-notice"
          style={{ marginBottom: "1rem" }}
        >
          <p className="actions__stale-text" style={{ minWidth: 0, overflowWrap: "anywhere" }}>
            Catching up on event history to event #{store.head}. Empty sections below are not yet
            final until replay completes.
          </p>
        </div>
      )}

      <section
        className="card"
        style={{ marginBottom: "1.25rem" }}
        aria-labelledby="worker-status-heading"
        data-testid="worker-status"
      >
        <div
          className="card__head"
          style={{
            display: "flex",
            flexWrap: "wrap",
            alignItems: "center",
            gap: "0.5rem",
            marginBottom: "0.55rem",
          }}
        >
          <h2 id="worker-status-heading" className="card__title" style={{ margin: 0 }}>
            Workers &amp; connection
          </h2>
          <span
            className={workerBadgeClass(summary.workers.state, summary.workers.tone)}
            data-testid="worker-readiness-badge"
            style={{
              whiteSpace: "normal",
              overflowWrap: "anywhere",
              maxWidth: "100%",
            }}
          >
            {summary.workers.label}
          </span>
        </div>
        <p
          className={workerDetailClass(summary.workers.tone)}
          data-testid="worker-readiness-detail"
          style={{ overflowWrap: "anywhere", marginBottom: "0.75rem" }}
        >
          {summary.workers.detail}
        </p>
        <dl className="facts">
          <dt>Connection</dt>
          <dd data-testid="status-connection">{summary.connectionLabel}</dd>
          <dt>Built-in workers</dt>
          <dd data-testid="status-server-workers">{formatServerWorkers(summary, status)}</dd>
          <dt>{summary.stale ? "Last-known leases" : "Active leases"}</dt>
          <dd data-testid="status-active-leases">
            {!loaded ? (
              <span className="muted">—</span>
            ) : summary.workers.activeLeases.length === 0 ? (
              <span className="muted">none</span>
            ) : (
              summary.workers.activeLeases.map((lease, i) => (
                <span key={lease.id}>
                  {i > 0 && ", "}
                  <TicketIdLink id={lease.ticket} /> ({lease.holder}
                  {summary.stale ? ", unverified" : ""})
                </span>
              ))
            )}
          </dd>
          {loaded && lapsed.length > 0 && (
            <>
              <dt>{summary.stale ? "Last-known lapsed" : "Expired / lapsed"}</dt>
              <dd className="tone--bad" data-testid="status-lapsed-leases">
                {lapsed.map((item, i) => (
                  <span key={item.key}>
                    {i > 0 && ", "}
                    <TicketIdLink id={item.ticket} /> ({item.note}
                    {summary.stale ? ", unverified" : ""})
                  </span>
                ))}
              </dd>
            </>
          )}
          {loaded && summary.workers.readyTicketIds.length > 0 && (
            <>
              <dt>{summary.stale ? "Last-known ready" : "Ready queue"}</dt>
              <dd data-testid="status-ready-queue">
                {summary.workers.readyTicketIds.length}{" "}
                {summary.workers.readyTicketIds.length === 1 ? "ticket" : "tickets"} (
                {visibleReadyIds.map((id, i) => (
                  <span key={id}>
                    {i > 0 && ", "}
                    <TicketIdLink id={id} />
                  </span>
                ))}
                {extraReadyCount > 0 ? ` +${extraReadyCount} more` : ""})
              </dd>
            </>
          )}
        </dl>
        <div
          className="actions__row"
          style={{
            marginTop: "0.85rem",
            paddingTop: "0.75rem",
            borderTop: "1px solid var(--border)",
          }}
        >
          <Link className="btn" to="/" style={{ textDecoration: "none" }}>
            View tickets
          </Link>
          {loaded && submittedCount > 0 && (
            <Link className="btn" to="/review" style={{ textDecoration: "none" }}>
              Review queue ({submittedCount})
            </Link>
          )}
        </div>
      </section>

      <PresenceBar />

      {SECTIONS.map(({ key, label }) => (
        <div className="status-section" key={key}>
          <h2>
            {label} <span className="status-count">{report[key].length}</span>
          </h2>
          {report[key].length === 0 ? (
            <p className="hint" style={{ overflowWrap: "anywhere" }}>
              {summary.emptySectionHint}
            </p>
          ) : (
            <ul style={{ paddingLeft: "1.25rem", margin: "0.4rem 0" }}>
              {report[key].map((event) => (
                <li
                  key={event.seq}
                  style={{ overflowWrap: "anywhere", marginBottom: "0.25rem" }}
                >
                  <TicketIdLink id={event.subject} /> — {event.kind} — {event.actor}
                </li>
              ))}
            </ul>
          )}
        </div>
      ))}
    </section>
  );
}
