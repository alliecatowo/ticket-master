import { TicketmasterApiError, type TicketmasterClient, type TransitionCommand } from "@ticketmaster/client";
import { execFile } from "node:child_process";
import * as vscode from "vscode";
import type { DecisionCodeLensProvider } from "../codelens/decisionCodeLensProvider";
import type { LeaseDecorationProvider } from "../leases/leaseDecorationProvider";
import { authErrorMessage, errorMessage, isAuthError } from "../serverCredentials";
import type { TicketTreeProvider } from "../tree/ticketTreeProvider";
import type { TicketNode } from "../tree/treeModel";

export interface CommandDeps {
  client: TicketmasterClient;
  treeProvider: TicketTreeProvider;
  leaseDecorationProvider: LeaseDecorationProvider;
  codeLensProvider: DecisionCodeLensProvider;
  setServerToken?: () => Promise<void>;
}

class ReviewConflictError extends Error {
  constructor(cause: unknown) {
    super(
      "The decision conflicted with the current ticket state. Reopen Review Ticket before deciding.",
      { cause },
    );
    this.name = "ReviewConflictError";
  }
}

function isTicketNode(value: unknown): value is Pick<TicketNode, "kind" | "id"> {
  return (
    typeof value === "object" &&
    value !== null &&
    (value as { kind?: unknown }).kind === "ticket" &&
    typeof (value as { id?: unknown }).id === "string"
  );
}

function resolveTicketId(arg?: unknown): string | undefined {
  if (typeof arg === "string") {
    const trimmed = arg.trim();
    return trimmed.length > 0 ? trimmed : undefined;
  }
  if (isTicketNode(arg)) {
    return arg.id;
  }
  if (
    typeof arg === "object" &&
    arg !== null &&
    "node" in arg &&
    isTicketNode((arg as { node?: unknown }).node)
  ) {
    return (arg as { node: Pick<TicketNode, "kind" | "id"> }).node.id;
  }
  return undefined;
}

async function invokeSetServerToken(deps: CommandDeps): Promise<void> {
  if (deps.setServerToken) {
    await deps.setServerToken();
  } else if (typeof vscode.commands.executeCommand === "function") {
    await vscode.commands.executeCommand("ticketmaster.setServerToken");
  }
}

async function showCommandError(
  prefix: string,
  error: unknown,
  deps: CommandDeps,
  level: "error" | "warning" = "error",
): Promise<void> {
  const show = level === "warning"
    ? vscode.window.showWarningMessage
    : vscode.window.showErrorMessage;
  if (isAuthError(error)) {
    const action = await show(`${prefix}: ${authErrorMessage(error)}`, "Set Server Token");
    if (action === "Set Server Token") {
      await invokeSetServerToken(deps);
    }
    return;
  }
  void show(`${prefix}: ${errorMessage(error)}`);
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
  if (tickets.length === 0) {
    void vscode.window.showInformationMessage(
      submittedOnly ? "No submitted tickets are awaiting review." : "No tickets found.",
    );
    return undefined;
  }
  const picked = await vscode.window.showQuickPick(
    tickets.map((t) => ({
      label: t.id,
      description: t.state,
      detail: t.objective,
    })),
    {
      placeHolder: submittedOnly
        ? "Select a submitted ticket to review"
        : "Select a ticket",
    },
  );
  return picked?.label;
}

async function reviewTicket(deps: CommandDeps, id: string): Promise<void> {
  const { client } = deps;
  const { ticket, submission } = await client.getTicketReview(id);
  if (ticket.state !== "submitted" || !submission) {
    throw new Error("The ticket is no longer awaiting review.");
  }

  const { evidence } = submission;
  const document = await vscode.workspace.openTextDocument({
    language: "plaintext",
    content: [
      `${id} — ${ticket.objective}`,
      "",
      "Submission summary",
      submission.summary,
      "",
      "Evidence for this submission",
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

  const actor = `human:${process.env.USER ?? "unknown"}`;
  const expected_submission_seq = submission.seq;
  const command: TransitionCommand = sendBack
    ? { reject: { reason: input.trim(), actor, expected_submission_seq } }
    : { accept: { note: input.trim() || null, actor, expected_submission_seq } };
  try {
    await client.transition(id, command);
  } catch (error) {
    if (error instanceof TicketmasterApiError && error.status === 409) {
      throw new ReviewConflictError(error);
    }
    throw error;
  }
  void vscode.window.showInformationMessage(sendBack ? `Sent back ${id}` : `Accepted ${id}`);
  try {
    await refreshAll(deps);
  } catch (error) {
    void vscode.window.showWarningMessage(`Review saved for ${id}, but refresh failed: ${errorMessage(error)}`);
  }
}

export function registerCommands(
  context: vscode.ExtensionContext,
  deps: CommandDeps,
): void {
  const reviewing = new Set<string>();

  async function handleReviewTicket(ticketArg?: unknown): Promise<void> {
    let id = resolveTicketId(ticketArg);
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
      if (id && error instanceof ReviewConflictError) {
        const action = await vscode.window.showErrorMessage(
          `Could not review ${id}: ${error.message}`,
          "Reopen Review Ticket",
        );
        if (action === "Reopen Review Ticket") {
          await handleReviewTicket(id);
        }
        return;
      }
      await showCommandError(`Could not review ${id ?? "ticket"}`, error, deps);
    }
  }

  context.subscriptions.push(
    vscode.commands.registerCommand("ticketmaster.refresh", async () => {
      try {
        await refreshAll(deps);
      } catch (error) {
        await showCommandError("Ticketmaster", error, deps, "warning");
      }
    }),

    vscode.commands.registerCommand(
      "ticketmaster.openTicket",
      async (ticketArg?: unknown) => {
        let id = resolveTicketId(ticketArg);
        try {
          id ??= await pickTicketId(deps);
          if (!id) {
            return;
          }
          const ticket = await deps.client.getTicket(id);
          const doc = await vscode.workspace.openTextDocument({
            language: "json",
            content: JSON.stringify(ticket, null, 2),
          });
          await vscode.window.showTextDocument(doc, { preview: true });
        } catch (error) {
          await showCommandError(`Could not open ${id ?? "ticket"}`, error, deps);
        }
      },
    ),

    vscode.commands.registerCommand(
      "ticketmaster.reviewTicket",
      handleReviewTicket,
    ),

    vscode.commands.registerCommand(
      "ticketmaster.claimTicket",
      async (ticketArg?: unknown) => {
        let id = resolveTicketId(ticketArg);
        try {
          id ??= await pickTicketId(deps);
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
        } catch (error) {
          await showCommandError(`Could not claim ${id ?? "ticket"}`, error, deps);
        }
      },
    ),

    vscode.commands.registerCommand(
      "ticketmaster.submitWithEvidence",
      async (ticketArg?: unknown) => {
        let id = resolveTicketId(ticketArg);
        try {
          id ??= await pickTicketId(deps);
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
        } catch (error) {
          await showCommandError(`Could not submit ${id ?? "ticket"}`, error, deps);
        }
      },
    ),

    vscode.commands.registerCommand(
      "ticketmaster.recordDecision",
      async (decisionId?: string) => {
        try {
          if (typeof decisionId === "string" && decisionId) {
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
        } catch (error) {
          await showCommandError("Could not record decision", error, deps);
        }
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
          "Select some text to dispatch.",
        );
        return;
      }
      // No shell: the selection is file content, so it goes to `tm` as one argv entry.
      const cwd = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
      try {
        const output = await new Promise<string>((resolve, reject) => {
          execFile("tm", ["ticket", "dispatch", "--", selection], { cwd }, (error, stdout, stderr) =>
            error ? reject(new Error(stderr.trim() || error.message)) : resolve(stdout.trim()),
          );
        });
        void vscode.window.showInformationMessage(output);
      } catch (error) {
        await showCommandError("Could not dispatch the selection", error, deps);
        return;
      }
      try {
        await refreshAll(deps);
      } catch (error) {
        await showCommandError("Ticket dispatched, but refresh failed", error, deps, "warning");
      }
    }),
  );
}
