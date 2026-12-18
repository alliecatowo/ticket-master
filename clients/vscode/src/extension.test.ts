import { readFileSync } from "node:fs";
import http from "node:http";
import type { AddressInfo } from "node:net";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type * as vscode from "vscode";

interface ShownDocument {
  language?: string;
  content: string;
}

interface InputBoxOptionsLike {
  title?: string;
  prompt?: string;
  password?: boolean;
  validateInput?: (value: string) => string | undefined;
}

interface HostState {
  configuredUrl: string;
  callbacks: Map<string, (...args: unknown[]) => unknown>;
  treeProvider: vscode.TreeDataProvider<unknown> | undefined;
  shown: {
    errors: string[];
    errorActions: string[][];
    warnings: string[];
    warningActions: string[][];
    infos: string[];
    documents: ShownDocument[];
  };
  inputPrompts: InputBoxOptionsLike[];
  refreshes: number;
  onQuickPick: (items: unknown, options?: unknown) => Promise<unknown>;
  onInputBox: (options?: InputBoxOptionsLike) => Promise<string | undefined>;
  onErrorMessage: (message: string, items: string[]) => Promise<string | undefined>;
  onWarningMessage: (message: string, items: string[]) => Promise<string | undefined>;
}

const host = vi.hoisted((): HostState => ({
  configuredUrl: "http://127.0.0.1:4180",
  callbacks: new Map(),
  treeProvider: undefined,
  shown: { errors: [], errorActions: [], warnings: [], warningActions: [], infos: [], documents: [] },
  inputPrompts: [],
  refreshes: 0,
  onQuickPick: async () => undefined,
  onInputBox: async () => undefined,
  onErrorMessage: async () => undefined,
  onWarningMessage: async () => undefined,
}));

function resetHost(configuredUrl: string): void {
  host.configuredUrl = configuredUrl;
  host.callbacks.clear();
  host.treeProvider = undefined;
  host.shown.errors = [];
  host.shown.errorActions = [];
  host.shown.warnings = [];
  host.shown.warningActions = [];
  host.shown.infos = [];
  host.shown.documents = [];
  host.inputPrompts = [];
  host.refreshes = 0;
  host.onQuickPick = async () => undefined;
  host.onInputBox = async () => undefined;
  host.onErrorMessage = async () => undefined;
  host.onWarningMessage = async () => undefined;
}

const disposable = () => ({ dispose() {} });

// Minimal in-memory `vscode` + `SecretStorage` stub so `activate(context)` runs
// in plain Node against a real loopback HTTP server. Native Electron VS Code
// host and OS keychain acceptance remain separate.
vi.mock("vscode", () => ({
  commands: {
    registerCommand(id: string, callback: (...args: unknown[]) => unknown) {
      host.callbacks.set(id, callback);
      return disposable();
    },
  },
  workspace: {
    workspaceFolders: undefined,
    asRelativePath: (uri: unknown) => String(uri),
    getConfiguration: () => ({
      get: (_key: string, defaultValue?: string) => host.configuredUrl ?? defaultValue,
    }),
    openTextDocument: async (doc: ShownDocument) => doc,
  },
  window: {
    activeTextEditor: undefined,
    terminals: [],
    createTerminal: vi.fn(),
    createTreeView: (_viewId: string, options?: { treeDataProvider?: vscode.TreeDataProvider<unknown> }) => {
      host.treeProvider = options?.treeDataProvider;
      return disposable();
    },
    createTextEditorDecorationType: disposable,
    onDidChangeActiveTextEditor: disposable,
    showTextDocument: async (doc: ShownDocument) => {
      host.shown.documents.push(doc);
      return doc;
    },
    showQuickPick: async (items: unknown, options?: unknown) => host.onQuickPick(items, options),
    showInputBox: async (options?: InputBoxOptionsLike) => {
      if (options) {
        host.inputPrompts.push(options);
      }
      return host.onInputBox(options);
    },
    showErrorMessage: async (message: string, ...items: string[]) => {
      host.shown.errors.push(message);
      host.shown.errorActions.push(items);
      return host.onErrorMessage(message, items);
    },
    showWarningMessage: async (message: string, ...items: string[]) => {
      host.shown.warnings.push(message);
      host.shown.warningActions.push(items);
      return host.onWarningMessage(message, items);
    },
    showInformationMessage: (message: string) => {
      host.shown.infos.push(message);
    },
  },
  languages: {
    registerCodeLensProvider: disposable,
  },
  EventEmitter: class {
    event = () => disposable();
    fire() {
      host.refreshes += 1;
    }
  },
  TreeItem: class {
    constructor(
      public readonly label: string,
      public readonly collapsibleState?: number,
    ) {}
  },
  ThemeIcon: class {
    constructor(public readonly id: string) {}
  },
  TreeItemCollapsibleState: { None: 0, Collapsed: 1, Expanded: 2 },
  ThemeColor: class {
    constructor(public readonly id: string) {}
  },
  OverviewRulerLane: { Left: 1 },
  Range: class {
    constructor(
      public readonly startLine: number,
      public readonly startCharacter: number,
      public readonly endLine: number,
      public readonly endCharacter: number,
    ) {}
  },
  CodeLens: class {
    constructor(
      public readonly range: unknown,
      public readonly command?: unknown,
    ) {}
  },
}));

const { activate } = await import("./extension");

const manifest = JSON.parse(
  readFileSync(new URL("../package.json", import.meta.url), "utf8"),
) as { contributes: { commands: Array<{ command: string }> } };

interface RecordedRequest {
  method: string;
  pathname: string;
  authorization: string | undefined;
  body: unknown;
  status: number;
}

interface StoredEvidence {
  ticket: string;
  kind: string;
  artifact: string;
  produced_by: string;
  ts: string;
  summary: string;
}

interface StoredTicketEntry {
  ticket: Record<string, unknown>;
  submission: { seq: number; summary: string; evidence: StoredEvidence[] } | null;
  extraEvidence: StoredEvidence[];
}

interface TestLoopbackServer {
  origin: string;
  baseUrl: string;
  requests: RecordedRequest[];
  outOfPrefixRequests: RecordedRequest[];
  tickets: Map<string, StoredTicketEntry>;
  resubmit(ticketId: string, summary: string): number;
  close(): Promise<void>;
}

function makeTicketRecord(id: string, objective: string): Record<string, unknown> {
  return {
    id,
    kind: "work",
    objective,
    state: "submitted",
    parent: null,
    children: [],
    dependencies: [],
    milestone: null,
    authority: null,
    resources: [],
    executor: { role: "coder_fast", human_required: false, min_capability: "any" },
    context_refs: [],
    success: [],
    verification: "none",
    budget: null,
    retry: { max_attempts: 3, base_delay_seconds: 1, backoff_multiplier: 2, max_delay_seconds: 60 },
    cycle: null,
    attempts: 1,
    failures: [],
    priority: 0,
    created: "2026-12-16T00:00:00Z",
    updated: "2026-12-16T00:00:00Z",
  };
}

function makeEvidence(ticket: string, artifact: string, kind: string, summary: string): StoredEvidence {
  return {
    ticket,
    kind,
    artifact,
    produced_by: "human:operator",
    ts: "2026-12-16T00:00:00Z",
    summary,
  };
}

async function readJsonBody(req: http.IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) {
    chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
  }
  const text = Buffer.concat(chunks).toString("utf8");
  return text.length > 0 ? JSON.parse(text) : undefined;
}

async function startLoopbackServer(prefix: string, validToken: string): Promise<TestLoopbackServer> {
  const requests: RecordedRequest[] = [];
  const outOfPrefixRequests: RecordedRequest[] = [];
  let nextSeq = 20;

  const tickets = new Map<string, StoredTicketEntry>([
    [
      "T-1",
      {
        ticket: makeTicketRecord("T-1", "Accept current submission"),
        submission: {
          seq: 11,
          summary: "Implemented feature and ran checks",
          evidence: [makeEvidence("T-1", "A-1", "test_run", "Submitted test log")],
        },
        extraEvidence: [makeEvidence("T-1", "A-99", "review", "submission evidence")],
      },
    ],
    [
      "T-2",
      {
        ticket: makeTicketRecord("T-2", "Send back incomplete submission"),
        submission: {
          seq: 12,
          summary: "Initial attempt missing edge cases",
          evidence: [makeEvidence("T-2", "A-2", "test_run", "Partial check output")],
        },
        extraEvidence: [],
      },
    ],
    [
      "T-3",
      {
        ticket: makeTicketRecord("T-3", "Stale accept target"),
        submission: {
          seq: 13,
          summary: "Original candidate for Accept",
          evidence: [makeEvidence("T-3", "A-3", "test_run", "Original accept evidence")],
        },
        extraEvidence: [],
      },
    ],
    [
      "T-4",
      {
        ticket: makeTicketRecord("T-4", "Stale send-back target"),
        submission: {
          seq: 14,
          summary: "Original candidate for Send Back",
          evidence: [makeEvidence("T-4", "A-4", "test_run", "Original send-back evidence")],
        },
        extraEvidence: [],
      },
    ],
    [
      "T-5",
      {
        ticket: { ...makeTicketRecord("T-5", "Ready work ticket"), state: "ready" },
        submission: null,
        extraEvidence: [],
      },
    ],
    [
      "T-6",
      {
        ticket: makeTicketRecord("T-6", "Legacy empty-evidence submission"),
        submission: {
          seq: 15,
          summary: "Historical submission without explicit evidence",
          evidence: [],
        },
        extraEvidence: [makeEvidence("T-6", "A-106", "review", "submission evidence")],
      },
    ],
  ]);

  const httpServer = http.createServer(async (req, res) => {
    const method = req.method ?? "GET";
    const parsedUrl = new URL(req.url ?? "/", "http://127.0.0.1");
    const pathname = parsedUrl.pathname;
    const authorization = req.headers.authorization;
    const body = await readJsonBody(req);

    const respond = (status: number, payload: unknown, outOfPrefix = false) => {
      const record: RecordedRequest = { method, pathname, authorization, body, status };
      requests.push(record);
      if (outOfPrefix) {
        outOfPrefixRequests.push(record);
      }
      res.writeHead(status, { "Content-Type": "application/json" });
      res.end(JSON.stringify(payload));
    };

    if (prefix && !pathname.startsWith(`${prefix}/`)) {
      respond(404, { error: "not_found", message: "route requires configured reverse-proxy prefix" }, true);
      return;
    }

    const apiPath = prefix ? pathname.slice(prefix.length) : pathname;

    if (authorization !== `Bearer ${validToken}`) {
      respond(401, { error: "unauthorized", message: "invalid bearer token" });
      return;
    }

    if (method === "GET" && apiPath === "/state") {
      const allEvidence: StoredEvidence[] = [];
      for (const entry of tickets.values()) {
        if (entry.submission) {
          allEvidence.push(...entry.submission.evidence);
        }
        allEvidence.push(...entry.extraEvidence);
      }
      respond(200, {
        head: nextSeq,
        tickets: [...tickets.values()].map((entry) => entry.ticket),
        leases: [],
        decisions: [],
        milestones: [],
        artifacts: [],
        evidence: allEvidence,
        budgets: [],
      });
      return;
    }

    if (method === "GET" && apiPath === "/tickets") {
      respond(200, [...tickets.values()].map((entry) => entry.ticket));
      return;
    }

    const reviewMatch = /^\/tickets\/([^/]+)\/review$/.exec(apiPath);
    if (method === "GET" && reviewMatch) {
      const entry = tickets.get(decodeURIComponent(reviewMatch[1]));
      if (!entry) {
        respond(404, { error: "not_found", message: "ticket not found" });
        return;
      }
      respond(200, { ticket: entry.ticket, submission: entry.submission });
      return;
    }

    const ticketMatch = /^\/tickets\/([^/]+)$/.exec(apiPath);
    if (method === "GET" && ticketMatch) {
      const entry = tickets.get(decodeURIComponent(ticketMatch[1]));
      if (!entry) {
        respond(404, { error: "not_found", message: "ticket not found" });
        return;
      }
      respond(200, entry.ticket);
      return;
    }

    const transitionMatch = /^\/tickets\/([^/]+)\/transition$/.exec(apiPath);
    if (method === "POST" && transitionMatch) {
      const entry = tickets.get(decodeURIComponent(transitionMatch[1]));
      if (!entry) {
        respond(404, { error: "not_found", message: "ticket not found" });
        return;
      }
      const cmd = body as {
        accept?: { note?: string | null; actor: string; expected_submission_seq?: number };
        reject?: { reason: string; actor: string; expected_submission_seq?: number };
      };
      if (cmd.accept) {
        if (
          entry.ticket.state !== "submitted" ||
          !entry.submission ||
          (cmd.accept.expected_submission_seq !== undefined &&
            cmd.accept.expected_submission_seq !== entry.submission.seq)
        ) {
          respond(409, { error: "conflict", message: "submission changed" });
          return;
        }
        entry.ticket.state = "closed";
        respond(200, { events: [] });
        return;
      }
      if (cmd.reject) {
        if (
          entry.ticket.state !== "submitted" ||
          !entry.submission ||
          (cmd.reject.expected_submission_seq !== undefined &&
            cmd.reject.expected_submission_seq !== entry.submission.seq)
        ) {
          respond(409, { error: "conflict", message: "submission changed" });
          return;
        }
        entry.ticket.state = "ready";
        entry.submission = null;
        respond(200, { events: [] });
        return;
      }
      respond(400, { error: "bad_request", message: "unsupported transition" });
      return;
    }

    respond(404, { error: "not_found", message: `unknown route ${method} ${apiPath}` });
  });

  await new Promise<void>((resolve, reject) => {
    httpServer.once("error", reject);
    httpServer.listen(0, "127.0.0.1", () => resolve());
  });

  const { port } = httpServer.address() as AddressInfo;
  const origin = `http://127.0.0.1:${port}`;
  const baseUrl = `${origin}${prefix}`;

  return {
    origin,
    baseUrl,
    requests,
    outOfPrefixRequests,
    tickets,
    resubmit(ticketId: string, summary: string) {
      const entry = tickets.get(ticketId);
      if (!entry) {
        throw new Error(`Unknown ticket ${ticketId}`);
      }
      nextSeq += 1;
      entry.ticket.state = "submitted";
      entry.submission = {
        seq: nextSeq,
        summary,
        evidence: [makeEvidence(ticketId, `A-${nextSeq}`, "test_run", `Replacement evidence ${nextSeq}`)],
      };
      return nextSeq;
    },
    async close() {
      httpServer.closeAllConnections?.();
      await new Promise<void>((resolve, reject) => {
        httpServer.close((err) => (err ? reject(err) : resolve()));
      });
    },
  };
}

async function waitFor(predicate: () => boolean, description: string, timeoutMs = 3000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error(`Timed out waiting for: ${description}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

function makeContext(secrets: Map<string, string>): vscode.ExtensionContext {
  return {
    subscriptions: [],
    secrets: {
      get: async (key: string) => secrets.get(key),
      store: async (key: string, value: string) => {
        secrets.set(key, value);
      },
      delete: async (key: string) => {
        secrets.delete(key);
      },
    },
  } as unknown as vscode.ExtensionContext;
}

describe.each(["", "/proxy/ticketmaster"])("extension activation (prefix %j)", (prefix) => {
  const validToken = "tm-synthetic-activation-token-0123456789abcdef";
  const wrongToken = "tm-synthetic-wrong-token-fedcba9876543210";
  let server: TestLoopbackServer;
  let secrets: Map<string, string>;
  let context: vscode.ExtensionContext;
  let inFlightFetches = 0;
  let fetchSpy: ReturnType<typeof vi.spyOn>;

  beforeEach(async () => {
    server = await startLoopbackServer(prefix, validToken);
    resetHost(`${server.baseUrl}/`);
    secrets = new Map();
    context = makeContext(secrets);
    inFlightFetches = 0;
    const realFetch = globalThis.fetch;
    fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      inFlightFetches += 1;
      try {
        return await realFetch(input, init);
      } finally {
        inFlightFetches -= 1;
      }
    });
  });

  afterEach(async () => {
    for (const sub of context.subscriptions) {
      sub.dispose();
    }
    fetchSpy.mockRestore();
    await server.close();
  });

  function runCommand(name: string, ...args: unknown[]): Promise<unknown> {
    const callback = host.callbacks.get(`ticketmaster.${name}`);
    if (!callback) {
      throw new Error(`Command ticketmaster.${name} was not registered`);
    }
    return Promise.resolve(callback(...args));
  }

  function assertNoTokenLeakage(): void {
    const serialized = JSON.stringify(host.shown);
    expect(serialized).not.toContain(validToken);
    expect(serialized).not.toContain(wrongToken);
  }

  it("matches manifest commands, sends 0 HTTP requests without a token, and keeps masked cancel inert", async () => {
    activate(context);
    await waitFor(
      () => inFlightFetches === 0 && host.shown.warnings.some((msg) => msg.includes("Set Server Token")),
      "missing-token warning",
    );

    expect([...host.callbacks.keys()].sort()).toEqual(
      manifest.contributes.commands.map((item) => item.command).sort(),
    );
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(server.requests).toHaveLength(0);

    host.onInputBox = async () => undefined;
    await runCommand("setServerToken");

    expect(host.inputPrompts.at(-1)?.password).toBe(true);
    expect(secrets.size).toBe(0);
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(server.requests).toHaveLength(0);
    assertNoTokenLeakage();
  });

  it("recovers from 401 via Set Server Token to 200 /state and preserves saved token on cancel", async () => {
    activate(context);
    await waitFor(
      () => inFlightFetches === 0 && host.shown.warnings.some((msg) => msg.includes("Set Server Token")),
      "initial missing-token warning",
    );

    host.onInputBox = async () => wrongToken;
    await runCommand("setServerToken");
    await waitFor(
      () =>
        inFlightFetches === 0 &&
        server.requests.length >= 3 &&
        host.shown.warnings.some((msg) => msg.includes("Server authentication failed")),
      "three 401 /state requests and auth-failed warning",
    );

    expect(host.shown.warnings.some((msg) => msg.includes("Server authentication failed"))).toBe(true);
    expect(server.requests.some((req) => req.status === 401 && req.pathname === `${prefix}/state`)).toBe(true);

    const countBeforeRecovery = server.requests.length;
    const refreshesBeforeRecovery = host.refreshes;
    host.onInputBox = async () => validToken;
    await runCommand("setServerToken");
    await waitFor(
      () =>
        inFlightFetches === 0 &&
        server.requests.length >= countBeforeRecovery + 3 &&
        host.refreshes >= refreshesBeforeRecovery + 2,
      "three 200 /state requests after token recovery",
    );

    expect([...secrets.keys()]).toEqual([`ticketmaster.serverToken:${server.baseUrl}`]);
    expect(secrets.get(`ticketmaster.serverToken:${server.baseUrl}`)).toBe(validToken);
    expect(
      server.requests.some(
        (req) =>
          req.status === 200 &&
          req.pathname === `${prefix}/state` &&
          req.authorization === `Bearer ${validToken}`,
      ),
    ).toBe(true);

    host.onInputBox = async () => undefined;
    await runCommand("setServerToken");
    expect(host.inputPrompts.at(-1)?.password).toBe(true);
    expect(secrets.get(`ticketmaster.serverToken:${server.baseUrl}`)).toBe(validToken);

    expect(server.outOfPrefixRequests).toHaveLength(0);
    assertNoTokenLeakage();
  });

  it("isolates origin and same-origin sibling-prefix changes behind a Reload Window error", async () => {
    secrets.set(`ticketmaster.serverToken:${server.baseUrl}`, validToken);
    const changedUrls = [
      "http://127.0.0.1:1",
      ...(prefix ? [`${server.baseUrl}-sibling`, server.origin] : []),
    ];

    for (const changedUrl of changedUrls) {
      const beforeActivate = server.requests.length;
      const refreshesBeforeActivate = host.refreshes;
      host.configuredUrl = server.baseUrl;
      activate(context);
      await waitFor(
        () =>
          inFlightFetches === 0 &&
          server.requests.length >= beforeActivate + 3 &&
          host.refreshes >= refreshesBeforeActivate + 2,
        "authenticated activation refreshes",
      );

      host.configuredUrl = changedUrl;
      const boundaryFetchCount = fetchSpy.mock.calls.length;
      const boundaryRequestCount = server.requests.length;

      await runCommand("reviewTicket", "T-1");

      expect(fetchSpy.mock.calls).toHaveLength(boundaryFetchCount);
      expect(server.requests).toHaveLength(boundaryRequestCount);
      expect(host.shown.errors.at(-1)).toMatch(/Reload Window/);

      const warningsBefore = host.shown.warnings.length;
      activate(context);
      await waitFor(
        () => inFlightFetches === 0 && host.shown.warnings.length > warningsBefore,
        "missing token warning for changed destination",
      );

      expect(fetchSpy.mock.calls).toHaveLength(boundaryFetchCount);
      expect(server.requests).toHaveLength(boundaryRequestCount);
      expect(secrets.size).toBe(1);
    }

    expect(server.outOfPrefixRequests).toHaveLength(0);
    assertNoTokenLeakage();
  });

  it("handles Accept, Send Back, and 409 conflicts without replay or token leakage", async () => {
    secrets.set(`ticketmaster.serverToken:${server.baseUrl}`, validToken);
    host.configuredUrl = server.baseUrl;
    activate(context);
    await waitFor(
      () => inFlightFetches === 0 && server.requests.length >= 3 && host.refreshes >= 2,
      "initial authenticated /state requests",
    );

    // Blank Send Back refuses locally and leaves ticket submitted.
    host.onQuickPick = async () => "Send Back";
    host.onInputBox = async () => "   ";
    await runCommand("reviewTicket", "T-2");
    expect(server.tickets.get("T-2")?.ticket.state).toBe("submitted");
    expect(
      server.requests.filter((req) => req.pathname === `${prefix}/tickets/T-2/transition`),
    ).toHaveLength(0);

    // Non-blank Send Back transitions ticket to ready with expected_submission_seq.
    host.onQuickPick = async () => "Send Back";
    host.onInputBox = async () => "  Add edge-case coverage  ";
    await runCommand("reviewTicket", "T-2");
    expect(server.tickets.get("T-2")?.ticket.state).toBe("ready");
    expect(host.shown.infos.at(-1)).toBe("Sent back T-2");
    const rejectReq = server.requests.find((req) => req.pathname === `${prefix}/tickets/T-2/transition`);
    expect(rejectReq?.status).toBe(200);
    expect(rejectReq?.body).toEqual({
      reject: {
        reason: "Add edge-case coverage",
        actor: expect.stringMatching(/^human:/),
        expected_submission_seq: 12,
      },
    });

    // Accept renders current submission summary/evidence only and closes ticket.
    host.onQuickPick = async () => "Accept";
    host.onInputBox = async () => "";
    await runCommand("reviewTicket", "T-1");
    expect(server.tickets.get("T-1")?.ticket.state).toBe("closed");
    expect(host.shown.infos.at(-1)).toBe("Accepted T-1");
    const acceptPreview = host.shown.documents.at(-1)?.content ?? "";
    expect(acceptPreview).toContain("Implemented feature and ran checks");
    expect(acceptPreview).toContain("A-1 (test_run) — Submitted test log");
    expect(acceptPreview).not.toContain("A-99");
    const acceptReq = server.requests.find((req) => req.pathname === `${prefix}/tickets/T-1/transition`);
    expect(acceptReq?.status).toBe(200);
    expect(acceptReq?.body).toEqual({
      accept: {
        note: null,
        actor: expect.stringMatching(/^human:/),
        expected_submission_seq: 11,
      },
    });

    // Competing resubmission before decision yields 409 without replay or refresh.
    const conflictCases: Array<[string, "Accept" | "Send Back", string, string]> = [
      ["T-3", "Accept", "", "Original candidate for Accept"],
      ["T-4", "Send Back", "Please revise", "Original candidate for Send Back"],
    ];

    for (const [ticketId, action, inputValue, originalSummary] of conflictCases) {
      await waitFor(() => inFlightFetches === 0, "quiescent before conflict case");
      const errorsBefore = host.shown.errors.length;
      const infosBefore = host.shown.infos.length;
      const refreshesBefore = host.refreshes;
      const reviewCallsBefore = server.requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${ticketId}/review`,
      ).length;
      const transitionCallsBefore = server.requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${ticketId}/transition`,
      ).length;
      let replacementSeq = 0;

      host.onQuickPick = async () => action;
      host.onInputBox = async () => {
        expect(host.shown.documents.at(-1)?.content).toContain(originalSummary);
        replacementSeq = server.resubmit(ticketId, `Replacement candidate for ${action}`);
        return inputValue;
      };

      await runCommand("reviewTicket", ticketId);
      await waitFor(() => inFlightFetches === 0, "quiescent after conflict case");

      const reviewCalls = server.requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${ticketId}/review`,
      );
      const transitionCalls = server.requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${ticketId}/transition`,
      );

      expect(reviewCalls).toHaveLength(reviewCallsBefore + 1);
      expect(transitionCalls).toHaveLength(transitionCallsBefore + 1);
      expect(transitionCalls.at(-1)?.status).toBe(409);
      expect(host.shown.errors).toHaveLength(errorsBefore + 1);
      expect(host.shown.errors.at(-1)).toMatch(/Reopen Review Ticket/);
      expect(host.shown.infos).toHaveLength(infosBefore);
      expect(host.refreshes).toBe(refreshesBefore);
      expect(server.tickets.get(ticketId)?.ticket.state).toBe("submitted");
      expect(server.tickets.get(ticketId)?.submission?.seq).toBe(replacementSeq);
    }

    expect(server.outOfPrefixRequests).toHaveLength(0);
    assertNoTokenLeakage();
  });

  it("recovers via Set Server Token action buttons on missing-token warning and 401 review failure", async () => {
    host.onWarningMessage = async (_message, items) => {
      expect(items).toContain("Set Server Token");
      return "Set Server Token";
    };
    host.onInputBox = async () => validToken;

    activate(context);
    await waitFor(
      () =>
        inFlightFetches === 0 &&
        server.requests.some((req) => req.status === 200 && req.pathname === `${prefix}/state`) &&
        host.refreshes >= 2,
      "recovery from missing-token warning button",
    );

    expect(host.inputPrompts.at(-1)?.password).toBe(true);
    expect(secrets.get(`ticketmaster.serverToken:${server.baseUrl}`)).toBe(validToken);

    // Replace stored token with an expired/wrong token and hit 401 in reviewTicket.
    secrets.set(`ticketmaster.serverToken:${server.baseUrl}`, wrongToken);
    host.onWarningMessage = async () => undefined;
    host.onErrorMessage = async (message, items) => {
      expect(message).toContain("Server authentication failed");
      expect(items).toContain("Set Server Token");
      return "Set Server Token";
    };
    host.onInputBox = async () => validToken;

    const transitionsBefore = server.requests.filter((req) => req.pathname.endsWith("/transition")).length;
    await runCommand("reviewTicket", "T-1");
    await waitFor(() => inFlightFetches === 0, "quiescent after 401 recovery");

    expect(secrets.get(`ticketmaster.serverToken:${server.baseUrl}`)).toBe(validToken);
    expect(server.requests.filter((req) => req.pathname.endsWith("/transition"))).toHaveLength(transitionsBefore);
    expect(server.outOfPrefixRequests).toHaveLength(0);
    assertNoTokenLeakage();
  });

  it("supports tree context-menu TicketNodes, Command Palette review picking, legacy empty evidence, and 409 Reopen recovery", async () => {
    secrets.set(`ticketmaster.serverToken:${server.baseUrl}`, validToken);
    host.configuredUrl = server.baseUrl;
    activate(context);
    await waitFor(
      () => inFlightFetches === 0 && server.requests.length >= 3 && host.refreshes >= 2,
      "initial authenticated /state requests",
    );

    // Verify tree context values and TicketNode invocation for openTicket and reviewTicket.
    expect(host.treeProvider).toBeDefined();
    const roots = (await host.treeProvider!.getChildren()) as Array<{ kind: string; children: Array<{ kind: string; id: string }> }>;
    const unassigned = roots.find((n) => n.kind === "unassigned-group");
    expect(unassigned).toBeDefined();
    const readyNode = unassigned!.children.find((c) => c.id === "T-5")!;
    const submittedNode = unassigned!.children.find((c) => c.id === "T-6")!;
    expect((await host.treeProvider!.getTreeItem(readyNode)).contextValue).toBe("ticket");
    expect((await host.treeProvider!.getTreeItem(submittedNode)).contextValue).toBe("ticket.submitted");

    await runCommand("openTicket", readyNode);
    expect(JSON.parse(host.shown.documents.at(-1)?.content ?? "{}").id).toBe("T-5");

    // Command Palette reviewTicket() with no arg filters QuickPick strictly to submitted tickets.
    let quickPickCall = 0;
    host.onQuickPick = async (items) => {
      quickPickCall += 1;
      if (quickPickCall === 1) {
        const list = items as Array<{ label: string; description: string }>;
        expect(list.map((i) => i.label)).not.toContain("T-5");
        expect(list.map((i) => i.label)).toContain("T-6");
        return list.find((i) => i.label === "T-6");
      }
      return "Accept";
    };
    host.onInputBox = async () => "";
    await runCommand("reviewTicket");
    const legacyPreview = host.shown.documents.at(-1)?.content ?? "";
    expect(legacyPreview).toContain("Historical submission without explicit evidence");
    expect(legacyPreview).toContain("No evidence attached.");
    expect(legacyPreview).not.toContain("A-106");
    expect(server.tickets.get("T-6")?.ticket.state).toBe("closed");

    // Tree context-menu reviewTicket(TicketNode) + 409 conflict -> click "Reopen Review Ticket".
    const staleNode = unassigned!.children.find((c) => c.id === "T-3")!;
    let replacementSeq = 0;
    let promptStep = 0;
    host.onQuickPick = async () => {
      promptStep += 1;
      return promptStep === 1 ? "Accept" : "Send Back";
    };
    host.onInputBox = async () => {
      if (promptStep === 1) {
        replacementSeq = server.resubmit("T-3", "Fresh candidate after conflict");
        return "";
      }
      expect(host.shown.documents.at(-1)?.content).toContain("Fresh candidate after conflict");
      return "Reviewed fresh candidate";
    };
    host.onErrorMessage = async (_message, items) => {
      expect(items).toContain("Reopen Review Ticket");
      return "Reopen Review Ticket";
    };

    await runCommand("reviewTicket", staleNode);
    await waitFor(() => inFlightFetches === 0, "quiescent after reopen recovery");

    const t3Transitions = server.requests.filter(
      (req) => req.pathname === `${prefix}/tickets/T-3/transition`,
    );
    expect(t3Transitions).toHaveLength(2);
    expect(t3Transitions[0].status).toBe(409);
    expect(t3Transitions[1].status).toBe(200);
    expect(t3Transitions[1].body).toEqual({
      reject: {
        reason: "Reviewed fresh candidate",
        actor: expect.stringMatching(/^human:/),
        expected_submission_seq: replacementSeq,
      },
    });
    expect(server.tickets.get("T-3")?.ticket.state).toBe("ready");
    expect(server.outOfPrefixRequests).toHaveLength(0);
    assertNoTokenLeakage();
  });
});
