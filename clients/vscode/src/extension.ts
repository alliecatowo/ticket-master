import { TicketmasterClient } from "@ticketmaster/client";
import * as vscode from "vscode";
import { DecisionCodeLensProvider } from "./codelens/decisionCodeLensProvider";
import { registerCommands } from "./commands/commands";
import { LeaseDecorationProvider } from "./leases/leaseDecorationProvider";
import {
  authErrorMessage,
  configuredServerDestination,
  errorMessage,
  isAuthError,
  serverCredentials,
} from "./serverCredentials";
import { TicketTreeProvider } from "./tree/ticketTreeProvider";

export function activate(context: vscode.ExtensionContext): void {
  let baseUrl: string;
  try {
    baseUrl = configuredServerDestination();
  } catch (error) {
    void vscode.window.showErrorMessage(`Ticketmaster: ${errorMessage(error)} Fix the setting and reload the window.`);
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

  async function refreshTree(): Promise<void> {
    try {
      await treeProvider.refresh();
    } catch (error) {
      if (isAuthError(error)) {
        void Promise.resolve(
          vscode.window.showWarningMessage(
            `Ticketmaster: ${authErrorMessage(error)}`,
            "Set Server Token",
          ),
        ).then((action) => {
          if (action === "Set Server Token") {
            void runSetServerToken();
          }
        });
      } else {
        void vscode.window.showWarningMessage(`Ticketmaster: ${errorMessage(error)}`);
      }
    }
  }

  async function runSetServerToken(): Promise<void> {
    try {
      if (await credentials.promptForToken()) {
        await refreshTree();
        void leaseDecorationProvider.refresh().catch(() => undefined);
        void codeLensProvider.refresh().catch(() => undefined);
      }
    } catch (error) {
      void vscode.window.showErrorMessage(`Ticketmaster: ${errorMessage(error)}`);
    }
  }

  registerCommands(context, {
    client,
    treeProvider,
    leaseDecorationProvider,
    codeLensProvider,
    setServerToken: runSetServerToken,
  });

  context.subscriptions.push(
    treeView,
    leaseDecorationProvider,
    codeLensRegistration,
    vscode.commands.registerCommand("ticketmaster.setServerToken", runSetServerToken),
  );

  void refreshTree();
  void leaseDecorationProvider.refresh().catch(() => undefined);
  void codeLensProvider.refresh().catch(() => undefined);
}

export function deactivate(): void {
  // Providers are disposed via context.subscriptions; nothing else to tear down.
}
