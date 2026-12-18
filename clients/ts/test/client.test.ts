import { describe, expect, it, vi } from "vitest";
import { TicketmasterClient } from "../src/client.js";
import { TicketmasterApiError } from "../src/domain.js";

function jsonResponse(status: number, body: unknown): Response {
  return {
    status,
    ok: status >= 200 && status < 300,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

describe("TicketmasterClient", () => {
  it("sends a JSON POST with a bearer token and decodes the response", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(url.toString()).toBe("http://127.0.0.1:4173/tickets");
      expect(init?.method).toBe("POST");
      expect((init?.headers as Record<string, string>).Authorization).toBe("Bearer secret");
      expect(JSON.parse(init?.body as string)).toMatchObject({ objective: "Ship it" });
      return jsonResponse(201, {
        ticket: { id: "T-1", objective: "Ship it" },
        events: [],
      });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      token: "secret",
      fetch: fetchMock as unknown as typeof fetch,
    });

    const result = await client.createTicket({
      kind: "work",
      objective: "Ship it",
      executor: { role: "coder_fast", human_required: false, min_capability: "any" },
      verification: "none",
      retry: { max_attempts: 1, base_delay_seconds: 0, backoff_multiplier: 1, max_delay_seconds: 0 },
      actor: "P-1",
    });

    expect(result.ticket.id).toBe("T-1");
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("throws TicketmasterApiError with the server's error code/message on a non-2xx response", async () => {
    const fetchMock = vi.fn(async () =>
      jsonResponse(404, { error: "not_found", message: "ticket T-9 not found" }),
    );
    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await expect(client.getTicket("T-9")).rejects.toMatchObject(
      new TicketmasterApiError(404, { error: "not_found", message: "ticket T-9 not found" }),
    );
  });

  it.each(["", "/proxy/ticketmaster"])(
    "builds REST routes for the server origin and optional path %s",
    async (prefix) => {
      const seen: string[] = [];
      const fetchMock = vi.fn(async (url: URL) => {
        seen.push(url.pathname + url.search);
        return jsonResponse(200, {});
      });
      const client = new TicketmasterClient({
        baseUrl: "http://127.0.0.1:4173" + prefix,
        fetch: fetchMock as unknown as typeof fetch,
      });

      await client.health();
      await client.getState();
      await client.listTickets();
      await client.getGraph();
      await client.listDecisions();
      await client.listMilestones();
      await client.listArtifacts();
      await client.getPresence();
      await client.getMetrics();

      expect(seen).toEqual([
        "/health",
        "/state",
        "/tickets",
        "/graph",
        "/decisions",
        "/milestones",
        "/artifacts",
        "/presence",
        "/metrics",
      ].map((path) => prefix + path));
    },
  );

  it("posts accept transition with note and actor", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(url.toString()).toBe("http://127.0.0.1:4173/tickets/T-1/transition");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(init?.body as string)).toEqual({
        accept: { note: "good work", actor: "P-1" },
      });
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-1", { accept: { note: "good work", actor: "P-1" } });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("posts accept transition with null note", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(JSON.parse(init?.body as string)).toEqual({
        accept: { note: null, actor: "P-1" },
      });
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-1", { accept: { note: null, actor: "P-1" } });
  });

  it("posts accept transition without note", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(JSON.parse(init?.body as string)).toEqual({
        accept: { actor: "P-1" },
      });
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-1", { accept: { actor: "P-1" } });
  });

  it("posts reject transition with reason and actor", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(url.toString()).toBe("http://127.0.0.1:4173/tickets/T-1/transition");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(init?.body as string)).toEqual({
        reject: { reason: "not ready", actor: "P-1" },
      });
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-1", { reject: { reason: "not ready", actor: "P-1" } });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("posts retry transition with guidance and actor", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(url.toString()).toBe("http://127.0.0.1:4173/tickets/T-1/transition");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(init?.body as string)).toEqual({
        retry: { guidance: "try a different approach", actor: "P-1" },
      });
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-1", { retry: { guidance: "try a different approach", actor: "P-1" } });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("posts retry transition with null guidance", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(JSON.parse(init?.body as string)).toEqual({
        retry: { guidance: null, actor: "P-1" },
      });
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-1", { retry: { guidance: null, actor: "P-1" } });
  });

  it("posts retry transition without guidance", async () => {
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(JSON.parse(init?.body as string)).toEqual({
        retry: { actor: "P-1" },
      });
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-1", { retry: { actor: "P-1" } });
  });

  it.each(["", "/proxy/ticketmaster"])(
    "fetches ticket review with current submission for prefix %j",
    async (prefix) => {
      const reviewBody = {
        ticket: { id: "T-7", state: "submitted", objective: "Add review coverage" },
        submission: {
          seq: 11,
          summary: "Implemented and verified",
          evidence: [
            {
              ticket: "T-7",
              kind: "test_run",
              artifact: "A-3",
              produced_by: "agent:worker",
              ts: "2026-12-16T00:00:00Z",
              summary: "All tests pass",
            },
          ],
        },
      };
      const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
        expect(url.toString()).toBe(`http://127.0.0.1:4173${prefix}/tickets/T-7/review`);
        expect(init?.method).toBe("GET");
        expect((init?.headers as Record<string, string>).Authorization).toBe("Bearer secret");
        return jsonResponse(200, reviewBody);
      });

      const client = new TicketmasterClient({
        baseUrl: `http://127.0.0.1:4173${prefix}`,
        token: "secret",
        fetch: fetchMock as unknown as typeof fetch,
      });

      const result = await client.getTicketReview("T-7");
      expect(result).toEqual(reviewBody);
      expect(fetchMock).toHaveBeenCalledTimes(1);
    },
  );

  it.each(["", "/proxy/ticketmaster"])(
    "decodes a null submission from getTicketReview for prefix %j",
    async (prefix) => {
      const reviewBody = {
        ticket: { id: "T-8", state: "ready", objective: "Awaiting work" },
        submission: null,
      };
      const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
        expect(url.toString()).toBe(`http://127.0.0.1:4173${prefix}/tickets/T-8/review`);
        expect(init?.method).toBe("GET");
        return jsonResponse(200, reviewBody);
      });

      const client = new TicketmasterClient({
        baseUrl: `http://127.0.0.1:4173${prefix}`,
        fetch: fetchMock as unknown as typeof fetch,
      });

      const result = await client.getTicketReview("T-8");
      expect(result.ticket.id).toBe("T-8");
      expect(result.submission).toBeNull();
      expect(fetchMock).toHaveBeenCalledTimes(1);
    },
  );

  it("posts accept and reject transitions with expected_submission_seq when provided", async () => {
    const bodies: unknown[] = [];
    const fetchMock = vi.fn(async (url: URL, init?: RequestInit) => {
      expect(url.toString()).toBe("http://127.0.0.1:4173/tickets/T-7/transition");
      expect(init?.method).toBe("POST");
      bodies.push(JSON.parse(init?.body as string));
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-7", {
      accept: { note: "looks good", actor: "P-1", expected_submission_seq: 11 },
    });
    await client.transition("T-7", {
      reject: { reason: "needs edge cases", actor: "P-1", expected_submission_seq: 11 },
    });

    expect(bodies).toEqual([
      { accept: { note: "looks good", actor: "P-1", expected_submission_seq: 11 } },
      { reject: { reason: "needs edge cases", actor: "P-1", expected_submission_seq: 11 } },
    ]);
  });

  it("omits expected_submission_seq from accept and reject payloads when absent", async () => {
    const bodies: Array<Record<string, Record<string, unknown>>> = [];
    const fetchMock = vi.fn(async (_url: URL, init?: RequestInit) => {
      bodies.push(JSON.parse(init?.body as string) as Record<string, Record<string, unknown>>);
      return jsonResponse(200, { events: [] });
    });

    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    await client.transition("T-7", { accept: { note: null, actor: "P-1" } });
    await client.transition("T-7", {
      accept: { note: null, actor: "P-1", expected_submission_seq: undefined },
    });
    await client.transition("T-7", { reject: { reason: "not ready", actor: "P-1" } });

    expect(bodies).toEqual([
      { accept: { note: null, actor: "P-1" } },
      { accept: { note: null, actor: "P-1" } },
      { reject: { reason: "not ready", actor: "P-1" } },
    ]);
    for (const body of bodies) {
      const payload = body.accept ?? body.reject;
      expect(payload).toBeDefined();
      expect(Object.prototype.hasOwnProperty.call(payload, "expected_submission_seq")).toBe(false);
    }
  });

  it("throws TicketmasterApiError with status 409 and code conflict on stale transition", async () => {
    const fetchMock = vi.fn(async () =>
      jsonResponse(409, { error: "conflict", message: "submission changed (expected seq 11)" }),
    );
    const client = new TicketmasterClient({
      baseUrl: "http://127.0.0.1:4173",
      fetch: fetchMock as unknown as typeof fetch,
    });

    let caught: unknown;
    try {
      await client.transition("T-7", {
        accept: { note: null, actor: "P-1", expected_submission_seq: 11 },
      });
    } catch (error) {
      caught = error;
    }

    expect(caught).toBeInstanceOf(TicketmasterApiError);
    expect(caught).toMatchObject({
      status: 409,
      code: "conflict",
      message: "conflict: submission changed (expected seq 11)",
    });
  });
});
