import type { TicketmasterClient, TransitionCommand, WireEvent } from "@ticketmaster/client";
import * as vscode from "vscode";
import type { DecisionCodeLensProvider } from "../codelens/decisionCodeLensProvider";
import type { LeaseDecorationProvider } from "../leases/leaseDecorationProvider";
import type { TicketTreeProvider } from "../tree/ticketTreeProvider";

export interface CommandDeps {
  client: TicketmasterClient;
  treeProvider: TicketTreeProvider;
  leaseDecorationProvider: LeaseDecorationProvider;
  codeLensProvider: DecisionCodeLensProvider;
}

async function refreshAll(deps: CommandDeps): Promise<void> {
  await Promise.all([
    deps.treeProvider.refresh(),
    deps.leaseDecorationProvider.refresh(),
    deps.codeLensProvider.refresh(),
  ]);
}

async function pickTicketId(deps: CommandDeps, submittedOnly = false): Promise<string | undefined> {
  const tickets = (await deps.client.listTickets()).filter(
    (ticket) => !submittedOnly || ticket.state === "submitted",
  );
  const picked = await vscode.window.showQuickPick(
    tickets.map((t) => ({
      label: t.id,
      description: t.state,
      detail: t.objective,
    })),
    { placeHolder: "Select a ticket" },
  );
  return picked?.label;
}

async function currentSubmission(client: TicketmasterClient, id: string) {
  let cursor: number | undefined;
  let latest: WireEvent<"ticket.submitted"> | undefined;
  do {
    const { events, next } = await client.getTicketEvents(id, cursor);
    for (const event of events) {
      if (event.kind === "ticket.submitted") {
        latest = event as WireEvent<"ticket.submitted">;
      }
    }
    if (next !== null && (!Number.isSafeInteger(next) || next <= (cursor ?? 0))) {
      throw new Error("Ticket history returned an invalid pagination cursor.");
    }
    cursor = next ?? undefined;
  } while (cursor !== undefined);
  return latest;
}

async function reviewTicket(deps: CommandDeps, id: string): Promise<void> {
  const { client } = deps;
  const ticket = await client.getTicket(id);
  if (ticket.state !== "submitted") {
    throw new Error("The ticket is no longer awaiting review.");
  }

  const submission = await currentSubmission(client, id);
  if (!submission) {
    throw new Error("The submission could not be found in the ticket history.");
  }

  const snapshot = await client.getState();
  const evidence = snapshot.evidence.filter((item) => item.ticket === id);
  const document = await vscode.workspace.openTextDocument({
    language: "plaintext",
    content: [
      `${id} — ${ticket.objective}`,
      "",
      "Submission summary",
      submission.payload.summary,
      "",
      "Evidence attached to the ticket",
      ...(evidence.length
        ? evidence.map((item) => `${item.artifact} (${item.kind}) — ${item.summary}`)
        : ["No evidence attached."]),
    ].join("\n"),
  });
  await vscode.window.showTextDocument(document, { preview: true });

  const action = await vscode.window.showQuickPick(["Accept", "Send Back"], {
    placeHolder: `Review ${id}`,
  });
  if (!action) return;
  const sendBack = action === "Send Back";
  const input = await vscode.window.showInputBox({
    prompt: sendBack ? "What should the next attempt fix?" : "Acceptance note (optional)",
    validateInput: (value) => sendBack && !value.trim() ? "Enter a send-back reason." : undefined,
  });
  if (input === undefined || (sendBack && !input.trim())) return;

  const latest = await currentSubmission(client, id);
  if (latest?.seq !== submission.seq || (await client.getTicket(id)).state !== "submitted") {
    throw new Error("The submission changed. Reopen Review Ticket before deciding.");
  }

  const actor = `human:${process.env.USER ?? "unknown"}`;
  const command: TransitionCommand = sendBack
    ? { reject: { reason: input.trim(), actor } }
    : { accept: { note: input.trim() || null, actor } };
  await client.transition(id, command);
  void vscode.window.showInformationMessage(sendBack ? `Sent back ${id}` : `Accepted ${id}`);
  try {
    await refreshAll(deps);
  } catch (error) {
    void vscode.window.showWarningMessage(`Review saved for ${id}, but refresh failed: ${String(error)}`);
  }
}

export function registerCommands(
  context: vscode.ExtensionContext,
  deps: CommandDeps,
): void {
  const reviewing = new Set<string>();
  context.subscriptions.push(
    vscode.commands.registerCommand("ticketmaster.refresh", () =>
      refreshAll(deps),
    ),

    vscode.commands.registerCommand(
      "ticketmaster.openTicket",
      async (ticketId?: string) => {
        const id = ticketId ?? (await pickTicketId(deps));
        if (!id) {
          return;
        }
        const ticket = await deps.client.getTicket(id);
        const doc = await vscode.workspace.openTextDocument({
          language: "json",
          content: JSON.stringify(ticket, null, 2),
        });
        await vscode.window.showTextDocument(doc, { preview: true });
      },
    ),

    vscode.commands.registerCommand(
      "ticketmaster.reviewTicket",
      async (ticketId?: string) => {
        let id = ticketId;
        try {
          id ??= await pickTicketId(deps, true);
          if (!id || reviewing.has(id)) return;
          reviewing.add(id);
          try {
            await reviewTicket(deps, id);
          } finally {
            reviewing.delete(id);
          }
        } catch (error) {
          void vscode.window.showErrorMessage(`Could not review ${id ?? "ticket"}: ${String(error)}`);
        }
      },
    ),

    vscode.commands.registerCommand(
      "ticketmaster.claimTicket",
      async (ticketId?: string) => {
        const id = ticketId ?? (await pickTicketId(deps));
        if (!id) {
          return;
        }
        const holder = `human:${process.env.USER ?? "unknown"}`;
        await deps.client.acquireLease(id, {
          holder,
          ttl_seconds: 600,
          actor: holder,
        });
        await refreshAll(deps);
        void vscode.window.showInformationMessage(`Claimed ${id} as ${holder}`);
      },
    ),

    vscode.commands.registerCommand(
      "ticketmaster.submitWithEvidence",
      async (ticketId?: string) => {
        const id = ticketId ?? (await pickTicketId(deps));
        if (!id) {
          return;
        }
        const summary = await vscode.window.showInputBox({
          prompt: "Evidence summary (e.g. test output, diff description)",
        });
        if (!summary) {
          return;
        }
        const actor = `human:${process.env.USER ?? "unknown"}`;
        const { artifact } = await deps.client.createArtifact({
          kind: "report",
          media_type: "text/plain",
          bytes: Array.from(Buffer.from(summary, "utf8")),
          ticket: id,
          actor,
        });
        await deps.client.attachEvidence(id, {
          kind: "human_attestation",
          artifact: artifact.id,
          summary,
          actor,
        });
        await deps.client.transition(id, {
          submit: { summary, evidence: [artifact.id], actor },
        });
        await refreshAll(deps);
        void vscode.window.showInformationMessage(`Submitted ${id}`);
      },
    ),

    vscode.commands.registerCommand(
      "ticketmaster.recordDecision",
      async (decisionId?: string) => {
        if (decisionId) {
          const decisions = await deps.client.listDecisions();
          const decision = decisions.find((d) => d.id === decisionId);
          if (decision) {
            void vscode.window.showInformationMessage(
              `${decision.id}: ${decision.decision} — ${decision.reason}`,
            );
            return;
          }
        }
        const subject = await vscode.window.showInputBox({ prompt: "Subject" });
        if (!subject) {
          return;
        }
        const decision = await vscode.window.showInputBox({ prompt: "Decision" });
        if (!decision) {
          return;
        }
        const reason = await vscode.window.showInputBox({ prompt: "Reason" });
        if (!reason) {
          return;
        }
        const editor = vscode.window.activeTextEditor;
        const workspaceRoot = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
        const affectedPaths =
          editor && workspaceRoot
            ? [
                vscode.workspace.asRelativePath(editor.document.uri, false),
              ]
            : [];
        const actor = `human:${process.env.USER ?? "unknown"}`;
        await deps.client.createDecision({
          subject,
          decision,
          reason,
          affected_paths: affectedPaths,
          actor,
        });
        await refreshAll(deps);
      },
    ),

    vscode.commands.registerCommand("ticketmaster.runOnSelection", async () => {
      const editor = vscode.window.activeTextEditor;
      if (!editor) {
        return;
      }
      const selection = editor.document.getText(editor.selection);
      if (!selection.trim()) {
        void vscode.window.showWarningMessage(
          "Select some text before running tm on it.",
        );
        return;
      }
      const terminal =
        vscode.window.terminals.find((t) => t.name === "tm") ??
        vscode.window.createTerminal("tm");
      terminal.show();
      // `tm` (SPEC.md 15) reads free-form objectives from argv; quoting keeps
      // the selection as a single shell argument.
      terminal.sendText(`tm run -- ${JSON.stringify(selection)}`, true);
    }),
  );
}
