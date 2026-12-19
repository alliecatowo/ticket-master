import { act, Profiler } from "react";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { TicketmasterProvider } from "./hooks/useTicketmaster";
import type { Evidence, StateSnapshot, TicketReview, WireEvent } from "./api/types";
import { event, stateSnapshot, ticket } from "./test/fixtures";

let snapshot: StateSnapshot;
let reviews: Map<string, TicketReview>;
let reviewResponse: ((id: string) => Response | Promise<Response>) | null;
let posts: Array<{ url: string; body: unknown }>;
/** What a transition POST answers; tests override it to exercise error paths. */
let transitionResponse: (url: string, body: unknown) => Response;
let pushEvent: ((ev: WireEvent) => void) | null;
let closeEvents: (() => void) | null;
let eventUrls: string[];
let reviewFetchCount: number;

function json(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

/**
 * Holds `GET /tickets/:id/review` open. `resolve` exists from the start, so it never depends on
 * whether the app has sent the request yet; `requested` waits until it has.
 */
function deferReview() {
  let resolve!: (body: unknown, status?: number) => void;
  const answer = new Promise<{ body: unknown; status?: number }>((done) => {
    resolve = (body, status) => done({ body, status });
  });
  const request = vi.fn(() => answer.then(({ body, status }) => json(body, status)));
  reviewResponse = request;
  return { resolve, requested: () => waitFor(() => expect(request).toHaveBeenCalled()) };
}

function makeEvidence(overrides: Partial<Evidence> = {}): Evidence {
  return {
    ticket: "T-2",
    kind: "review",
    artifact: "ART-000000000002",
    produced_by: "agent:worker-1",
    ts: "2026-01-01T00:05:00Z",
    summary: "submission evidence",
    ...overrides,
  };
}

function defaultReviewFor(id: string): TicketReview | null {
  const existing = reviews.get(id);
  if (existing) return existing;
  const t = snapshot.tickets.find((item) => item.id === id);
  if (!t) return null;
  return { ticket: t, submission: null };
}

beforeEach(() => {
  const t2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 1 });
  const t2Evidence = makeEvidence({ ticket: "T-2", artifact: "ART-000000000002" });
  snapshot = stateSnapshot({
    head: 10,
    tickets: [
      ticket({ id: "T-1", objective: "render the status view", state: "ready" }),
      t2,
      ticket({
        id: "T-3",
        objective: "fix the flaky test",
        state: "escalated",
        attempts: 3,
        failures: [{ class: "other", detail: "model refused", at: "2026-01-01T00:00:00Z", attempt: 3 }],
      }),
      ticket({ id: "T-4", objective: "write the docs", state: "closed" }),
    ],
    evidence: [t2Evidence],
  });
  reviews = new Map<string, TicketReview>([
    [
      "T-2",
      {
        ticket: t2,
        submission: {
          seq: 10,
          summary: "Added login page and session cookie.",
          evidence: [t2Evidence],
        },
      },
    ],
  ]);
  reviewResponse = null;
  posts = [];
  transitionResponse = () => json({ events: [] });
  pushEvent = null;
  closeEvents = null;
  eventUrls = [];
  reviewFetchCount = 0;
  localStorage.clear();
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (init?.method === "POST") {
        const body = JSON.parse(String(init.body));
        posts.push({ url, body });
        if (url === "/tickets") return json({ ticket: ticket({ id: "T-5", state: "draft" }), events: [] }, 201);
        return transitionResponse(url, body);
      }
      const reviewMatch = url.match(/^\/tickets\/([^/]+)\/review$/);
      if (reviewMatch) {
        reviewFetchCount += 1;
        const id = decodeURIComponent(reviewMatch[1]);
        if (reviewResponse) return await reviewResponse(id);
        const rev = defaultReviewFor(id);
        return rev ? json(rev) : json({ error: "not_found", message: `no ticket ${id}` }, 404);
      }
      if (url.startsWith("/state")) return json(snapshot);
      // An open SSE stream tests can push live events into via `pushEvent`.
      if (url.startsWith("/events")) {
        eventUrls.push(url);
        const encoder = new TextEncoder();
        let closed = false;
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            pushEvent = (ev: WireEvent) => {
              if (closed) return;
              controller.enqueue(
                encoder.encode(`id: ${ev.seq}\nevent: ${ev.kind}\ndata: ${JSON.stringify(ev)}\n\n`),
              );
            };
            closeEvents = () => {
              if (closed) return;
              closed = true;
              try {
                controller.close();
              } catch {
                // already closed
              }
            };
            init?.signal?.addEventListener("abort", () => {
              closeEvents?.();
            });
          },
          cancel() {
            closed = true;
          },
        });
        return new Response(stream, { status: 200, headers: { "content-type": "text/event-stream" } });
      }
      if (url.startsWith("/presence")) return json({ participants: [], path_leases: [] });
      return json({});
    }),
  );
});

afterEach(() => {
  closeEvents?.();
  vi.unstubAllGlobals();
});

function renderAt(path: string) {
  return render(
    <MemoryRouter initialEntries={[path]}>
      <TicketmasterProvider>
        <App />
      </TicketmasterProvider>
    </MemoryRouter>,
  );
}

describe("App", () => {
  it("opens on the tickets home, grouped like the TUI's agent view", async () => {
    renderAt("/");
    await waitFor(() => expect(screen.getByTestId("connection-status")).toHaveTextContent("Live"));
    const needs = await screen.findByTestId("group-needs_input");
    expect(within(needs).getByText("T-3")).toBeInTheDocument();
    expect(within(needs).getByText("gave up after 3 attempts: model refused")).toBeInTheDocument();
    expect(within(screen.getByTestId("group-review")).getByText("T-2")).toBeInTheDocument();
    expect(within(screen.getByTestId("group-queued")).getByText("T-1")).toBeInTheDocument();
    expect(within(screen.getByTestId("group-completed")).getByText("T-4")).toBeInTheDocument();
    expect(screen.queryByTestId("group-working")).toBeNull();
    expect(screen.getByTestId("review-count")).toHaveTextContent("1");
  });

  it("dispatches a task: creates it as human:web, then queues it", async () => {
    renderAt("/");
    await screen.findByTestId("group-queued");
    const input = screen.getByTestId("dispatch-input");
    fireEvent.change(input, { target: { value: "Add a health check" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(posts[0]).toEqual({
      url: "/tickets",
      body: { kind: "work", objective: "Add a health check", actor: "human:web" },
    });
    expect(posts[1]).toEqual({ url: "/tickets/T-5/transition", body: { activate: { actor: "human:web" } } });
  });

  it("shows an empty state when the project has no tickets", async () => {
    snapshot = stateSnapshot({ tickets: [] });
    renderAt("/");
    expect(await screen.findByText("Nothing here yet")).toBeInTheDocument();
  });

  it("offers Retry and Retry with guidance on an escalated ticket, as the named human", async () => {
    localStorage.setItem("tm.web.actor", "allie");
    renderAt("/ticket/T-3");
    fireEvent.click(await screen.findByTestId("action-retry_with_guidance"));
    const field = screen.getByLabelText("Guidance for the next attempt");
    const send = screen.getByRole("button", { name: "Retry with guidance" });
    expect(send).toBeDisabled();
    fireEvent.change(field, { target: { value: "use the retry helper" } });
    fireEvent.click(send);
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0]).toEqual({
      url: "/tickets/T-3/transition",
      body: { retry: { guidance: "use the retry helper", actor: "human:allie" } },
    });
  });

  it("asks before cancelling", async () => {
    renderAt("/ticket/T-1");
    fireEvent.click(await screen.findByTestId("action-cancel"));
    expect(posts).toHaveLength(0);
    fireEvent.click(screen.getByRole("button", { name: "Cancel T-1" }));
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({ cancel: { reason: null, actor: "human:web" } });
  });

  it("offers nothing but the facts on a closed ticket", async () => {
    renderAt("/ticket/T-4");
    await screen.findByText("Objective");
    expect(screen.queryByTestId("action-cancel")).toBeNull();
    expect(screen.queryByTestId("action-accept")).toBeNull();
  });

  it("reviews inline: accept sends accept with expected_submission_seq, reject needs a non-blank reason", async () => {
    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Added login page and session cookie.");
    const rejectBtn = within(card).getByTestId("action-reject");
    await waitFor(() => expect(rejectBtn).toBeEnabled());

    fireEvent.click(rejectBtn);
    const send = within(card).getByRole("button", { name: "Send back" });
    expect(send).toBeDisabled();

    const field = within(card).getByLabelText("What should the next attempt fix?");
    fireEvent.change(field, { target: { value: "   \n\t  " } });
    expect(send).toBeDisabled();
    fireEvent.submit(send.closest("form")!);
    expect(posts).toHaveLength(0);

    fireEvent.change(field, { target: { value: "no tests" } });
    expect(send).toBeEnabled();
    fireEvent.click(send);
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({
      reject: { reason: "no tests", actor: "human:web", expected_submission_seq: 10 },
    });

    const acceptBtn = await within(card).findByTestId("action-accept");
    await waitFor(() => expect(acceptBtn).toBeEnabled());
    fireEvent.click(acceptBtn);
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(posts[1].body).toEqual({
      accept: { note: null, actor: "human:web", expected_submission_seq: 10 },
    });
  });

  it("shows the server's refusal next to the action", async () => {
    transitionResponse = () =>
      json({ error: "authority_denied", message: "authority denied: only a human can accept a submission" }, 403);
    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await waitFor(() => expect(within(card).getByTestId("action-accept")).toBeEnabled());
    fireEvent.click(within(card).getByTestId("action-accept"));
    expect(await within(card).findByRole("alert")).toHaveTextContent(
      "Not allowed: only a human can accept a submission",
    );
  });

  it("gates Accept and Reject on a submitted ticket until GET /tickets/:id/review loads", async () => {
    const pending = deferReview();
    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    expect(within(card).getByTestId("action-accept")).toBeDisabled();
    expect(within(card).getByTestId("action-reject")).toBeDisabled();
    fireEvent.click(within(card).getByTestId("action-accept"));
    expect(posts).toHaveLength(0);

    await pending.requested();
    pending.resolve(reviews.get("T-2"));
    await waitFor(() => expect(within(card).getByTestId("action-accept")).toBeEnabled());
    expect(within(card).getByTestId("action-reject")).toBeEnabled();
  });

  it("accepts a review shortcut on the first commit that enables its button", async () => {
    const pending = deferReview();
    let sent = false;
    function pressOnEnable() {
      const button = screen.queryByTestId("action-reject");
      if (sent || !(button instanceof HTMLButtonElement) || button.disabled) return;
      sent = true;
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "2", cancelable: true }));
    }

    // Observe the DOM commit before React runs passive effects, without a timing delay.
    render(
      <MemoryRouter initialEntries={["/ticket/T-2"]}>
        <TicketmasterProvider>
          <Profiler id="review" onRender={pressOnEnable}>
            <App />
          </Profiler>
        </TicketmasterProvider>
      </MemoryRouter>,
    );
    expect(await screen.findByTestId("action-reject")).toBeDisabled();
    await pending.requested();
    await act(async () => pending.resolve(reviews.get("T-2")));
    expect(screen.getByLabelText("What should the next attempt fix?")).toBeInTheDocument();
    expect(posts).toHaveLength(0);
  });

  it("blocks 1/2 keyboard hotkeys on TicketView while /review is loading and enables them once /review resolves", async () => {
    const pending = deferReview();

    renderAt("/ticket/T-2");
    const acceptBtn = await screen.findByTestId("action-accept");
    const rejectBtn = screen.getByTestId("action-reject");
    expect(acceptBtn).toBeDisabled();
    expect(rejectBtn).toBeDisabled();
    expect(acceptBtn).toHaveAttribute("title", "Loading submission review…");

    await pending.requested();

    // Hotkeys 1 (Accept) and 2 (Reject) must be ignored while /review is loading.
    fireEvent.keyDown(window, { key: "1" });
    fireEvent.keyDown(window, { key: "2" });
    expect(posts).toHaveLength(0);
    expect(screen.queryByLabelText("What should the next attempt fix?")).toBeNull();

    // Once /review resolves, 1 and 2 work and send expected_submission_seq.
    pending.resolve(reviews.get("T-2"));
    await waitFor(() => expect(acceptBtn).toBeEnabled());
    expect(rejectBtn).toBeEnabled();

    fireEvent.keyDown(window, { key: "2" });
    const field = screen.getByLabelText("What should the next attempt fix?");
    expect(field).toBeInTheDocument();
    fireEvent.keyDown(field, { key: "Escape" });
    expect(screen.queryByLabelText("What should the next attempt fix?")).toBeNull();

    fireEvent.keyDown(window, { key: "1" });
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({
      accept: { note: null, actor: "human:web", expected_submission_seq: 10 },
    });
    await waitFor(() => expect(screen.getByTestId("action-reject")).toBeEnabled());

    fireEvent.keyDown(window, { key: "2" });
    const rejectField = screen.getByLabelText("What should the next attempt fix?");
    fireEvent.change(rejectField, { target: { value: "missing edge-case test" } });
    fireEvent.click(screen.getByRole("button", { name: "Send back" }));
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(posts[1].body).toEqual({
      reject: { reason: "missing edge-case test", actor: "human:web", expected_submission_seq: 10 },
    });
  });

  it("renders only current submission evidence on ReviewView and separates other evidence (including adjacent lookalikes) on TicketView", async () => {
    const t2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 2 });
    const oldEvidence = makeEvidence({
      ticket: "T-2",
      artifact: "ART-OLD-000001",
      summary: "submission evidence",
    });
    const currentEvidence = makeEvidence({
      ticket: "T-2",
      artifact: "ART-CURR-00002",
      summary: "submission evidence",
    });
    const adjacentLookalike = makeEvidence({
      ticket: "T-2",
      artifact: "ART-LOOK-00003",
      produced_by: "agent:worker-1",
      kind: "review",
      summary: "submission evidence",
    });
    snapshot = stateSnapshot({
      head: 20,
      tickets: [t2],
      evidence: [oldEvidence, currentEvidence, adjacentLookalike],
    });
    reviews.set("T-2", {
      ticket: t2,
      submission: {
        seq: 20,
        summary: "Revised login submission",
        evidence: [currentEvidence],
      },
    });

    const first = renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Revised login submission");
    const reviewEvidence = within(card).getByTestId("submission-evidence");
    expect(reviewEvidence).toHaveTextContent("ART-CURR-00002");
    expect(reviewEvidence).not.toHaveTextContent("ART-OLD-000001");
    expect(reviewEvidence).not.toHaveTextContent("ART-LOOK-00003");
    first.unmount();

    renderAt("/ticket/T-2");
    await screen.findByText("Revised login submission");
    const ticketSubEvidence = screen.getByTestId("submission-evidence");
    expect(ticketSubEvidence).toHaveTextContent("ART-CURR-00002");
    expect(ticketSubEvidence).not.toHaveTextContent("ART-OLD-000001");
    expect(ticketSubEvidence).not.toHaveTextContent("ART-LOOK-00003");

    const otherEvidence = screen.getByTestId("other-evidence");
    expect(otherEvidence).toHaveTextContent("ART-OLD-000001");
    expect(otherEvidence).toHaveTextContent("ART-LOOK-00003");
    expect(otherEvidence).not.toHaveTextContent("ART-CURR-00002");
  });

  it("renders legacy submissions with empty evidence without misattributing ticket history", async () => {
    const t2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 1 });
    const historical = makeEvidence({
      ticket: "T-2",
      artifact: "ART-LEGACY-001",
      summary: "submission evidence",
    });
    snapshot = stateSnapshot({ head: 5, tickets: [t2], evidence: [historical] });
    reviews.set("T-2", {
      ticket: t2,
      submission: {
        seq: 5,
        summary: "Historical submission without explicit links",
        evidence: [],
      },
    });

    const first = renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Historical submission without explicit links");
    const reviewEvidence = within(card).getByTestId("submission-evidence");
    expect(reviewEvidence).toHaveTextContent("No evidence linked to this submission.");
    expect(reviewEvidence).not.toHaveTextContent("ART-LEGACY-001");
    first.unmount();

    renderAt("/ticket/T-2");
    await screen.findByText("Historical submission without explicit links");
    const subEvidence = screen.getByTestId("submission-evidence");
    expect(subEvidence).toHaveTextContent("No evidence linked to this submission.");
    expect(subEvidence).not.toHaveTextContent("ART-LEGACY-001");
    expect(screen.getByTestId("other-evidence")).toHaveTextContent("ART-LEGACY-001");
  });

  it("keeps card and Send Back draft pinned across background reject/resubmit flicker until Load latest submission", async () => {
    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Added login page and session cookie.");
    await waitFor(() => expect(pushEvent).not.toBeNull());
    await waitFor(() => expect(within(card).getByTestId("action-reject")).toBeEnabled());

    // Open Send Back form and type a draft bound to seq 10.
    fireEvent.click(within(card).getByTestId("action-reject"));
    const draftField = within(card).getByLabelText("What should the next attempt fix?");
    fireEvent.change(draftField, { target: { value: "fix cookie SameSite flag" } });

    // Background reject -> ready -> running -> resubmit B (seq 20) arrives over SSE.
    const t2Attempt2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 2 });
    const evidenceB = makeEvidence({ ticket: "T-2", artifact: "ART-B-00000020" });
    reviews.set("T-2", {
      ticket: t2Attempt2,
      submission: {
        seq: 20,
        summary: "Second candidate with SameSite=Lax",
        evidence: [evidenceB],
      },
    });

    pushEvent!(event({ seq: 11, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "submitted", to: "recovery" } }));
    pushEvent!(event({ seq: 12, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "recovery", to: "ready" } }));
    pushEvent!(event({ seq: 13, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "ready", to: "running" } }));
    pushEvent!(event({ seq: 20, kind: "ticket.submitted", subject: "T-2", payload: { ticket: "T-2", summary: "Second candidate with SameSite=Lax" } }));
    pushEvent!(event({ seq: 21, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "running", to: "submitted" } }));

    // Stale banner appears while the card stays pinned on A and preserves the open draft!
    const banner = await within(card).findByTestId("review-stale-banner");
    expect(within(card).getByTestId("submission-summary")).toHaveTextContent("Added login page and session cookie.");
    expect(within(card).getByTestId("submission-evidence")).toHaveTextContent("ART-000000000002");
    expect(within(card).getByLabelText("What should the next attempt fix?")).toHaveValue("fix cookie SameSite flag");

    // Clicking "Load latest submission" refreshes to B, clears the stale draft, and tells the user.
    fireEvent.click(within(banner).getByRole("button", { name: "Load latest submission" }));
    await within(card).findByText("Second candidate with SameSite=Lax");
    expect(within(card).getByTestId("submission-evidence")).toHaveTextContent("ART-B-00000020");
    expect(within(card).queryByTestId("review-stale-banner")).toBeNull();
    expect(within(card).queryByLabelText("What should the next attempt fix?")).toBeNull();
    expect(within(card).getByTestId("review-draft-cleared")).toHaveTextContent(/earlier send-back draft was cleared/i);

    // Accepting now sends expected_submission_seq: 20.
    fireEvent.click(within(card).getByTestId("action-accept"));
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({
      accept: { note: null, actor: "human:web", expected_submission_seq: 20 },
    });
  });

  it("preserves open Send Back draft and surfaces Retry alert when Load latest submission fails, then clears draft once Retry succeeds", async () => {
    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Added login page and session cookie.");
    await waitFor(() => expect(pushEvent).not.toBeNull());
    await waitFor(() => expect(within(card).getByTestId("action-reject")).toBeEnabled());

    // Open Send Back form and type a draft bound to seq 10.
    fireEvent.click(within(card).getByTestId("action-reject"));
    const draftField = within(card).getByLabelText("What should the next attempt fix?");
    fireEvent.change(draftField, { target: { value: "keep my draft for A" } });

    // Background resubmit B (seq 20) arrives over SSE.
    const t2Attempt2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 2 });
    const evidenceB = makeEvidence({ ticket: "T-2", artifact: "ART-B-00000022" });
    reviews.set("T-2", {
      ticket: t2Attempt2,
      submission: {
        seq: 20,
        summary: "Second candidate after retry",
        evidence: [evidenceB],
      },
    });
    pushEvent!(event({ seq: 20, kind: "ticket.submitted", subject: "T-2", payload: { ticket: "T-2", summary: "Second candidate after retry" } }));

    const banner = await within(card).findByTestId("review-stale-banner");

    // Defer the failing refresh so we can also assert Escape cannot close the form while refreshing.
    const failedRefresh = deferReview();

    fireEvent.click(within(banner).getByRole("button", { name: "Load latest submission" }));
    await waitFor(() => expect(within(banner).getByRole("button", { name: "Loading…" })).toBeDisabled());
    fireEvent.keyDown(draftField, { key: "Escape" });
    expect(within(card).getByLabelText("What should the next attempt fix?")).toHaveValue("keep my draft for A");

    await failedRefresh.requested();

    // Now fail GET /tickets/T-2/review with HTTP 500.
    failedRefresh.resolve({ error: "internal", message: "backend unavailable" }, 500);

    const errAlert = await within(card).findByTestId("review-error");
    expect(errAlert).toHaveAttribute("role", "alert");
    expect(errAlert).toHaveTextContent(/couldn't load submission review/i);
    expect(within(errAlert).getByRole("button", { name: "Retry" })).toBeEnabled();

    // Open draft MUST stay intact, false success notice MUST NOT appear, and pinned A stays visible.
    expect(within(card).getByLabelText("What should the next attempt fix?")).toHaveValue("keep my draft for A");
    expect(within(card).queryByTestId("review-draft-cleared")).toBeNull();
    expect(within(card).getByTestId("submission-summary")).toHaveTextContent("Added login page and session cookie.");
    const sendBtn = within(card).getByRole("button", { name: "Send back" });
    expect(sendBtn).toBeDisabled();
    expect(sendBtn).toHaveAttribute("title", expect.stringMatching(/refresh failed/i));

    // Retrying once /review recovers loads B, clears the stale draft, and updates expected_submission_seq.
    reviewResponse = null;
    fireEvent.click(within(errAlert).getByRole("button", { name: "Retry" }));

    await within(card).findByText("Second candidate after retry");
    expect(within(card).queryByTestId("review-error")).toBeNull();
    expect(within(card).queryByTestId("review-stale-banner")).toBeNull();
    expect(within(card).getByTestId("submission-evidence")).toHaveTextContent("ART-B-00000022");
    expect(within(card).queryByLabelText("What should the next attempt fix?")).toBeNull();
    expect(within(card).getByTestId("review-draft-cleared")).toHaveTextContent(/earlier send-back draft was cleared/i);

    fireEvent.click(within(card).getByTestId("action-accept"));
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({
      accept: { note: null, actor: "human:web", expected_submission_seq: 20 },
    });
  });

  it("surfaces review-error + Retry on TicketView when auto-fetch fails after a prior review snapshot", async () => {
    const t1Running = ticket({ id: "T-1", objective: "render the status view", state: "running", attempts: 1 });
    snapshot = stateSnapshot({ head: 10, tickets: [t1Running] });
    reviews.set("T-1", { ticket: t1Running, submission: null });

    renderAt("/ticket/T-1");
    await screen.findByText("Objective");
    await waitFor(() => expect(pushEvent).not.toBeNull());
    // Wait for initial non-submitted /review snapshot to settle.
    await waitFor(() => expect(screen.queryByTestId("submission-card")).toBeNull());

    // Fail the auto-fetch triggered when T-1 submits over SSE.
    reviewResponse = () => json({ error: "internal", message: "transient 500" }, 500);
    pushEvent!(event({ seq: 15, kind: "ticket.submitted", subject: "T-1", payload: { ticket: "T-1", summary: "T-1 submission" } }));
    pushEvent!(event({ seq: 16, kind: "ticket.state_changed", subject: "T-1", payload: { ticket: "T-1", from: "running", to: "submitted" } }));

    const errAlert = await screen.findByTestId("review-error");
    expect(errAlert).toHaveAttribute("role", "alert");
    expect(screen.getByTestId("action-accept")).toBeDisabled();
    expect(screen.getByTestId("action-accept")).toHaveAttribute("title", expect.stringMatching(/refresh failed/i));

    // Recover /review and click Retry: submission loads and Accept uses seq 15.
    const t1Submitted = ticket({ id: "T-1", objective: "render the status view", state: "submitted", attempts: 1 });
    const t1Ev = makeEvidence({ ticket: "T-1", artifact: "ART-T1-0000015" });
    reviews.set("T-1", {
      ticket: t1Submitted,
      submission: { seq: 15, summary: "T-1 submission", evidence: [t1Ev] },
    });
    reviewResponse = null;

    fireEvent.click(within(errAlert).getByRole("button", { name: "Retry" }));
    await screen.findByText("T-1 submission");
    expect(screen.queryByTestId("review-error")).toBeNull();
    await waitFor(() => expect(screen.getByTestId("action-accept")).toBeEnabled());

    fireEvent.click(screen.getByTestId("action-accept"));
    await waitFor(() => expect(posts).toHaveLength(1));
    expect(posts[0].body).toEqual({
      accept: { note: null, actor: "human:web", expected_submission_seq: 15 },
    });
  });

  it("handles stale 409 on open Send Back without auto-retrying: refreshes to B, clears draft, and lets user retry on seq_B", async () => {
    const t2Attempt2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 2 });
    const evidenceB = makeEvidence({ ticket: "T-2", artifact: "ART-B-00000025" });

    transitionResponse = (_url, body) => {
      const reject = (body as { reject?: { expected_submission_seq?: number } }).reject;
      if (reject?.expected_submission_seq === 10) {
        return json(
          {
            error: "conflict",
            message: "conflict: T-2 no longer has the reviewed submission; refresh the review before deciding",
          },
          409,
        );
      }
      return json({ events: [] });
    };

    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Added login page and session cookie.");
    await waitFor(() => expect(within(card).getByTestId("action-reject")).toBeEnabled());

    fireEvent.click(within(card).getByTestId("action-reject"));
    fireEvent.change(within(card).getByLabelText("What should the next attempt fix?"), {
      target: { value: "stale feedback for A" },
    });

    // Server now holds submission B (seq 25) before the reviewer submits their stale form.
    reviews.set("T-2", {
      ticket: t2Attempt2,
      submission: {
        seq: 25,
        summary: "Candidate B after revise",
        evidence: [evidenceB],
      },
    });

    fireEvent.click(within(card).getByRole("button", { name: "Send back" }));

    // Refreshes to B, closes/clears the stale draft, renders review-conflict alert, and NEVER auto-retries.
    const conflict = await within(card).findByTestId("review-conflict");
    expect(conflict).toHaveAttribute("role", "alert");
    expect(conflict).toHaveTextContent(/newer submission arrived/i);
    expect(posts).toHaveLength(1);
    expect(posts[0].body).toEqual({
      reject: { reason: "stale feedback for A", actor: "human:web", expected_submission_seq: 10 },
    });
    expect(within(card).getByTestId("submission-summary")).toHaveTextContent("Candidate B after revise");
    expect(within(card).getByTestId("submission-evidence")).toHaveTextContent("ART-B-00000025");
    expect(within(card).queryByLabelText("What should the next attempt fix?")).toBeNull();

    // Ordinary retry on B succeeds with expected_submission_seq: 25.
    fireEvent.click(within(card).getByTestId("action-reject"));
    const freshField = within(card).getByLabelText("What should the next attempt fix?");
    expect(freshField).toHaveValue("");
    fireEvent.change(freshField, { target: { value: "still missing logout test" } });
    fireEvent.click(within(card).getByRole("button", { name: "Send back" }));
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(posts[1].body).toEqual({
      reject: { reason: "still missing logout test", actor: "human:web", expected_submission_seq: 25 },
    });
  });

  it("handles stale 409 on Accept in TicketView without auto-retrying: refreshes to B and lets user retry on seq_B", async () => {
    const t2Attempt2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 2 });
    const evidenceB = makeEvidence({ ticket: "T-2", artifact: "ART-B-00000030" });

    transitionResponse = (_url, body) => {
      const accept = (body as { accept?: { expected_submission_seq?: number } }).accept;
      if (accept?.expected_submission_seq === 10) {
        return json(
          {
            error: "conflict",
            message: "conflict: T-2 no longer has the reviewed submission; refresh the review before deciding",
          },
          409,
        );
      }
      return json({ events: [] });
    };

    renderAt("/ticket/T-2");
    await screen.findByText("Added login page and session cookie.");
    const acceptBtn = screen.getByTestId("action-accept");
    await waitFor(() => expect(acceptBtn).toBeEnabled());

    // Newer submission B arrives on server before reviewer clicks Accept.
    reviews.set("T-2", {
      ticket: t2Attempt2,
      submission: {
        seq: 30,
        summary: "Candidate B on ticket page",
        evidence: [evidenceB],
      },
    });

    fireEvent.click(acceptBtn);

    const conflict = await screen.findByTestId("review-conflict");
    expect(conflict).toHaveAttribute("role", "alert");
    expect(conflict).toHaveTextContent(/newer submission arrived/i);
    expect(posts).toHaveLength(1);
    expect(posts[0].body).toEqual({
      accept: { note: null, actor: "human:web", expected_submission_seq: 10 },
    });
    expect(screen.getByTestId("submission-summary")).toHaveTextContent("Candidate B on ticket page");
    expect(screen.getByTestId("submission-evidence")).toHaveTextContent("ART-B-00000030");

    // After re-reviewing B, ordinary Accept sends expected_submission_seq: 30.
    fireEvent.click(screen.getByTestId("action-accept"));
    await waitFor(() => expect(posts).toHaveLength(2));
    expect(posts[1].body).toEqual({
      accept: { note: null, actor: "human:web", expected_submission_seq: 30 },
    });
  });

  it("handles 409 when the ticket is already closed in another tab (TicketView and ReviewView)", async () => {
    const t2Closed = ticket({ id: "T-2", objective: "add a login page", state: "closed", attempts: 1 });
    transitionResponse = () =>
      json({ error: "invalid_transition", message: "invalid transition: ticket T-2 is closed" }, 409);

    const first = renderAt("/ticket/T-2");
    await screen.findByText("Added login page and session cookie.");
    await waitFor(() => expect(screen.getByTestId("action-accept")).toBeEnabled());

    // Ticket is already closed on the server when the reviewer clicks Accept.
    const originalReview = reviews.get("T-2")!;
    reviews.set("T-2", {
      ticket: t2Closed,
      submission: originalReview.submission,
    });

    fireEvent.click(screen.getByTestId("action-accept"));

    const conflict = await screen.findByTestId("review-conflict");
    expect(conflict).toHaveAttribute("role", "alert");
    expect(conflict).toHaveTextContent(/no longer awaiting review/i);
    expect(conflict).toHaveTextContent(/closed/i);
    expect(posts).toHaveLength(1);
    expect(screen.queryByTestId("action-accept")).toBeNull();
    expect(screen.queryByTestId("action-reject")).toBeNull();
    first.unmount();

    // Same 409 already-closed scenario on ReviewView: card stays visible with conflict alert.
    posts = [];
    reviews.set("T-2", originalReview);
    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Added login page and session cookie.");
    await waitFor(() => expect(within(card).getByTestId("action-accept")).toBeEnabled());

    reviews.set("T-2", {
      ticket: t2Closed,
      submission: originalReview.submission,
    });

    fireEvent.click(within(card).getByTestId("action-accept"));
    const reviewConflict = await within(card).findByTestId("review-conflict");
    expect(reviewConflict).toHaveAttribute("role", "alert");
    expect(reviewConflict).toHaveTextContent(/no longer awaiting review/i);
    expect(reviewConflict).toHaveTextContent(/closed/i);
    expect(posts).toHaveLength(1);
    expect(within(card).queryByTestId("action-accept")).toBeNull();
    expect(within(card).queryByTestId("action-reject")).toBeNull();
  });

  it("renders a stub notice for an unbuilt view", async () => {
    renderAt("/graph");
    expect(screen.getByTestId("not-built")).toBeInTheDocument();
    expect(screen.getByText(/not built yet/i)).toBeInTheDocument();
  });

  it("still renders Status and Backlog", async () => {
    renderAt("/backlog");
    await waitFor(() => expect(screen.getByTestId("backlog-view")).toBeInTheDocument());
    await waitFor(() => expect(screen.getByText("T-1")).toBeInTheDocument());
  });

  it("auto-recovers a failed /review fetch when the connection reconnects to live without manual Retry", async () => {
    reviewResponse = () => json({ error: "internal", message: "server restarting" }, 503);

    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByTestId("review-error");
    expect(within(card).getByTestId("action-accept")).toBeDisabled();
    expect(within(card).getByTestId("action-reject")).toBeDisabled();
    await waitFor(() => expect(closeEvents).not.toBeNull());

    // Simulate server drop -> status becomes "reconnecting".
    closeEvents!();
    const banner = await screen.findByTestId("connection-banner");
    expect(screen.getByTestId("connection-status")).toHaveTextContent("Reconnecting");

    // Server comes back up and answers GET /tickets/T-2/review cleanly.
    reviewResponse = null;
    fireEvent.click(within(banner).getByRole("button", { name: "Retry now" }));

    // Reconnecting to "live" auto-recovers /review without clicking the review card's Retry button.
    await waitFor(() => expect(screen.getByTestId("connection-status")).toHaveTextContent("Live"));
    await within(card).findByText("Added login page and session cookie.");
    expect(within(card).queryByTestId("review-error")).toBeNull();
    expect(within(card).getByTestId("submission-evidence")).toHaveTextContent("ART-000000000002");
    await waitFor(() => expect(within(card).getByTestId("action-accept")).toBeEnabled());
    expect(within(card).getByTestId("action-reject")).toBeEnabled();
  });

  it("keeps a pinned submitted review and Send Back draft intact across disconnect/reconnect and surfaces stale banner on offline resubmission without duplicate evidence", async () => {
    renderAt("/review");
    const card = await screen.findByTestId("review-T-2");
    await within(card).findByText("Added login page and session cookie.");
    await waitFor(() => expect(pushEvent).not.toBeNull());
    await waitFor(() => expect(within(card).getByTestId("action-reject")).toBeEnabled());
    expect(reviewFetchCount).toBe(1);

    // Advance history cursor to head 10 and open a Send Back draft bound to candidate A.
    pushEvent!(
      event({
        seq: 10,
        kind: "ticket.submitted",
        subject: "T-2",
        payload: { ticket: "T-2", summary: "Added login page and session cookie." },
      }),
    );
    fireEvent.click(within(card).getByTestId("action-reject"));
    fireEvent.change(within(card).getByLabelText("What should the next attempt fix?"), {
      target: { value: "draft surviving server restart" },
    });

    // Server drops unexpectedly -> status becomes "reconnecting".
    closeEvents!();
    const banner = await screen.findByTestId("connection-banner");
    expect(screen.getByTestId("connection-status")).toHaveTextContent("Reconnecting");

    // While disconnected, an offline resubmission B lands at seq 14 with ART-B-00000014.
    const t2Attempt2 = ticket({ id: "T-2", objective: "add a login page", state: "submitted", attempts: 2 });
    const evidenceA = makeEvidence({ ticket: "T-2", artifact: "ART-000000000002" });
    const evidenceB = makeEvidence({ ticket: "T-2", artifact: "ART-B-00000014" });
    snapshot = stateSnapshot({
      head: 15,
      tickets: snapshot.tickets.map((item) => (item.id === "T-2" ? t2Attempt2 : item)),
      evidence: [evidenceA, evidenceB],
    });
    reviews.set("T-2", {
      ticket: t2Attempt2,
      submission: {
        seq: 14,
        summary: "Offline resubmission B after restart",
        evidence: [evidenceB],
      },
    });

    // Reconnect: status returns to "live" and SSE resumes from cursor 10.
    fireEvent.click(within(banner).getByRole("button", { name: "Retry now" }));
    await waitFor(() => expect(screen.getByTestId("connection-status")).toHaveTextContent("Live"));
    await waitFor(() => expect(eventUrls).toHaveLength(2));
    expect(eventUrls[1]).toBe("/events?from=10");

    // Replay offline events (plus a live re-attach of the same artifact) over the reconnected SSE stream.
    pushEvent!(event({ seq: 11, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "submitted", to: "recovery" } }));
    pushEvent!(event({ seq: 12, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "recovery", to: "ready" } }));
    pushEvent!(event({ seq: 13, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "ready", to: "running" } }));
    pushEvent!(event({ seq: 14, kind: "ticket.submitted", subject: "T-2", payload: { ticket: "T-2", summary: "Offline resubmission B after restart" } }));
    pushEvent!(event({ seq: 15, kind: "ticket.state_changed", subject: "T-2", payload: { ticket: "T-2", from: "running", to: "submitted" } }));
    pushEvent!(
      event({
        seq: 16,
        kind: "ticket.updated",
        subject: "T-2",
        payload: {
          ticket: "T-2",
          fields: {
            evidence_attached: {
              kind: "review",
              artifact: "ART-B-00000014",
              summary: "submission evidence",
            },
          },
        },
      }),
    );

    // Pinned review must NOT auto-refetch or drop the Send Back draft; stale banner surfaces instead.
    const staleBanner = await within(card).findByTestId("review-stale-banner");
    expect(reviewFetchCount).toBe(1);
    expect(within(card).getByTestId("submission-summary")).toHaveTextContent("Added login page and session cookie.");
    const pinnedItems = within(within(card).getByTestId("submission-evidence")).getAllByRole("listitem");
    expect(pinnedItems).toHaveLength(1);
    expect(pinnedItems[0]).toHaveTextContent("ART-000000000002");
    expect(within(card).getByLabelText("What should the next attempt fix?")).toHaveValue(
      "draft surviving server restart",
    );

    // Explicitly loading the latest submission switches cleanly to B with zero duplicate evidence.
    fireEvent.click(within(staleBanner).getByRole("button", { name: "Load latest submission" }));
    await within(card).findByText("Offline resubmission B after restart");
    const refreshedItems = within(within(card).getByTestId("submission-evidence")).getAllByRole("listitem");
    expect(refreshedItems).toHaveLength(1);
    expect(refreshedItems[0]).toHaveTextContent("ART-B-00000014");
    expect(within(card).queryByTestId("review-stale-banner")).toBeNull();
  });
});
