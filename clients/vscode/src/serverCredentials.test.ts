import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type * as vscode from "vscode";
import { configuredServerDestination, serverCredentials } from "./serverCredentials";

const mocks = vi.hoisted(() => ({
  getSetting: vi.fn(),
  showInputBox: vi.fn(),
}));

vi.mock("vscode", () => ({
  workspace: { getConfiguration: () => ({ get: mocks.getSetting }) },
  window: { showInputBox: mocks.showInputBox },
}));

describe("server credentials", () => {
  const secrets = { get: vi.fn(), store: vi.fn() };
  const fetch = vi.fn();
  const context = { secrets } as unknown as vscode.ExtensionContext;

  beforeEach(() => {
    vi.resetAllMocks();
    mocks.getSetting.mockReturnValue("https://EXAMPLE.invalid:443/");
    vi.stubGlobal("fetch", fetch);
  });

  afterEach(() => vi.unstubAllGlobals());

  it("loads credentials by normalized origin and refuses redirects", async () => {
    const origin = configuredServerDestination();
    expect(origin).toBe("https://example.invalid");
    secrets.get.mockResolvedValue("synthetic-token");
    await serverCredentials(context, origin).authenticatedFetch(new URL(origin + "/state"));
    expect(secrets.get).toHaveBeenCalledWith("ticketmaster.serverToken:https://example.invalid");
    const request = fetch.mock.calls[0][1];
    expect(request.headers.get("Authorization")).toBe("Bearer synthetic-token");
    expect(request.redirect).toBe("error");
  });

  it("keeps a reverse-proxy token inside its normalized origin and path", async () => {
    mocks.getSetting.mockReturnValue("https://EXAMPLE.invalid:443/team/ticketmaster/");
    const destination = configuredServerDestination();
    expect(destination).toBe("https://example.invalid/team/ticketmaster");
    const credentials = serverCredentials(context, destination);
    secrets.get.mockResolvedValue("synthetic-prefix-token");
    await credentials.authenticatedFetch(destination + "/tickets");
    expect(secrets.get).toHaveBeenCalledWith("ticketmaster.serverToken:" + destination);
    await expect(credentials.authenticatedFetch("https://other.invalid/team/ticketmaster/tickets"))
      .rejects.toThrow("outside the configured server destination");
    await expect(credentials.authenticatedFetch("https://example.invalid/team/ticketmaster-other/tickets"))
      .rejects.toThrow("outside the configured server destination");
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("gives a recovery command and sends no request without credentials", async () => {
    const origin = configuredServerDestination();
    await expect(serverCredentials(context, origin).authenticatedFetch(origin)).rejects.toThrow("Set Server Token");
    expect(fetch).not.toHaveBeenCalled();
  });

  it("masks credential input and makes cancellation inert", async () => {
    const change = serverCredentials(context, configuredServerDestination());
    expect(await change.promptForToken()).toBe(false);
    expect(mocks.showInputBox).toHaveBeenCalledWith(expect.objectContaining({ password: true }));
    expect(secrets.store).not.toHaveBeenCalled();
    mocks.showInputBox.mockResolvedValue(" synthetic-token ");
    expect(await change.promptForToken()).toBe(true);
    expect(secrets.store).toHaveBeenCalledWith("ticketmaster.serverToken:https://example.invalid", "synthetic-token");
  });

  it("rejects a destination change during credential lookup or entry", async () => {
    const origin = configuredServerDestination();
    const old = serverCredentials(context, origin);
    secrets.get.mockImplementation(async () => {
      mocks.getSetting.mockReturnValue("https://other.invalid");
      return "old-token";
    });
    await expect(old.authenticatedFetch(origin)).rejects.toThrow("Reload Window");
    expect(fetch).not.toHaveBeenCalled();
    mocks.getSetting.mockReturnValue(origin);
    mocks.showInputBox.mockImplementation(async () => {
      mocks.getSetting.mockReturnValue("https://other.invalid");
      return "old-token";
    });
    await expect(old.promptForToken()).rejects.toThrow("Reload Window");
    expect(secrets.store).not.toHaveBeenCalled();
  });
});
