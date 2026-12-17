import { TicketmasterApiError, TicketmasterClient } from "@ticketmaster/client";
import * as vscode from "vscode";
import { DecisionCodeLensProvider } from "./codelens/decisionCodeLensProvider";
import { registerCommands } from "./commands/commands";
import { LeaseDecorationProvider } from "./leases/leaseDecorationProvider";
import { configuredServerDestination, serverCredentials } from "./serverCredentials";
import { TicketTreeProvider } from "./tree/ticketTreeProvider";

export function activate(context: vscode.ExtensionContext): void {
  let baseUrl: string;
  try {
    baseUrl = configuredServerDestination();
  } catch (error) {
    void vscode.window.showErrorMessage(`Ticketmaster: ${String(error)} Fix the setting and reload the window.`);
    return;
  }
  const workspaceRoot = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;

  const credentials = serverCredentials(context, baseUrl);
  const client = new TicketmasterClient({ baseUrl, fetch: credentials.authenticatedFetch });

  const treeProvider = new TicketTreeProvider(client);
  const treeView = vscode.window.createTreeView("ticketmaster.milestonesView", {
    treeDataProvider: treeProvider,
  });

  const leaseDecorationProvider = new LeaseDecorationProvider(
    client,
    workspaceRoot,
  );

  const codeLensProvider = new DecisionCodeLensProvider(client, workspaceRoot);
  const codeLensRegistration = vscode.languages.registerCodeLensProvider(
    { scheme: "file" },
    codeLensProvider,
  );

  registerCommands(context, {
    client,
    treeProvider,
    leaseDecorationProvider,
    codeLensProvider,
  });

  async function refreshTree(): Promise<void> {
    try {
      await treeProvider.refresh();
    } catch (error) {
      const detail = error instanceof TicketmasterApiError && error.status === 401
        ? "Server authentication failed. Run Ticketmaster: Set Server Token to replace the saved token."
        : String(error);
      void vscode.window.showWarningMessage(`Ticketmaster: ${detail}`);
    }
  }

  context.subscriptions.push(
    treeView,
    leaseDecorationProvider,
    codeLensRegistration,
    vscode.commands.registerCommand("ticketmaster.setServerToken", async () => {
      try {
        if (await credentials.promptForToken()) {
          await refreshTree();
          void leaseDecorationProvider.refresh().catch(() => undefined);
          void codeLensProvider.refresh().catch(() => undefined);
        }
      } catch (error) {
        void vscode.window.showErrorMessage(`Ticketmaster: ${String(error)}`);
      }
    }),
  );

  void refreshTree();
  void leaseDecorationProvider.refresh().catch(() => undefined);
  void codeLensProvider.refresh().catch(() => undefined);
}

export function deactivate(): void {
  // Providers are disposed via context.subscriptions; nothing else to tear down.
}
