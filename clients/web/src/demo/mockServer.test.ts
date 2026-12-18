import { afterEach, describe, expect, it, vi } from "vitest";
import { HttpError, TicketmasterClient } from "../api/client";
import { createDemoFetch } from "./mockServer";

afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe("demo mockServer review endpoints", () => {
  it("serves GET /tickets/:id/review and enforces expected_submission_seq with 409 conflict", async () => {
    vi.useFakeTimers();
    const client = new TicketmasterClient({ fetchImpl: createDemoFetch(), handle: "allie" });

    const review = await client.getTicketReview("T-3");
    expect(review.ticket.id).toBe("T-3");
    expect(review.ticket.state).toBe("submitted");
    expect(review.submission).not.toBeNull();
    expect(review.submission!.seq).toBeGreaterThan(0);
    expect(review.submission!.evidence).toHaveLength(1);
    expect(review.submission!.evidence[0].artifact).toBe("A-3");

    // Stale expected_submission_seq is rejected with 409 conflict.
    let caught: unknown = null;
    try {
      await client.act("T-3", { type: "accept", expectedSubmissionSeq: review.submission!.seq - 1 });
    } catch (err) {
      caught = err;
    }
    expect(caught).toBeInstanceOf(HttpError);
    expect((caught as HttpError).status).toBe(409);
    expect((caught as HttpError).code).toBe("conflict");

    // Matching expected_submission_seq succeeds and closes T-3.
    await client.act("T-3", { type: "accept", expectedSubmissionSeq: review.submission!.seq });
    const after = await client.getTicketReview("T-3");
    expect(after.ticket.state).toBe("closed");
  });
});
