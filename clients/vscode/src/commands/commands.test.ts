import { TicketmasterApiError, type TicketmasterClient } from "@ticketmaster/client";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { MissingServerTokenError } from "../serverCredentials";
import type { TicketNode } from "../tree/treeModel";

// `commands.ts` imports `vscode`, which is only available inside a real
// extension host (see `../../vitest.config.ts`'s note on host-integration
// files). Mock just enough of the API surface `registerCommands` touches so
// this suite can capture and invoke the registered command callbacks
// directly, and assert on the exact request bodies they send through the
// mocked `TicketmasterClient` — the wire-shape bugs this task fixes.
const mocks = vi.hoisted(() => ({
  registerCommand: vi.fn(),
  executeCommand: vi.fn(),
  showInputBox: vi.fn(),
  showQuickPick: vi.fn(),
  showInformationMessage: vi.fn(),
  showWarningMessage: vi.fn(),
  showErrorMessage: vi.fn(),
  openTextDocument: vi.fn(),
  showTextDocument: vi.fn(),
}));

const execFile = vi.hoisted(() => vi.fn());
vi.mock("node:child_process", () => ({ execFile }));

vi.mock("vscode", () => ({
  commands: {
    registerCommand: mocks.registerCommand,
    executeCommand: mocks.executeCommand,
  },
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
    getTicket: vi.fn().mockResolvedValue({ id: "T-1", state: "ready", objective: "Add tests" }),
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
    setServerToken: vi.fn().mockResolvedValue(undefined),
  } as unknown as CommandDeps;
}

function makeTicketNode(id: string, state: TicketNode["state"] = "ready"): TicketNode {
  return {
    kind: "ticket",
    id,
    label: `${id} Add tests`,
    state,
    badge: { text: state.toUpperCase(), icon: "circle-outline" },
    ticket: { id, state, objective: "Add tests" } as TicketNode["ticket"],
    children: [],
  };
}

describe("registerCommands", () => {
  beforeEach(() => {
    mocks.registerCommand.mockClear();
    mocks.executeCommand.mockReset();
    mocks.showInputBox.mockReset();
    mocks.showQuickPick.mockReset();
    mocks.showInformationMessage.mockReset();
    mocks.showWarningMessage.mockReset();
    mocks.showErrorMessage.mockReset();
    mocks.openTextDocument.mockClear();
    mocks.showTextDocument.mockClear();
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

  it("extracts ticket id from a TicketNode passed by view/item/context menus", async () => {
    const client = makeClient();
    const deps = makeDeps(client);
    registerCommands({ subscriptions: [] } as never, deps);

    const node = makeTicketNode("T-7");
    await callbackFor("ticketmaster.openTicket")(node);
    expect(client.getTicket).toHaveBeenCalledWith("T-7");

    await callbackFor("ticketmaster.claimTicket")(node);
    expect(client.acquireLease).toHaveBeenCalledWith(
      "T-7",
      expect.objectContaining({ ttl_seconds: 600 }),
    );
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

  it("runOnSelection dispatches the selection as one argv entry, without a shell", async () => {
    const vscode = await import("vscode");
    const selection = "fix $(rm -rf ~) `id`";
    Object.assign(vscode.window, {
      activeTextEditor: { selection: {}, document: { getText: () => selection } },
    });
    execFile.mockImplementation((...args: unknown[]) => {
      (args[3] as (e: null, out: string, err: string) => void)(null, "Dispatched ticket T-2\n", "");
    });
    registerCommands({ subscriptions: [] } as never, makeDeps(makeClient()));

    await callbackFor("ticketmaster.runOnSelection")();

    expect(execFile.mock.calls[0]?.slice(0, 2)).toEqual(["tm", ["ticket", "dispatch", "--", selection]]);
    expect(mocks.showInformationMessage).toHaveBeenCalledWith("Dispatched ticket T-2");
    Object.assign(vscode.window, { activeTextEditor: undefined });
  });

  it("catches auth errors on refresh and offers Set Server Token recovery", async () => {
    const client = makeClient();
    const deps = makeDeps(client);
    vi.mocked(deps.treeProvider.refresh).mockRejectedValueOnce(new MissingServerTokenError());
    mocks.showWarningMessage.mockResolvedValueOnce("Set Server Token");
    registerCommands({ subscriptions: [] } as never, deps);

    await expect(callbackFor("ticketmaster.refresh")()).resolves.toBeUndefined();

    expect(mocks.showWarningMessage).toHaveBeenCalledWith(
      expect.stringContaining("Set Server Token"),
      "Set Server Token",
    );
    expect(deps.setServerToken).toHaveBeenCalledOnce();
  });
});

describe("review ticket", () => {
  function setupReview() {
    mocks.showInputBox.mockReset();
    mocks.showQuickPick.mockReset();
    mocks.showErrorMessage.mockReset();
    mocks.showWarningMessage.mockReset();
    mocks.showInformationMessage.mockReset();
    mocks.openTextDocument.mockClear();
    mocks.showTextDocument.mockClear();
    const client = Object.assign(makeClient(), {
      getTicketReview: vi.fn().mockResolvedValue({
        ticket: { state: "submitted", objective: "Add tests" },
        submission: {
          seq: 5,
          summary: "Current summary",
          evidence: [{ ticket: "T-1", artifact: "A-1", kind: "human_attestation", summary: "Fixture output" }],
        },
      }),
    });
    const deps = makeDeps(client);
    mocks.registerCommand.mockClear();
    registerCommands({ subscriptions: [] } as never, deps);
    const run = (arg?: unknown) => callbackFor("ticketmaster.reviewTicket")(arg ?? "T-1");
    const runCommandPalette = () => callbackFor("ticketmaster.reviewTicket")();
    return { client, deps, run, runCommandPalette };
  }

  it("shows current submission summary and evidence and accepts with an optional note", async () => {
    const { client, deps, run } = setupReview();
    mocks.showQuickPick.mockResolvedValue("Accept");
    mocks.showInputBox.mockResolvedValue("");
    await run();
    const [document] = mocks.openTextDocument.mock.calls[0];
    expect(document.content).toContain("Current summary");
    expect(document.content).toContain("A-1 (human_attestation) — Fixture output");
    expect(client.transition).toHaveBeenCalledWith("T-1", {
      accept: { note: null, actor: expect.stringMatching(/^human:/), expected_submission_seq: 5 },
    });
    expect(deps.treeProvider.refresh).toHaveBeenCalledOnce();
  });

  it("renders a legacy or evidence-less submission with empty evidence cleanly", async () => {
    const { client, run } = setupReview();
    vi.mocked(client.getTicketReview).mockResolvedValueOnce({
      ticket: { id: "T-1", state: "submitted", objective: "Legacy review" } as never,
      submission: { seq: 4, summary: "Legacy summary", evidence: [] },
    });
    mocks.showQuickPick.mockResolvedValueOnce(undefined);
    await run("T-1");
    const [document] = mocks.openTextDocument.mock.calls[0];
    expect(document.content).toContain("Legacy summary");
    expect(document.content).toContain("No evidence attached.");
    expect(client.transition).not.toHaveBeenCalled();
  });

  it("informs the user when Command Palette Review Ticket finds no submitted tickets", async () => {
    const { client, runCommandPalette } = setupReview();
    vi.mocked(client.listTickets).mockResolvedValueOnce([
      { id: "T-1", state: "ready", objective: "Not submitted yet" } as never,
    ]);
    await runCommandPalette();
    expect(mocks.showQuickPick).not.toHaveBeenCalled();
    expect(client.getTicketReview).not.toHaveBeenCalled();
    expect(mocks.showInformationMessage).toHaveBeenCalledWith(
      "No submitted tickets are awaiting review.",
    );
  });

  it("lets Command Palette Review Ticket pick only from submitted tickets and accepts a TicketNode arg", async () => {
    const { client, run, runCommandPalette } = setupReview();
    vi.mocked(client.listTickets).mockResolvedValueOnce([
      { id: "T-1", state: "submitted", objective: "Ready for review" } as never,
      { id: "T-2", state: "ready", objective: "Still in progress" } as never,
    ]);
    mocks.showQuickPick
      .mockImplementationOnce(async (items: Array<{ label: string }>, options?: { placeHolder?: string }) => {
        expect(items.map((item) => item.label)).toEqual(["T-1"]);
        expect(options?.placeHolder).toBe("Select a submitted ticket to review");
        return items[0];
      })
      .mockResolvedValueOnce("Accept");
    mocks.showInputBox.mockResolvedValueOnce("");
    await runCommandPalette();
    expect(client.getTicketReview).toHaveBeenCalledWith("T-1");
    expect(client.transition).toHaveBeenCalledTimes(1);

    // Tree context-menu invocation passes a TicketNode directly.
    mocks.showQuickPick.mockResolvedValueOnce(undefined);
    await run(makeTicketNode("T-1", "submitted"));
    expect(client.getTicketReview).toHaveBeenCalledTimes(2);
    expect(client.getTicketReview).toHaveBeenLastCalledWith("T-1");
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
      reject: { reason: "Add boundary tests", actor: expect.stringMatching(/^human:/), expected_submission_seq: 5 },
    });
    expect(mocks.showErrorMessage).toHaveBeenCalledWith(expect.stringContaining("authorized reviewer"));
    expect(deps.treeProvider.refresh).not.toHaveBeenCalled();
  });

  it("reports a conflict if the submission changes after the preview without replaying when dismissed", async () => {
    const { client, deps, run } = setupReview();
    mocks.showQuickPick.mockResolvedValue("Accept");
    mocks.showInputBox.mockResolvedValue("");
    vi.mocked(client.transition).mockImplementation(async () => {
      expect(mocks.openTextDocument).toHaveBeenCalledOnce();
      throw new TicketmasterApiError(409, { error: "conflict", message: "The submission changed" });
    });
    await run();
    expect(client.getTicketReview).toHaveBeenCalledOnce();
    expect(client.transition).toHaveBeenCalledWith("T-1", {
      accept: { note: null, actor: expect.any(String), expected_submission_seq: 5 },
    });
    expect(mocks.showErrorMessage).toHaveBeenCalledWith(
      expect.stringContaining("Reopen Review Ticket"),
      "Reopen Review Ticket",
    );
    expect(mocks.showInformationMessage).not.toHaveBeenCalled();
    expect(deps.treeProvider.refresh).not.toHaveBeenCalled();
  });

  it("reopens Review Ticket on fresh submission when clicking Reopen Review Ticket after 409 without replaying stale decision", async () => {
    const { client, deps, run } = setupReview();
    vi.mocked(client.getTicketReview)
      .mockResolvedValueOnce({
        ticket: { id: "T-1", state: "submitted", objective: "Add tests" } as never,
        submission: { seq: 5, summary: "Stale summary", evidence: [] },
      })
      .mockResolvedValueOnce({
        ticket: { id: "T-1", state: "submitted", objective: "Add tests" } as never,
        submission: {
          seq: 9,
          summary: "Fresh replacement summary",
          evidence: [{ ticket: "T-1", artifact: "A-9", kind: "review", summary: "Fresh artifact", produced_by: "human:a", ts: "2026-01-01T00:00:00Z" }],
        },
      });
    vi.mocked(client.transition)
      .mockRejectedValueOnce(new TicketmasterApiError(409, { error: "conflict", message: "The submission changed" }))
      .mockResolvedValueOnce({ events: [] });
    mocks.showQuickPick
      .mockResolvedValueOnce("Accept")
      .mockResolvedValueOnce("Send Back");
    mocks.showInputBox
      .mockResolvedValueOnce("")
      .mockResolvedValueOnce("Check the fresh attempt");
    mocks.showErrorMessage.mockResolvedValueOnce("Reopen Review Ticket");

    await run("T-1");

    expect(client.getTicketReview).toHaveBeenCalledTimes(2);
    expect(mocks.openTextDocument).toHaveBeenCalledTimes(2);
    expect(mocks.openTextDocument.mock.calls[1][0].content).toContain("Fresh replacement summary");
    expect(mocks.openTextDocument.mock.calls[1][0].content).toContain("A-9 (review) — Fresh artifact");
    expect(client.transition).toHaveBeenCalledTimes(2);
    expect(client.transition).toHaveBeenNthCalledWith(1, "T-1", {
      accept: { note: null, actor: expect.any(String), expected_submission_seq: 5 },
    });
    expect(client.transition).toHaveBeenNthCalledWith(2, "T-1", {
      reject: { reason: "Check the fresh attempt", actor: expect.any(String), expected_submission_seq: 9 },
    });
    expect(deps.treeProvider.refresh).toHaveBeenCalledOnce();
  });

  it("offers Set Server Token action when reviewTicket encounters 401 without replaying", async () => {
    const { client, deps, run } = setupReview();
    vi.mocked(client.getTicketReview).mockRejectedValueOnce(
      new TicketmasterApiError(401, { error: "unauthorized", message: "invalid bearer token" }),
    );
    mocks.showErrorMessage.mockResolvedValueOnce("Set Server Token");

    await run("T-1");

    expect(mocks.showErrorMessage).toHaveBeenCalledWith(
      expect.stringContaining("Server authentication failed"),
      "Set Server Token",
    );
    expect(deps.setServerToken).toHaveBeenCalledOnce();
    expect(client.transition).not.toHaveBeenCalled();
  });
});
