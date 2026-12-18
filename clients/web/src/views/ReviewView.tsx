import { useCallback, useEffect, useMemo, useState } from "react";
import { Link } from "react-router-dom";
import type { TicketId } from "../api/types";
import { TicketActions } from "../components/TicketActions";
import { useTicketmaster } from "../hooks/useTicketmaster";
import { useTicketReview } from "../hooks/useTicketReview";
import { compactAge, groupOverviews, overviewOf, overviewsOf } from "./ticketsModel";

/**
 * Review: every submission waiting for a human, oldest first, with its coherent submission
 * summary and evidence from `GET /tickets/:id/review`, and Accept / Reject inline. Escalated
 * tickets are listed underneath, since they wait on a person too, but their Retry lives on the
 * ticket page.
 */
export function ReviewView() {
  const { store, now, loaded } = useTicketmaster();
  const groups = useMemo(() => groupOverviews(overviewsOf(store, now)), [store, now]);
  const liveReviewIds = useMemo(
    () => [...groups.review].reverse().map((o) => o.id),
    [groups.review],
  );
  const needsInput = groups.needs_input;

  // Pin cards that entered Review so background reject -> ready -> running -> submitted flicker
  // does not unmount the card or drop an open Send Back draft until this tab's own decision
  // succeeds or the user explicitly refreshes a ticket that has left `submitted`.
  const [pinnedIds, setPinnedIds] = useState<TicketId[]>([]);
  const [decidedIds, setDecidedIds] = useState<Set<TicketId>>(() => new Set());

  useEffect(() => {
    const liveSet = new Set(liveReviewIds);
    setDecidedIds((prev) => {
      let changed = false;
      const next = new Set(prev);
      for (const id of prev) {
        if (!liveSet.has(id)) {
          next.delete(id);
          changed = true;
        }
      }
      return changed ? next : prev;
    });
    setPinnedIds((prev) => {
      const existing = new Set(prev);
      const additions: TicketId[] = [];
      for (const id of liveReviewIds) {
        if (!existing.has(id) && !decidedIds.has(id)) {
          additions.push(id);
        }
      }
      const filtered = prev.filter((id) => store.tickets.has(id));
      if (additions.length === 0 && filtered.length === prev.length) return prev;
      return [...filtered, ...additions];
    });
  }, [liveReviewIds, decidedIds, store.tickets]);

  const unpin = useCallback((id: TicketId) => {
    setPinnedIds((prev) => (prev.includes(id) ? prev.filter((x) => x !== id) : prev));
    setDecidedIds((prev) => {
      if (prev.has(id)) return prev;
      const next = new Set(prev);
      next.add(id);
      return next;
    });
  }, []);

  const displayedIds = useMemo(() => {
    const seen = new Set<TicketId>();
    const ordered: TicketId[] = [];
    for (const id of pinnedIds) {
      if (store.tickets.has(id) && !seen.has(id)) {
        seen.add(id);
        ordered.push(id);
      }
    }
    for (const id of liveReviewIds) {
      if (!seen.has(id)) {
        seen.add(id);
        ordered.push(id);
      }
    }
    return ordered;
  }, [pinnedIds, liveReviewIds, store.tickets]);

  return (
    <section className="page" data-testid="review-view">
      <header className="page__header">
        <div>
          <h1 className="page__title">Review</h1>
          <p className="page__subtitle">
            {!loaded
              ? "Loading…"
              : displayedIds.length === 0
                ? "Nothing is waiting for review"
                : `${displayedIds.length} submission${displayedIds.length === 1 ? "" : "s"} waiting for you`}
          </p>
        </div>
      </header>

      {loaded && displayedIds.length === 0 && (
        <div className="empty">
          <p className="empty__title">You're all caught up</p>
          <p className="empty__body">
            When a worker submits work it lands here with its summary and evidence, for you to
            accept or send back.
          </p>
        </div>
      )}

      <ul className="reviews">
        {displayedIds.map((id) => (
          <ReviewCard key={id} id={id} onUnpin={unpin} />
        ))}
      </ul>

      {needsInput.length > 0 && (
        <section className="also">
          <h2 className="also__title">Also waiting on you</h2>
          <ul className="also__list">
            {needsInput.map((o) => (
              <li key={o.id}>
                <Link to={`/ticket/${o.id}`}>
                  <code>{o.id}</code> {o.title}
                </Link>
                <span className="muted"> — {o.summary}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
    </section>
  );
}

function ReviewCard({ id, onUnpin }: { id: TicketId; onUnpin: (id: TicketId) => void }) {
  const { store, now } = useTicketmaster();
  const liveTicket = store.tickets.get(id);
  const {
    review,
    loading,
    error,
    ready,
    hasNewerSubmission,
    movedOutOfReview,
    refresh,
    clearStaleOnSuccess,
  } = useTicketReview(id);

  const displayTicket = review?.ticket ?? liveTicket;
  const overview = useMemo(
    () => (displayTicket ? overviewOf(displayTicket, store, now) : undefined),
    [displayTicket, store, now],
  );

  const handleExplicitRefresh = useCallback(async () => {
    const fresh = await refresh();
    if (fresh && fresh.ticket.state !== "submitted") {
      onUnpin(id);
    }
    return fresh;
  }, [refresh, onUnpin, id]);

  if (!overview) return null;

  const submission = review?.submission ?? null;

  return (
    <li className="review" data-testid={`review-${overview.id}`}>
      <div className="review__head">
        <Link to={`/ticket/${overview.id}`} className="review__id">
          {overview.id}
        </Link>
        <Link to={`/ticket/${overview.id}`} className="review__title">
          {overview.title}
        </Link>
        <span className="review__age muted">
          submitted {overview.submittedAt ? `${compactAge(now - Date.parse(overview.submittedAt))} ago` : ""} · attempt{" "}
          {overview.attempts}
        </span>
      </div>

      {loading && !review ? (
        <p className="review__summary">
          <span className="muted">Loading submission…</span>
        </p>
      ) : (
        <>
          {error && (
            <div className="actions__error actions__error--banner" role="alert" data-testid="review-error">
              Couldn't load submission review: {error}{" "}
              <button
                type="button"
                className="banner__retry"
                onClick={() => void handleExplicitRefresh()}
                disabled={loading}
              >
                Retry
              </button>
            </div>
          )}
          {submission ? (
            <>
              <p className="review__summary" data-testid="submission-summary">
                {submission.summary || <span className="muted">No summary.</span>}
              </p>
              {submission.evidence.length > 0 ? (
                <ul className="evidence evidence--inline" data-testid="submission-evidence">
                  {submission.evidence.map((e, i) => (
                    <li key={`${e.artifact}-${i}`}>
                      <span className="chip">{e.kind}</span>
                      <code>{e.artifact}</code>
                      <span className="evidence__summary">{e.summary}</span>
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="hint" data-testid="submission-evidence">
                  No evidence linked to this submission.
                </p>
              )}
            </>
          ) : !error ? (
            <p className="review__summary">
              <span className="muted">No submission recorded.</span>
            </p>
          ) : null}
        </>
      )}

      <details className="review__objective">
        <summary>Objective</summary>
        <p className="prose">{overview.objective}</p>
      </details>

      <TicketActions
        overview={overview}
        showCancel={false}
        compact
        expectedSubmissionSeq={submission?.seq}
        reviewReady={ready}
        reviewError={error}
        hasNewerSubmission={hasNewerSubmission}
        movedOutOfReview={movedOutOfReview}
        liveState={liveTicket?.state}
        onRefreshReview={refresh}
        onExplicitRefresh={handleExplicitRefresh}
        onActionSuccess={() => {
          clearStaleOnSuccess();
          onUnpin(id);
        }}
      />
    </li>
  );
}
