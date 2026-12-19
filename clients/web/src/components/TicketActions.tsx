import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { isConflictError, type TicketAction } from "../api/client";
import type { TicketReview, TicketState } from "../api/types";
import { useTicketmaster } from "../hooks/useTicketmaster";
import {
  canCancel,
  CHOICE_LABEL,
  CHOICE_NEEDS_TEXT,
  choicesFor,
  stateWord,
  type Choice,
  type TicketOverview,
} from "../views/ticketsModel";

type Mode = Choice | "cancel" | null;

const PROMPT: Partial<Record<Choice, { label: string; placeholder: string; send: string }>> = {
  reject: {
    label: "What should the next attempt fix?",
    placeholder: "e.g. The tests don't cover the empty-input case.",
    send: "Send back",
  },
  retry_with_guidance: {
    label: "Guidance for the next attempt",
    placeholder: "e.g. Use the existing retry helper instead of a new loop.",
    send: "Retry with guidance",
  },
};

const DONE: Record<Choice | "cancel", string> = {
  accept: "Accepted",
  reject: "Sent back",
  retry: "Retrying",
  retry_with_guidance: "Retrying, with your guidance,",
  queue: "Queued",
  cancel: "Cancelled",
};

function isReviewChoice(choice: Choice | "cancel"): boolean {
  return choice === "accept" || choice === "reject";
}

function actionFor(
  choice: Choice | "cancel",
  text: string,
  expectedSubmissionSeq?: number,
): TicketAction {
  switch (choice) {
    case "accept":
      return expectedSubmissionSeq !== undefined
        ? { type: "accept", expectedSubmissionSeq }
        : { type: "accept" };
    case "reject":
      return expectedSubmissionSeq !== undefined
        ? { type: "reject", reason: text, expectedSubmissionSeq }
        : { type: "reject", reason: text };
    case "retry":
      return { type: "retry" };
    case "retry_with_guidance":
      return { type: "retry", guidance: text };
    case "queue":
      return { type: "queue" };
    case "cancel":
      return { type: "cancel", reason: text };
  }
}

function conflictMessage(
  id: string,
  fresh: TicketReview | null,
  hadRejectDraft: boolean,
  err: unknown,
): string {
  if (fresh) {
    if (fresh.ticket.state === "submitted") {
      return hadRejectDraft
        ? `A newer submission arrived for ${id}. Loaded the latest submission and cleared your earlier draft — review it before sending back.`
        : `A newer submission arrived for ${id}. Loaded the latest submission — review it before deciding again.`;
    }
    return hadRejectDraft
      ? `${id} is no longer awaiting review (it is now ${stateWord(fresh.ticket.state)}). Your earlier draft was cleared.`
      : `${id} is no longer awaiting review (it is now ${stateWord(fresh.ticket.state)}).`;
  }
  const detail = err instanceof Error ? err.message : String(err);
  const cleared = hadRejectDraft ? " Your earlier draft was cleared." : "";
  return `${detail} Couldn't load the latest review. Refresh before deciding again.${cleared}`;
}

/** True when keyboard focus fell back to the page (e.g. the focused control was removed). */
function focusIsLost(): boolean {
  const active = document.activeElement;
  return !active || active === document.body || !active.isConnected;
}

/**
 * The actions a ticket's state allows, as in the TUI's peek: a submission offers 1 Accept / 2
 * Reject, an escalated ticket 1 Retry / 2 Retry with guidance, a draft 1 Queue it. Reject and
 * guidance ask for words and refuse an empty answer. Cancel (any non-terminal state) asks for
 * confirmation. `keys` lets `1`/`2` pick a choice when focus is not in a text field.
 */
export function TicketActions({
  overview,
  showCancel = true,
  keys = false,
  compact = false,
  expectedSubmissionSeq,
  reviewReady = true,
  reviewError = null,
  hasNewerSubmission = false,
  movedOutOfReview = false,
  liveState,
  onRefreshReview,
  onExplicitRefresh,
  onActionSuccess,
}: {
  overview: TicketOverview;
  showCancel?: boolean;
  keys?: boolean;
  compact?: boolean;
  expectedSubmissionSeq?: number;
  /** When `false` on a `submitted` ticket, Accept/Reject wait until `/review` loads. */
  reviewReady?: boolean;
  /** Error message when the latest `/review` load or refresh failed. */
  reviewError?: string | null;
  hasNewerSubmission?: boolean;
  movedOutOfReview?: boolean;
  liveState?: TicketState;
  /** Called on `409 Conflict` to load the latest review snapshot before any user retry. */
  onRefreshReview?: () => Promise<TicketReview | null>;
  /** Optional override for explicit banner refresh clicks (defaults to `onRefreshReview`). */
  onExplicitRefresh?: () => Promise<TicketReview | null>;
  /** Called after this tab's own accept/reject succeeds. */
  onActionSuccess?: () => void;
}) {
  const { act, notify } = useTicketmaster();
  const [prevId, setPrevId] = useState(overview.id);
  const [prevState, setPrevState] = useState(overview.state);
  const [prevSubmissionSeq, setPrevSubmissionSeq] = useState(expectedSubmissionSeq);
  const [mode, setMode] = useState<Mode>(null);
  const [text, setText] = useState("");
  const [draftSubmissionSeq, setDraftSubmissionSeq] = useState<number | undefined>(undefined);
  const [pending, setPending] = useState<Mode>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [conflict, setConflict] = useState<string | null>(null);
  const [draftNotice, setDraftNotice] = useState<string | null>(null);
  // Status shown (and focused) when the cancel confirmation closes because the ticket was
  // cancelled or left a cancellable state, so keyboard focus never drops to `document.body`.
  const [cancelNotice, setCancelNotice] = useState<string | null>(null);
  const field = useRef<HTMLTextAreaElement & HTMLInputElement>(null);
  const cancelTrigger = useRef<HTMLButtonElement>(null);
  const cancelNoticeRef = useRef<HTMLParagraphElement>(null);
  const restoreCancelFocus = useRef(false);

  // Reset synchronously on ticket switch or real state/submission replacement (never in a mount
  // effect, which would race user clicks arriving before passive effects flush). While pinned on
  // a `submitted` snapshot, `overview.state` and `expectedSubmissionSeq` stay stable across SSE
  // flicker; they only change when a refresh (via banner or parent Retry) loads a new snapshot.
  if (prevId !== overview.id) {
    setPrevId(overview.id);
    setPrevState(overview.state);
    setPrevSubmissionSeq(expectedSubmissionSeq);
    setMode(null);
    setText("");
    setDraftSubmissionSeq(undefined);
    setError(null);
    setConflict(null);
    setDraftNotice(null);
    setCancelNotice(null);
  } else {
    if (prevState !== overview.state) {
      setPrevState(overview.state);
      if (mode === "cancel" && showCancel && canCancel(overview.state)) {
        // Still cancellable: keep the confirmation open with the typed reason intact.
      } else if (mode === "reject" && prevState === "submitted" && overview.state !== "submitted") {
        setMode(null);
        setText("");
        setDraftSubmissionSeq(undefined);
        setError(null);
        setDraftNotice(
          `Loaded latest state (${stateWord(overview.state)}). Your earlier send-back draft was cleared.`,
        );
      } else if (mode !== "reject") {
        if (mode === "cancel") {
          setCancelNotice(
            `${overview.id} is now ${stateWord(overview.state)}. The cancel confirmation was closed.`,
          );
        }
        setMode(null);
        setText("");
        setDraftSubmissionSeq(undefined);
        setError(null);
      }
    }
    if (prevSubmissionSeq !== expectedSubmissionSeq) {
      setPrevSubmissionSeq(expectedSubmissionSeq);
      if (
        mode === "reject" &&
        overview.state === "submitted" &&
        draftSubmissionSeq !== undefined &&
        expectedSubmissionSeq !== undefined &&
        expectedSubmissionSeq !== draftSubmissionSeq
      ) {
        setMode(null);
        setText("");
        setDraftSubmissionSeq(undefined);
        setError(null);
        setDraftNotice(
          "Loaded the latest submission. Your earlier send-back draft was cleared — review this submission before deciding.",
        );
      }
    }
  }

  const choices = choicesFor(overview.state);
  const cancellable = showCancel && canCancel(overview.state);
  const reviewBlocked = overview.state === "submitted" && !reviewReady;
  const reviewBlockedTitle = reviewError
    ? "Refresh failed — retry loading the latest submission"
    : "Loading submission review…";
  const refreshExplicit = onExplicitRefresh ?? onRefreshReview;

  useEffect(() => {
    if (mode) field.current?.focus();
    else if (restoreCancelFocus.current) {
      restoreCancelFocus.current = false;
      cancelTrigger.current?.focus();
    }
  }, [mode]);

  // After the cancel confirmation closes on success or on a state change, its input (and
  // possibly the trigger) is gone. Once nothing is pending, move focus to the status notice —
  // but only if focus was actually lost, so we never steal it from elsewhere on the page.
  useEffect(() => {
    if (!cancelNotice || mode !== null || pending !== null) return;
    if (focusIsLost()) cancelNoticeRef.current?.focus();
  }, [cancelNotice, mode, pending]);

  const closeCancel = () => {
    restoreCancelFocus.current = true;
    closeForm();
  };

  const closeForm = () => {
    setMode(null);
    setText("");
    setDraftSubmissionSeq(undefined);
    setError(null);
  };

  const handleLoadLatest = async () => {
    if (!refreshExplicit || refreshing || pending !== null) return;
    const hadRejectDraft = mode === "reject";
    setRefreshing(true);
    setError(null);
    setConflict(null);
    setDraftNotice(null);
    setCancelNotice(null);
    try {
      const fresh = await refreshExplicit();
      if (!fresh) {
        // Refresh failed (or was superseded): keep any open Send Back draft intact and do not
        // claim success; the parent renders `reviewError` with a Retry affordance.
        return;
      }
      if (hadRejectDraft) {
        setMode(null);
        setText("");
        setDraftSubmissionSeq(undefined);
        setDraftNotice(
          fresh.ticket.state !== "submitted"
            ? `Loaded latest state (${stateWord(fresh.ticket.state)}). Your earlier send-back draft was cleared.`
            : "Loaded the latest submission. Your earlier send-back draft was cleared — review this submission before deciding.",
        );
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setRefreshing(false);
    }
  };

  const run = async (choice: Choice | "cancel") => {
    if (pending || refreshing) return;
    const reviewDecision = isReviewChoice(choice);
    if (reviewDecision && reviewBlocked) return;
    const submissionSeq =
      choice === "reject"
        ? (draftSubmissionSeq ?? expectedSubmissionSeq)
        : choice === "accept"
          ? expectedSubmissionSeq
          : undefined;
    const hadRejectDraft = choice === "reject";

    setPending(choice);
    setError(null);
    setConflict(null);
    setDraftNotice(null);
    setCancelNotice(null);
    try {
      await act(overview.id, actionFor(choice, text, submissionSeq));
      notify("good", `${DONE[choice]} ${overview.id}`);
      if (choice === "cancel") setCancelNotice(`${DONE.cancel} ${overview.id}.`);
      setMode(null);
      setText("");
      setDraftSubmissionSeq(undefined);
      if (reviewDecision) onActionSuccess?.();
    } catch (err) {
      if (reviewDecision && isConflictError(err)) {
        // Never auto-retry a stale review decision: refresh the coherent review snapshot,
        // clear the stale draft, and ask the reviewer to inspect the latest submission first.
        setMode(null);
        setText("");
        setDraftSubmissionSeq(undefined);
        // A failed refresh must not escape `void run(...)`: the conflict still needs explaining.
        const fresh = onRefreshReview ? await onRefreshReview().catch(() => null) : null;
        setConflict(conflictMessage(overview.id, fresh, hadRejectDraft, err));
      } else {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setPending(null);
    }
  };

  const pick = (choice: Choice) => {
    if (pending || refreshing) return;
    if (isReviewChoice(choice) && reviewBlocked) return;
    if (CHOICE_NEEDS_TEXT[choice]) {
      setMode(choice);
      setText("");
      setDraftSubmissionSeq(choice === "reject" ? expectedSubmissionSeq : undefined);
      setError(null);
      setConflict(null);
      setDraftNotice(null);
      setCancelNotice(null);
    } else {
      void run(choice);
    }
  };

  // Update the keyboard handler in the same commit as the buttons. A passive effect
  // leaves the previous submission or loading state active until after paint.
  useLayoutEffect(() => {
    if (!keys || mode !== null) return;
    const onKey = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      if (target && (target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName))) return;
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      const index = Number(e.key) - 1;
      if (Number.isInteger(index) && index >= 0 && index < choices.length) {
        const choice = choices[index];
        if (isReviewChoice(choice) && (reviewBlocked || refreshing)) return;
        e.preventDefault();
        pick(choice);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  const showStaleBanner = hasNewerSubmission;
  const showMovedBanner = !showStaleBanner && movedOutOfReview && !conflict;
  const hasFeedback = Boolean(
    showStaleBanner || showMovedBanner || draftNotice || cancelNotice || conflict || error,
  );

  const staleAndNotices = (
    <>
      {showStaleBanner && (
        <div className="actions__stale" role="status" data-testid="review-stale-banner">
          <p className="actions__stale-text">
            {mode === "reject"
              ? "A newer submission arrived for this ticket. Loading it will clear your draft for the previous submission."
              : "A newer submission arrived for this ticket. Review it before accepting or sending back."}
          </p>
          {refreshExplicit && (
            <button
              type="button"
              className="btn"
              onClick={() => void handleLoadLatest()}
              disabled={refreshing || pending !== null}
            >
              {refreshing ? "Loading…" : "Load latest submission"}
            </button>
          )}
        </div>
      )}
      {showMovedBanner && (
        <div className="actions__stale" role="status" data-testid="review-moved-banner">
          <p className="actions__stale-text">
            {overview.id} is now {liveState ? stateWord(liveState) : "no longer awaiting review"}. Refresh to see its latest state.
          </p>
          {refreshExplicit && (
            <button
              type="button"
              className="btn"
              onClick={() => void handleLoadLatest()}
              disabled={refreshing || pending !== null}
            >
              {refreshing ? "Refreshing…" : "Refresh review"}
            </button>
          )}
        </div>
      )}
      {draftNotice && (
        <p className="actions__notice" role="status" data-testid="review-draft-cleared">
          {draftNotice}
        </p>
      )}
      {cancelNotice && (
        <p
          ref={cancelNoticeRef}
          className="actions__notice"
          role="status"
          tabIndex={-1}
          data-testid="cancel-notice"
        >
          {cancelNotice}
        </p>
      )}
    </>
  );

  const alerts = (
    <>
      {conflict && (
        <p className="actions__error" role="alert" data-testid="review-conflict">
          {conflict}
        </p>
      )}
      {error && <ActionError message={error} />}
    </>
  );

  if (mode === "cancel") {
    return (
      <div className="actions actions--confirm" role="group" aria-label="Confirm cancel">
        {staleAndNotices}
        <p className="actions__question">
          Cancel <strong>{overview.id}</strong>? Any attempt in progress stops, and the ticket moves
          to Completed as stopped.
        </p>
        <input
          ref={field}
          className="field"
          value={text}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing && pending === null && !refreshing) {
              e.preventDefault();
              void run("cancel");
            } else if (e.key === "Escape" && pending === null && !refreshing) {
              e.preventDefault();
              closeCancel();
            }
          }}
          placeholder="Reason (optional)"
          aria-label="Reason for cancelling"
        />
        <div className="actions__row">
          <button
            type="button"
            className="btn btn--danger"
            onClick={() => void run("cancel")}
            disabled={pending !== null}
          >
            {pending === "cancel" ? "Cancelling…" : `Cancel ${overview.id}`}
          </button>
          <button type="button" className="btn btn--ghost" onClick={closeCancel} disabled={pending !== null}>
            Keep it
          </button>
        </div>
        {alerts}
      </div>
    );
  }

  if (mode && PROMPT[mode]) {
    const prompt = PROMPT[mode]!;
    const empty = text.trim().length === 0;
    const submitBlocked = mode === "reject" && reviewBlocked;
    return (
      <form
        className="actions actions--prompt"
        onSubmit={(e) => {
          e.preventDefault();
          if (!empty && !submitBlocked) void run(mode);
        }}
      >
        {staleAndNotices}
        <label className="actions__label" htmlFor={`prompt-${overview.id}`}>
          {prompt.label}
        </label>
        <textarea
          id={`prompt-${overview.id}`}
          ref={field}
          className="field"
          rows={3}
          value={text}
          placeholder={prompt.placeholder}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && (e.metaKey || e.ctrlKey) && !empty && !submitBlocked) {
              e.preventDefault();
              void run(mode);
            }
            if (e.key === "Escape" && pending === null && !refreshing) closeForm();
          }}
        />
        <div className="actions__row">
          <button
            type="submit"
            className={mode === "reject" ? "btn btn--danger" : "btn btn--primary"}
            disabled={empty || pending !== null || refreshing || submitBlocked}
            title={submitBlocked ? reviewBlockedTitle : empty ? "Say what should change first" : undefined}
          >
            {pending === mode ? "Sending…" : prompt.send}
          </button>
          <button
            type="button"
            className="btn btn--ghost"
            onClick={closeForm}
            disabled={pending !== null || refreshing}
          >
            Back
          </button>
          <span className="actions__hint">
            <kbd>⌘</kbd>/<kbd>Ctrl</kbd>+<kbd>Enter</kbd> sends
          </span>
        </div>
        {alerts}
      </form>
    );
  }

  if (choices.length === 0 && !cancellable && !hasFeedback) return null;

  return (
    <div className={`actions${compact ? " actions--compact" : ""}`}>
      {staleAndNotices}
      {(choices.length > 0 || cancellable) && (
        <div className="actions__row">
          {choices.map((choice, i) => {
            const disabled =
              pending !== null || refreshing || (isReviewChoice(choice) && reviewBlocked);
            return (
              <button
                key={choice}
                type="button"
                className={
                  i === 0 ? "btn btn--primary" : choice === "reject" ? "btn btn--danger-quiet" : "btn"
                }
                onClick={() => pick(choice)}
                disabled={disabled}
                title={isReviewChoice(choice) && reviewBlocked ? reviewBlockedTitle : undefined}
                data-testid={`action-${choice}`}
              >
                {keys && <kbd className="btn__key">{i + 1}</kbd>}
                {pending === choice ? `${CHOICE_LABEL[choice]}…` : CHOICE_LABEL[choice]}
                {CHOICE_NEEDS_TEXT[choice] && "…"}
              </button>
            );
          })}
          {cancellable && (
            <button
              type="button"
              ref={cancelTrigger}
              className="btn btn--ghost btn--push"
              onClick={() => {
                setMode("cancel");
                setText("");
                setDraftSubmissionSeq(undefined);
                setError(null);
                setCancelNotice(null);
              }}
              disabled={pending !== null}
              data-testid="action-cancel"
            >
              Cancel ticket…
            </button>
          )}
        </div>
      )}
      {alerts}
    </div>
  );
}

function ActionError({ message }: { message: string }) {
  return (
    <p className="actions__error" role="alert">
      {message}
    </p>
  );
}
