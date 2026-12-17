import { TicketmasterApiError } from "@ticketmaster/client";
import * as vscode from "vscode";

const defaultServerUrl = "http://127.0.0.1:4180";

export class MissingServerTokenError extends Error {
  constructor() {
    super("Run Ticketmaster: Set Server Token to connect to this server.");
    this.name = "MissingServerTokenError";
  }
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function isAuthError(error: unknown): boolean {
  return (
    error instanceof MissingServerTokenError ||
    (error instanceof TicketmasterApiError && error.status === 401)
  );
}

export function authErrorMessage(error: unknown): string {
  if (error instanceof TicketmasterApiError && error.status === 401) {
    return "Server authentication failed. Run Ticketmaster: Set Server Token to replace the saved token.";
  }
  return errorMessage(error);
}

export function configuredServerDestination(): string {
  const value = vscode.workspace.getConfiguration("ticketmaster").get("serverUrl", defaultServerUrl);
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    throw new Error("Set ticketmaster.serverUrl to a valid server URL.");
  }
  const loopback = ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  if (
    url.username || url.password || url.href.includes("?") || url.href.includes("#") ||
    (url.protocol !== "https:" && !(url.protocol === "http:" && loopback))
  ) {
    throw new Error("Set ticketmaster.serverUrl to an HTTPS or loopback HTTP URL without embedded credentials, query, or fragment.");
  }
  return url.origin + url.pathname.replace(/\/+$/, "");
}

export function serverCredentials(context: vscode.ExtensionContext, destination: string) {
  const key = `ticketmaster.serverToken:${destination}`;
  const base = new URL(destination);
  const prefix = base.pathname.replace(/\/+$/, "");

  function requireCurrentDestination(): void {
    if (configuredServerDestination() !== destination) {
      throw new Error("Ticketmaster server URL changed. Run Developer: Reload Window to connect to the new server.");
    }
  }

  const authenticatedFetch: typeof fetch = async (input, init) => {
    requireCurrentDestination();
    const request = new URL(input instanceof Request ? input.url : input);
    if (request.origin !== base.origin || !request.pathname.startsWith(prefix + "/")) {
      throw new Error("Ticketmaster request is outside the configured server destination.");
    }
    const token = await context.secrets.get(key);
    requireCurrentDestination();
    if (!token) {
      throw new MissingServerTokenError();
    }
    const headers = new Headers(init?.headers ?? (input instanceof Request ? input.headers : undefined));
    headers.set("Authorization", `Bearer ${token}`);
    return fetch(input, { ...init, headers, redirect: "error" });
  };

  return {
    authenticatedFetch,
    async promptForToken(): Promise<boolean> {
      requireCurrentDestination();
      const token = await vscode.window.showInputBox({
        title: `Ticketmaster server token for ${destination}`,
        prompt: "Enter the bearer token issued by this server.",
        password: true,
        validateInput: (value) => /^\S+$/.test(value.trim()) ? undefined : "Enter a bearer token without whitespace.",
      });
      if (token === undefined || !/^\S+$/.test(token.trim())) return false;
      requireCurrentDestination();
      await context.secrets.store(key, token.trim());
      return true;
    },
  };
}
