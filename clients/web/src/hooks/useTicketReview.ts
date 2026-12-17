import { useCallback, useEffect, useRef, useState } from "react";
import { describeError } from "../api/client";
import type { TicketId, TicketReview } from "../api/types";
import { useTicketmaster } from "./useTicketmaster";

export interface UseTicketReviewOptions {
  /** Whether to fetch `GET /tickets/:id/review`. Defaults to `true` when `ticketId` is set. */
  enabled?: boolean;
}

export interface TicketReviewState {
  /** Pinned (when `submitted`) or latest loaded `GET /tickets/:id/review` snapshot. */
  review: TicketReview | null;
  /** True while the initial load or an explicit `refresh()` is in flight. */
  loading: boolean;
  /** Error message if the most recent `/review` fetch failed. */
  error: string | null;
  /** True while a `submitted` review snapshot is pinned against silent background swaps. */
  pinned: boolean;
  /**
   * True when a refreshed `/review` snapshot already observed this ticket leave `submitted`
   * ahead of SSE catching up, with no newer submission observed since.
   */
  leftReviewAheadOfLive: boolean;
  /** True once `/review` has loaded without error and is not currently refreshing. */
  ready: boolean;
  /** True when SSE has observed a `ticket.submitted` strictly newer than the pinned snapshot. */
  hasNewerSubmission: boolean;
  /** True when a pinned `submitted` ticket left `submitted` without a newer submission yet. */
  movedOutOfReview: boolean;
  /**
   * Fetch the latest coherent `GET /tickets/:id/review` snapshot (latest-request-wins),
   * replacing any pinned snapshot and returning the fresh `TicketReview` (or `null` on failure
   * or if superseded by a newer refresh).
   */
  refresh: () => Promise<TicketReview | null>;
  /**
   * Called after THIS tab's own accept/reject succeeds so our own transition does not trigger
   * stale indicators and future submissions can load normally.
   */
  clearStaleOnSuccess: () => void;
}

/**
 * Shared review snapshot hook for `ReviewView` and `TicketView`.
 *
 * Fetches `GET /tickets/:id/review` and pins the loaded snapshot whenever the ticket is in
 * `submitted`, so background SSE reject -> ready -> running -> submitted activity never silently
 * swaps the reviewed summary, evidence, or `expected_submission_seq` behind the reviewer's back.
 */
export function useTicketReview(
  ticketId: TicketId | undefined,
  options: UseTicketReviewOptions = {},
): TicketReviewState {
  const enabled = options.enabled ?? true;
  const { client, store, status } = useTicketmaster();

  const [loadedTicketId, setLoadedTicketId] = useState<TicketId | undefined>(ticketId);
  const [review, setReview] = useState<TicketReview | null>(null);
  const [loading, setLoading] = useState<boolean>(Boolean(ticketId && enabled));
  const [error, setError] = useState<string | null>(null);
  const [pinned, setPinned] = useState<boolean>(false);
  const [reviewAheadOfLive, setReviewAheadOfLive] = useState<boolean>(false);
  const [decidedSeq, setDecidedSeq] = useState<number | null>(null);

  // Reset synchronously during render when switching tickets so no stale review bleeds across.
  if (loadedTicketId !== ticketId) {
    setLoadedTicketId(ticketId);
    setReview(null);
    setLoading(Boolean(ticketId && enabled));
    setError(null);
    setPinned(false);
    setReviewAheadOfLive(false);
    setDecidedSeq(null);
  }

  const liveTicket = ticketId ? store.tickets.get(ticketId) : undefined;
  const liveState = liveTicket?.state;
  const liveSubmissionSeq = ticketId ? store.activity.get(ticketId)?.submissionSeq : undefined;

  const mountedRef = useRef(true);
  const requestSeqRef = useRef(0);
  const activeTicketRef = useRef<TicketId | undefined>(ticketId);
  activeTicketRef.current = ticketId;
  const liveStateRef = useRef(liveState);
  liveStateRef.current = liveState;
  const lastAutoFetchKeyRef = useRef<string | null>(null);
  const prevStatusRef = useRef(status);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const fetchReview = useCallback(
    async (
      targetId: TicketId,
      opts?: { clearDecided?: boolean },
    ): Promise<TicketReview | null> => {
      if (!mountedRef.current || activeTicketRef.current !== targetId) {
        return null;
      }
      const reqSeq = ++requestSeqRef.current;
      setLoading(true);
      setError(null);
      try {
        const fresh = await client.getTicketReview(targetId);
        if (
          !mountedRef.current ||
          requestSeqRef.current !== reqSeq ||
          activeTicketRef.current !== targetId
        ) {
          return null;
        }
        setReview(fresh);
        setPinned(fresh.ticket.state === "submitted");
        setReviewAheadOfLive(
          fresh.ticket.state !== "submitted" && liveStateRef.current === "submitted",
        );
        if (opts?.clearDecided) {
          setDecidedSeq(null);
        }
        setError(null);
        setLoading(false);
        return fresh;
      } catch (err) {
        if (
          !mountedRef.current ||
          requestSeqRef.current !== reqSeq ||
          activeTicketRef.current !== targetId
        ) {
          return null;
        }
        setError(describeError(err));
        setLoading(false);
        return null;
      }
    },
    [client],
  );

  // Initial load on mount, ticket change, or when enabled turns true.
  useEffect(() => {
    lastAutoFetchKeyRef.current = null;
    if (!ticketId || !enabled) {
      setLoading(false);
      return;
    }
    void fetchReview(ticketId, { clearDecided: true });
    return () => {
      // Invalidate any in-flight request for the previous ticket or effect run.
      requestSeqRef.current += 1;
    };
  }, [ticketId, enabled, fetchReview]);

  // Auto-recover failed or stuck pre-reconnect `/review` fetches when the connection returns to
  // `"live"`, without ever auto-swapping a pinned `submitted` review snapshot.
  useEffect(() => {
    const prevStatus = prevStatusRef.current;
    prevStatusRef.current = status;
    const wasNotLive = prevStatus !== "live";
    if (!wasNotLive || status !== "live") return;
    if (!ticketId || !enabled || pinned) return;
    const wasReconnecting = prevStatus === "reconnecting";
    const recoverError = !loading && error !== null;
    const supersedeStuckFetch = wasReconnecting && loading && review === null;
    if (!recoverError && !supersedeStuckFetch) return;
    lastAutoFetchKeyRef.current = null;
    void fetchReview(ticketId, { clearDecided: review === null });
  }, [status, ticketId, enabled, pinned, loading, error, review, fetchReview]);

  // Auto-fetch ONLY when NOT pinned (e.g., watching a running ticket on TicketView that just
  // submitted, or a later attempt arriving after this tab's own decision). Never auto-swap
  // while a `submitted` review snapshot is pinned.
  useEffect(() => {
    if (!ticketId || !enabled || pinned || loading) return;
    if (review === null) return;
    const reviewedSeq = review.submission?.seq ?? 0;
    const minNewSeq = Math.max(reviewedSeq, decidedSeq ?? 0);
    const newerSubmissionArrived =
      liveSubmissionSeq !== undefined && liveSubmissionSeq > minNewSeq;
    const enteredSubmittedWithoutSeq =
      liveState === "submitted" &&
      review.ticket.state !== "submitted" &&
      !reviewAheadOfLive &&
      decidedSeq === null;
    if (!newerSubmissionArrived && !enteredSubmittedWithoutSeq) return;
    const autoKey = `${ticketId}:${liveState ?? ""}:${liveSubmissionSeq ?? ""}`;
    if (lastAutoFetchKeyRef.current === autoKey) return;
    lastAutoFetchKeyRef.current = autoKey;
    void fetchReview(ticketId, { clearDecided: newerSubmissionArrived });
  }, [
    ticketId,
    enabled,
    pinned,
    loading,
    review,
    reviewAheadOfLive,
    decidedSeq,
    liveState,
    liveSubmissionSeq,
    fetchReview,
  ]);

  const refresh = useCallback(async (): Promise<TicketReview | null> => {
    if (!ticketId || activeTicketRef.current !== ticketId) return null;
    lastAutoFetchKeyRef.current = null;
    return fetchReview(ticketId, { clearDecided: true });
  }, [ticketId, fetchReview]);

  const clearStaleOnSuccess = useCallback(() => {
    setPinned(false);
    setDecidedSeq(review?.submission?.seq ?? null);
  }, [review]);

  const currentReview = review && review.ticket.id === ticketId ? review : null;
  const reviewedSeq = currentReview?.submission?.seq;
  const hasNewerSubmission =
    pinned &&
    reviewedSeq !== undefined &&
    liveSubmissionSeq !== undefined &&
    liveSubmissionSeq > reviewedSeq;
  const movedOutOfReview =
    pinned &&
    !hasNewerSubmission &&
    liveState !== undefined &&
    liveState !== "submitted";
  const newerSubmissionOvertookReview =
    liveSubmissionSeq !== undefined && liveSubmissionSeq > (reviewedSeq ?? 0);
  const leftReviewAheadOfLive =
    reviewAheadOfLive &&
    !loading &&
    error === null &&
    currentReview !== null &&
    currentReview.ticket.state !== "submitted" &&
    liveState === "submitted" &&
    !newerSubmissionOvertookReview;
  const ready =
    !loading &&
    currentReview !== null &&
    error === null &&
    (liveState !== "submitted" || currentReview.ticket.state === "submitted");

  return {
    review: currentReview,
    loading,
    error,
    pinned,
    leftReviewAheadOfLive,
    ready,
    hasNewerSubmission,
    movedOutOfReview,
    refresh,
    clearStaleOnSuccess,
  };
}
