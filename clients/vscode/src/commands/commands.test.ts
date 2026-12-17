import type { TicketmasterClient } from "@ticketmaster/client";
import { beforeEach, describe, expect, it, vi } from "vitest";

// `commands.ts` imports `vscode`, which is only available inside a real
// extension host (see `../../vitest.config.ts`'s note on host-integration
// files). Mock just enough of the API surface `registerCommands` touches so
// this suite can capture and invoke the registered command callbacks
// directly, and assert on the exact request bodies they send through the
// mocked `TicketmasterClient` — the wire-shape bugs this task fixes.
const mocks = vi.hoisted(() => ({
  registerCommand: vi.fn(),
  showInputBox: vi.fn(),
  showQuickPick: vi.fn(),
  showInformationMessage: vi.fn(),
  showWarningMessage: vi.fn(),
  showErrorMessage: vi.fn(),
  openTextDocument: vi.fn(),
  showTextDocument: vi.fn(),
}));

vi.mock("vscode", () => ({
  commands: { registerCommand: mocks.registerCommand },
  window: {
    showInputBox: mocks.showInputBox,
    showQuickPick: mocks.showQuickPick,
    showInformationMessage: mocks.showInformationMessage,
    showWarningMessage: mocks.showWarningMessage,
    showErrorMessage: mocks.showErrorMessage,
    showTextDocument: mocks.showTextDocument,
    activeTextEditor: undefined,
    terminals: [],
    createTerminal: vi.fn(),
  },
  workspace: {
    workspaceFolders: undefined,
    asRelativePath: vi.fn((uri: unknown) => String(uri)),
    openTextDocument: mocks.openTextDocument,
  },
}));

const { registerCommands } = await import("./commands");
type CommandDeps = Parameters<typeof registerCommands>[1];

function callbackFor(commandId: string): (...args: unknown[]) => unknown {
  const call = mocks.registerCommand.mock.calls.find(
    (c: unknown[]) => c[0] === commandId,
  );
  if (!call) {
    throw new Error(`command ${commandId} was never registered`);
  }
  return call[1] as (...args: unknown[]) => unknown;
}

function makeClient(): TicketmasterClient {
  return {
    acquireLease: vi.fn().mockResolvedValue({ lease: {}, events: [] }),
    createArtifact: vi
      .fn()
      .mockResolvedValue({ artifact: { id: "A-1" }, events: [] }),
    attachEvidence: vi.fn().mockResolvedValue({ events: [] }),
    transition: vi.fn().mockResolvedValue({ events: [] }),
    createDecision: vi
      .fn()
      .mockResolvedValue({ decision: { id: "D-1" }, events: [] }),
    listTickets: vi.fn().mockResolvedValue([]),
  } as unknown as TicketmasterClient;
}

function makeDeps(client: TicketmasterClient): CommandDeps {
  return {
    client,
    treeProvider: { refresh: vi.fn().mockResolvedValue(undefined) },
    leaseDecorationProvider: { refresh: vi.fn().mockResolvedValue(undefined) },
    codeLensProvider: { refresh: vi.fn().mockResolvedValue(undefined) },
  } as unknown as CommandDeps;
}

describe("registerCommands", () => {
  beforeEach(() => {
    mocks.registerCommand.mockClear();
    mocks.showInputBox.mockReset();
    mocks.showQuickPick.mockReset();
    mocks.showErrorMessage.mockClear();
    mocks.openTextDocument.mockClear();
  });

  it("claimTicket acquires a lease with ttl_seconds and actor (no ttlSeconds)", async () => {
    const client = makeClient();
    const deps = makeDeps(client);
    registerCommands({ subscriptions: [] } as never, deps);

    await callbackFor("ticketmaster.claimTicket")("T-1");

    expect(client.acquireLease).toHaveBeenCalledTimes(1);
    const [id, body] = (client.acquireLease as ReturnType<typeof vi.fn>).mock
      .calls[0] as [string, Record<string, unknown>];
    expect(id).toBe("T-1");
    expect(body).toMatchObject({ ttl_seconds: 600 });
    expect(body.actor).toBeTruthy();
    expect(body).not.toHaveProperty("ttlSeconds");
  });

  it("submitWithEvidence attaches evidence then submits with no top-level trigger", async () => {
    const client = makeClient();
    const deps = makeDeps(client);
    mocks.showInputBox.mockResolvedValue("ran the tests, all green");
    registerCommands({ subscriptions: [] } as never, deps);

    await callbackFor("ticketmaster.submitWithEvidence")("T-1");

    expect(client.createArtifact).toHaveBeenCalledTimes(1);
    expect(client.attachEvidence).toHaveBeenCalledTimes(1);
    const [evidenceId, evidenceBody] = (
      client.attachEvidence as ReturnType<typeof vi.fn>
    ).mock.calls[0] as [string, Record<string, unknown>];
    expect(evidenceId).toBe("T-1");
    expect(evidenceBody.kind).toBe("human_attestation");
    expect(evidenceBody.artifact).toBe("A-1");

    expect(client.transition).toHaveBeenCalledTimes(1);
    const [ticketId, command] = (
      client.transition as ReturnType<typeof vi.fn>
    ).mock.calls[0] as [string, Record<string, unknown>];
    expect(ticketId).toBe("T-1");
    expect(command).toEqual({
      submit: {
        summary: "ran the tests, all green",
        evidence: ["A-1"],
        actor: expect.any(String),
      },
    });
    expect(command).not.toHaveProperty("trigger");
  });
});

describe("review ticket", () => {
  function setupReview() {
    mocks.showInputBox.mockReset();
    mocks.showQuickPick.mockReset();
    mocks.showErrorMessage.mockClear();
    mocks.openTextDocument.mockClear();
    const client = Object.assign(makeClient(), {
      getTicket: vi.fn().mockResolvedValue({ state: "submitted", objective: "Add tests" }),
      getState: vi.fn().mockResolvedValue({ evidence: [
        { ticket: "T-1", artifact: "A-1", kind: "human_attestation", summary: "Fixture output" },
        { ticket: "T-2", artifact: "A-2", summary: "Other ticket" },
      ] }),
      getTicketEvents: vi.fn(async (_id: string, after?: number) =>
        after === undefined
          ? { events: [{ seq: 2, kind: "ticket.submitted", payload: { summary: "Old summary" } }], next: 2 }
          : { events: [{ seq: 5, kind: "ticket.submitted", payload: { summary: "Current summary" } }], next: null },
      ),
    });
    const deps = makeDeps(client);
    mocks.registerCommand.mockClear();
    registerCommands({ subscriptions: [] } as never, deps);
    const run = () => callbackFor("ticketmaster.reviewTicket")("T-1");
    return { client, deps, run };
  }

  it("shows current paginated summary and ticket evidence and accepts with an optional note", async () => {
    const { client, deps, run } = setupReview();
    mocks.showQuickPick.mockResolvedValue("Accept");
    mocks.showInputBox.mockResolvedValue("");
    await run();
    const [document] = mocks.openTextDocument.mock.calls[0];
    expect(document.content).toContain("Current summary");
    expect(document.content).toContain("A-1 (human_attestation) — Fixture output");
    expect(document.content).not.toMatch(/Old summary|Other ticket/);
    expect(client.transition).toHaveBeenCalledWith("T-1", {
      accept: { note: null, actor: expect.stringMatching(/^human:/) },
    });
    expect(deps.treeProvider.refresh).toHaveBeenCalledOnce();
  });

  it.each([undefined, "  "])("leaves the ticket submitted for send-back input %s", async (input) => {
    const { client, run } = setupReview();
    mocks.showQuickPick.mockResolvedValue("Send Back");
    mocks.showInputBox.mockResolvedValue(input);
    await run();
    expect(client.transition).not.toHaveBeenCalled();
  });

  it("sends back with a trimmed reason and displays server refusal", async () => {
    const { client, deps, run } = setupReview();
    mocks.showQuickPick.mockResolvedValue("Send Back");
    mocks.showInputBox.mockResolvedValue("  Add boundary tests  ");
    vi.mocked(client.transition).mockRejectedValue(new Error("Only an authorized reviewer can decide"));
    await run();
    expect(client.transition).toHaveBeenCalledWith("T-1", {
      reject: { reason: "Add boundary tests", actor: expect.stringMatching(/^human:/) },
    });
    expect(mocks.showErrorMessage).toHaveBeenCalledWith(expect.stringContaining("authorized reviewer"));
    expect(deps.treeProvider.refresh).not.toHaveBeenCalled();
  });

  it("stops on a repeated history cursor without sending a transition", async () => {
    const { client, run } = setupReview();
    client.getTicketEvents.mockResolvedValue({ events: [], next: 2 });
    await run();
    expect(client.getTicketEvents).toHaveBeenCalledTimes(2);
    expect(client.transition).not.toHaveBeenCalled();
    expect(mocks.showErrorMessage).toHaveBeenCalledWith(expect.stringContaining("invalid pagination cursor"));
  });

  it("rejects a superseded review", async () => {
    const { client, run } = setupReview();
    mocks.showQuickPick.mockResolvedValue("Accept");
    mocks.showInputBox.mockResolvedValue("");
    client.getTicketEvents
      .mockResolvedValueOnce({ events: [{ seq: 5, kind: "ticket.submitted", payload: { summary: "Review this" } }], next: null })
      .mockResolvedValueOnce({ events: [{ seq: 8, kind: "ticket.submitted", payload: { summary: "Different attempt" } }], next: null });
    await run();
    expect(client.transition).not.toHaveBeenCalled();
    expect(mocks.showErrorMessage).toHaveBeenCalledWith(expect.stringContaining("submission changed"));
  });
});
