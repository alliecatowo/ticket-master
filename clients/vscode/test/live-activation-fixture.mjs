/**
 * Live end-to-end activation & review fixture for the Ticketmaster VS Code extension.
 *
 * Boundary note:
 * - This fixture loads the actual built esbuild CommonJS bundle (`clients/vscode/out/extension.js`)
 *   via a minimal Node `Module._load` shim for `"vscode"` and an in-memory `SecretStorage` map,
 *   then exercises it against a real `tm serve --no-workers --token-file` server (both direct
 *   loopback and through an in-process Node loopback reverse proxy at `/isolated/ticketmaster`).
 * - Because `"vscode"` and `SecretStorage` are synthetic in-memory shims, native Electron VS Code
 *   extension host and OS keychain acceptance remain separate and unverified by this script.
 */

import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import Module, { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const vscodeDir = path.resolve(scriptDir, "..");
const repoRoot = path.resolve(vscodeDir, "../..");
const bundlePath = path.join(vscodeDir, "out", "extension.js");
const manifestPath = path.join(vscodeDir, "package.json");
const tmBin = process.env.TM_BIN
  ? path.resolve(process.env.TM_BIN)
  : path.resolve(repoRoot, "target", "debug", "tm");

if (!fs.existsSync(bundlePath)) {
  throw new Error(
    `Built VS Code extension bundle not found at ${bundlePath}. Run \`pnpm run build\` in clients/vscode first.`,
  );
}
if (!fs.existsSync(tmBin)) {
  throw new Error(
    `tm binary not found at ${tmBin}. Build it (for example \`cargo build -p tm-cli --bin tm\`) or set TM_BIN=/path/to/tm.`,
  );
}

const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
const expectedCommands = manifest.contributes.commands.map((item) => item.command).sort();
const originalFetch = globalThis.fetch;
const originalLoad = Module._load;

function disposable() {
  return { dispose() {} };
}

function createHostState(configuredUrl) {
  return {
    configuredUrl,
    callbacks: new Map(),
    shown: { errors: [], warnings: [], successes: [], documents: [] },
    input: undefined,
    action: undefined,
    beforeInput: undefined,
    latestPrompt: undefined,
    refreshes: 0,
    workspaceFolders: undefined,
    activeTextEditor: undefined,
  };
}

let activeHost = createHostState("http://127.0.0.1:4180");

const vscodeStub = {
  commands: {
    registerCommand(id, callback) {
      activeHost.callbacks.set(id, callback);
      return disposable();
    },
  },
  workspace: {
    get workspaceFolders() {
      return activeHost.workspaceFolders;
    },
    asRelativePath(uri) {
      return String(uri);
    },
    getConfiguration() {
      return {
        get(_key, defaultValue) {
          return activeHost.configuredUrl ?? defaultValue;
        },
      };
    },
    async openTextDocument(document) {
      return document;
    },
  },
  window: {
    get activeTextEditor() {
      return activeHost.activeTextEditor;
    },
    terminals: [],
    createTerminal() {
      return { show() {}, sendText() {} };
    },
    createTreeView: disposable,
    createTextEditorDecorationType: disposable,
    onDidChangeActiveTextEditor: disposable,
    async showTextDocument(document) {
      activeHost.shown.documents.push(document);
      return document;
    },
    async showQuickPick() {
      return activeHost.action;
    },
    async showInputBox(options) {
      activeHost.latestPrompt = options;
      await activeHost.beforeInput?.();
      return activeHost.input;
    },
    showErrorMessage(message) {
      activeHost.shown.errors.push(message);
    },
    showWarningMessage(message) {
      activeHost.shown.warnings.push(message);
    },
    showInformationMessage(message) {
      activeHost.shown.successes.push(message);
    },
  },
  languages: {
    registerCodeLensProvider: disposable,
  },
  EventEmitter: class {
    event = () => disposable();
    fire() {
      activeHost.refreshes += 1;
    }
  },
  TreeItem: class {},
  ThemeIcon: class {
    constructor(id) {
      this.id = id;
    }
  },
  TreeItemCollapsibleState: { None: 0, Collapsed: 1, Expanded: 2 },
  ThemeColor: class {
    constructor(id) {
      this.id = id;
    }
  },
  OverviewRulerLane: { Left: 1 },
  Range: class {
    constructor(startLine, startCharacter, endLine, endCharacter) {
      this.startLine = startLine;
      this.startCharacter = startCharacter;
      this.endLine = endLine;
      this.endCharacter = endCharacter;
    }
  },
  CodeLens: class {
    constructor(range, command) {
      this.range = range;
      this.command = command;
    }
  },
};

async function waitFor(predicate, description, timeoutMs = 5_000) {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() > deadline) {
      throw new Error(`Timed out waiting for: ${description}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
}

async function apiRequest(baseUrl, token, method, routePath, body) {
  const base = new URL(baseUrl);
  base.pathname = base.pathname.replace(/\/+$/, "") + "/";
  const url = new URL(routePath.replace(/^\//, ""), base);
  const headers = { Authorization: `Bearer ${token}` };
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
  }
  const response = await originalFetch(url, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    redirect: "error",
  });
  const text = await response.text();
  const parsed = text.length > 0 ? JSON.parse(text) : undefined;
  assert.ok(
    response.ok,
    `Fixture API ${method} ${url} failed with HTTP ${response.status}: ${text}`,
  );
  return parsed;
}

async function startTmServe(projectDir, tokenPath, env) {
  const child = spawn(tmBin, ["serve", "--no-workers", "--token-file", tokenPath], {
    cwd: projectDir,
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });

  let stdout = "";
  let stderr = "";
  const baseUrl = await new Promise((resolve, reject) => {
    let settled = false;
    const finish = (fn, value) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      fn(value);
    };

    const timer = setTimeout(() => {
      finish(
        reject,
        new Error(
          `Timed out waiting for \`tm serve\` to bind.\nstdout:\n${stdout}\nstderr:\n${stderr}`,
        ),
      );
    }, 15_000);
    timer.unref();

    const checkReady = () => {
      const match = /Serving the API at (http:\/\/127\.0\.0\.1:\d+)/.exec(stdout);
      if (match) {
        finish(resolve, match[1]);
      }
    };

    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      stdout += chunk;
      checkReady();
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk;
    });
    child.once("error", (err) => finish(reject, err));
    child.once("exit", (code, signal) => {
      finish(
        reject,
        new Error(
          `\`tm serve\` exited early (code=${code}, signal=${signal}).\nstdout:\n${stdout}\nstderr:\n${stderr}`,
        ),
      );
    });
  });

  async function stop() {
    if (child.exitCode !== null || child.signalCode !== null) {
      return;
    }
    const exited = new Promise((resolve) => {
      child.once("exit", () => resolve());
    });
    child.kill("SIGINT");
    const killTimer = setTimeout(() => {
      if (child.exitCode === null && child.signalCode === null) {
        child.kill("SIGKILL");
      }
    }, 3_000);
    killTimer.unref();
    await exited;
    clearTimeout(killTimer);
  }

  return { baseUrl, stop };
}

async function startReverseProxy(upstreamBaseUrl, proxyPrefix) {
  const upstream = new URL(upstreamBaseUrl);
  const unprefixedHits = [];

  const server = http.createServer((clientReq, clientRes) => {
    const incomingUrl = new URL(clientReq.url ?? "/", "http://127.0.0.1");
    if (!incomingUrl.pathname.startsWith(`${proxyPrefix}/`)) {
      unprefixedHits.push({ method: clientReq.method, url: clientReq.url });
      clientRes.writeHead(404, { "Content-Type": "application/json" });
      clientRes.end(
        JSON.stringify({
          error: "not_found",
          message: `proxy requires ${proxyPrefix}/ prefix`,
        }),
      );
      return;
    }

    const upstreamPath = incomingUrl.pathname.slice(proxyPrefix.length) + incomingUrl.search;
    const headers = { ...clientReq.headers, host: upstream.host };
    delete headers.connection;
    delete headers.origin;

    const proxyReq = http.request(
      {
        hostname: upstream.hostname,
        port: upstream.port,
        method: clientReq.method,
        path: upstreamPath,
        headers,
      },
      (proxyRes) => {
        clientRes.writeHead(proxyRes.statusCode ?? 502, proxyRes.headers);
        proxyRes.pipe(clientRes);
      },
    );

    proxyReq.on("error", (err) => {
      if (!clientRes.headersSent) {
        clientRes.writeHead(502, { "Content-Type": "application/json" });
      }
      clientRes.end(JSON.stringify({ error: "bad_gateway", message: String(err) }));
    });

    clientReq.pipe(proxyReq);
  });

  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve());
  });

  const address = server.address();
  assert.ok(address && typeof address === "object");
  const origin = `http://127.0.0.1:${address.port}`;
  const baseUrl = `${origin}${proxyPrefix}`;

  async function close() {
    server.closeAllConnections?.();
    await new Promise((resolve, reject) => {
      server.close((err) => (err ? reject(err) : resolve()));
    });
  }

  return { origin, baseUrl, unprefixedHits, close };
}

async function runScenario({ label, extension, baseUrl, token, ticketIds, unprefixedHits }) {
  const { acceptId, rejectId, staleAcceptId, staleRejectId } = ticketIds;
  const destination = new URL(baseUrl);
  const prefix = destination.pathname.replace(/\/$/, "");
  const wrongToken = "synthetic-incorrect-token-000000000000";

  activeHost = createHostState(`${baseUrl}/`);
  const secrets = new Map();
  const context = {
    subscriptions: [],
    secrets: {
      async get(key) {
        return secrets.get(key);
      },
      async store(key, value) {
        secrets.set(key, value);
      },
      async delete(key) {
        secrets.delete(key);
      },
    },
  };

  const requests = [];
  let inFlight = 0;

  globalThis.fetch = async (url, options) => {
    const parsed = new URL(url instanceof Request ? url.url : url);
    assert.equal(parsed.origin, destination.origin, `[${label}] unexpected outbound origin: ${parsed.origin}`);
    assert.ok(
      parsed.pathname.startsWith(`${prefix}/`),
      `[${label}] unexpected outbound path: ${parsed.pathname}`,
    );
    const authorization = new Headers(options?.headers).get("Authorization");
    const record = {
      method: options?.method ?? "GET",
      pathname: parsed.pathname,
      status: undefined,
      validToken: authorization === `Bearer ${token}`,
    };
    requests.push(record);
    inFlight += 1;
    try {
      const response = await originalFetch(url, options);
      record.status = response.status;
      return response;
    } finally {
      inFlight -= 1;
    }
  };

  const run = (name, ...args) => {
    const callback = activeHost.callbacks.get(`ticketmaster.${name}`);
    assert.ok(callback, `[${label}] command ticketmaster.${name} not registered`);
    return callback(...args);
  };

  const api = (method, routePath, body) => apiRequest(baseUrl, token, method, routePath, body);
  const actor = "human:fixture";

  async function submitTicket(id, summary, includeAdjacentExtra = false) {
    await api("POST", `/tickets/${encodeURIComponent(id)}/lease`, {
      holder: actor,
      actor,
      ttl_seconds: 60,
    });
    await api("POST", `/tickets/${encodeURIComponent(id)}/transition`, {
      trigger: { trigger: "work_started", actor },
    });

    async function createReport(content) {
      const created = await api("POST", "/artifacts", {
        kind: "report",
        media_type: "text/plain",
        bytes: [...Buffer.from(content, "utf8")],
        ticket: id,
        actor,
      });
      return created.artifact.id;
    }

    const evidenceId = await createReport(summary);
    const extraId = includeAdjacentExtra
      ? await createReport("Unsubmitted adjacent evidence")
      : undefined;

    await api("POST", `/tickets/${encodeURIComponent(id)}/transition`, {
      submit: { summary, evidence: [evidenceId], actor },
    });

    if (extraId) {
      await api("POST", `/tickets/${encodeURIComponent(id)}/evidence`, {
        kind: "review",
        artifact: extraId,
        summary: "submission evidence",
        actor,
      });
      const state = await api("GET", "/state");
      assert.ok(
        state.evidence.some((item) => item.ticket === id && item.artifact === extraId),
        `[${label}] expected adjacent extra attachment ${extraId} to be present in GET /state`,
      );
    }

    const review = await api("GET", `/tickets/${encodeURIComponent(id)}/review`);
    assert.equal(review.submission.summary, summary);
    assert.deepEqual(
      review.submission.evidence.map((item) => item.artifact),
      [evidenceId],
    );
    return { ...review.submission, extraId };
  }

  try {
    // 1. Initial activation with missing token: manifest parity, 0 HTTP requests, warning toast.
    extension.activate(context);
    await waitFor(
      () => inFlight === 0 && activeHost.shown.warnings.some((msg) => msg.includes("Set Server Token")),
      `[${label}] missing-token warning`,
    );
    assert.deepEqual([...activeHost.callbacks.keys()].sort(), expectedCommands);
    assert.equal(requests.length, 0);

    // 2. Masked cancel leaves secrets & network inert.
    activeHost.input = undefined;
    await run("setServerToken");
    assert.equal(activeHost.latestPrompt?.password, true);
    assert.equal(secrets.size, 0);
    assert.equal(requests.length, 0);

    // 3. Invalid token -> 401 warning -> Set Server Token -> 200 /state -> cancel preserves token.
    activeHost.input = wrongToken;
    await run("setServerToken");
    await waitFor(
      () =>
        inFlight === 0 &&
        requests.length >= 3 &&
        activeHost.shown.warnings.some((msg) => msg.includes("Server authentication failed")),
      `[${label}] 401 auth-failed warning`,
    );
    assert.ok(requests.some((req) => req.status === 401 && req.pathname === `${prefix}/state`));

    const countBeforeRecovery = requests.length;
    const refreshesBeforeRecovery = activeHost.refreshes;
    activeHost.input = token;
    await run("setServerToken");
    await waitFor(
      () =>
        inFlight === 0 &&
        requests.length >= countBeforeRecovery + 3 &&
        activeHost.refreshes >= refreshesBeforeRecovery + 2,
      `[${label}] 200 /state after Set Server Token`,
    );
    assert.deepEqual([...secrets.keys()], [`ticketmaster.serverToken:${baseUrl}`]);
    assert.ok(
      requests.some(
        (req) => req.status === 200 && req.validToken && req.pathname === `${prefix}/state`,
      ),
    );

    activeHost.input = undefined;
    await run("setServerToken");
    assert.equal(activeHost.latestPrompt?.password, true);
    assert.equal(secrets.get(`ticketmaster.serverToken:${baseUrl}`), token);

    // 4. Origin & same-origin sibling-prefix isolation -> Reload Window error, 0 outbound requests.
    const changedUrls = [
      "http://127.0.0.1:1",
      ...(prefix ? [`${baseUrl}-sibling`, destination.origin] : []),
    ];
    for (const changedUrl of changedUrls) {
      const beforeActivate = requests.length;
      const refreshesBeforeActivate = activeHost.refreshes;
      activeHost.configuredUrl = baseUrl;
      extension.activate(context);
      await waitFor(
        () =>
          inFlight === 0 &&
          requests.length >= beforeActivate + 3 &&
          activeHost.refreshes >= refreshesBeforeActivate + 2,
        `[${label}] activation before destination change to ${changedUrl}`,
      );

      activeHost.configuredUrl = changedUrl;
      const boundaryCount = requests.length;
      await run("reviewTicket", acceptId);
      await waitFor(() => inFlight === 0, `[${label}] idle after blocked reviewTicket`);
      assert.equal(requests.length, boundaryCount);
      assert.match(activeHost.shown.errors.at(-1) ?? "", /Reload Window/);

      const warningsBefore = activeHost.shown.warnings.length;
      extension.activate(context);
      await waitFor(
        () => inFlight === 0 && activeHost.shown.warnings.length > warningsBefore,
        `[${label}] missing token warning after re-activation on ${changedUrl}`,
      );
      assert.equal(requests.length, boundaryCount);
      assert.equal(secrets.size, 1);
    }

    // Re-activate against valid destination and confirm openTicket works.
    const countBeforeReopen = requests.length;
    const refreshesBeforeReopen = activeHost.refreshes;
    activeHost.configuredUrl = baseUrl;
    extension.activate(context);
    await waitFor(
      () =>
        inFlight === 0 &&
        requests.length >= countBeforeReopen + 3 &&
        activeHost.refreshes >= refreshesBeforeReopen + 2,
      `[${label}] re-activation against ${baseUrl}`,
    );
    await run("openTicket", acceptId);
    assert.equal(JSON.parse(activeHost.shown.documents.at(-1).content).id, acceptId);

    // 5. Submit tickets (with adjacent same-actor kind="review" extra attachment on acceptId).
    const baseline = await submitTicket(acceptId, `Reviewed fixture evidence (${label})`, true);
    await submitTicket(rejectId, `Fixture needs another pass (${label})`, false);

    // 6. Blank send-back refusal -> real Send Back (ready) -> real Accept (closed).
    activeHost.action = "Send Back";
    activeHost.input = "   ";
    await run("reviewTicket", rejectId);
    assert.equal((await api("GET", `/tickets/${encodeURIComponent(rejectId)}`)).state, "submitted");
    assert.equal(
      requests.filter((req) => req.pathname === `${prefix}/tickets/${rejectId}/transition`).length,
      0,
    );

    activeHost.input = "More evidence please";
    await run("reviewTicket", rejectId);
    assert.equal((await api("GET", `/tickets/${encodeURIComponent(rejectId)}`)).state, "ready");
    assert.equal(activeHost.shown.successes.at(-1), `Sent back ${rejectId}`);

    activeHost.action = "Accept";
    activeHost.input = "";
    await run("reviewTicket", acceptId);
    assert.equal((await api("GET", `/tickets/${encodeURIComponent(acceptId)}`)).state, "closed");
    assert.equal(activeHost.shown.successes.at(-1), `Accepted ${acceptId}`);

    const acceptPreview = activeHost.shown.documents.at(-1).content;
    assert.ok(acceptPreview.includes(baseline.summary));
    assert.ok(acceptPreview.includes(baseline.evidence[0].artifact));
    assert.ok(!acceptPreview.includes(baseline.extraId));

    // 7. Competing reject + resubmit during reviewer prompt -> real 409 without replay or refresh.
    for (const [id, staleAction] of [
      [staleAcceptId, "Accept"],
      [staleRejectId, "Send Back"],
    ]) {
      const initial = await submitTicket(id, `Original for ${staleAction} (${label})`, false);
      await waitFor(() => inFlight === 0, `[${label}] idle before stale ${staleAction}`);

      const errorsBefore = activeHost.shown.errors.length;
      const successesBefore = activeHost.shown.successes.length;
      const refreshesBefore = activeHost.refreshes;
      const reviewsBefore = requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${id}/review`,
      ).length;
      const transitionsBefore = requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${id}/transition`,
      ).length;

      activeHost.action = staleAction;
      activeHost.input = staleAction === "Accept" ? "" : "Change this attempt";
      let replacement;
      activeHost.beforeInput = async () => {
        assert.ok(activeHost.shown.documents.at(-1).content.includes(initial.summary));
        await api("POST", `/tickets/${encodeURIComponent(id)}/transition`, {
          reject: {
            actor,
            reason: "Supersede this attempt",
            expected_submission_seq: initial.seq,
          },
        });
        replacement = await submitTicket(id, `New candidate for ${staleAction} (${label})`, false);
      };

      await run("reviewTicket", id);
      activeHost.beforeInput = undefined;
      await waitFor(() => inFlight === 0, `[${label}] idle after stale ${staleAction}`);

      const reviewReqs = requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${id}/review`,
      );
      const transitionReqs = requests.filter(
        (req) => req.pathname === `${prefix}/tickets/${id}/transition`,
      );
      assert.equal(reviewReqs.length, reviewsBefore + 1);
      assert.equal(transitionReqs.length, transitionsBefore + 1);
      assert.equal(transitionReqs.at(-1).status, 409, activeHost.shown.errors.at(-1));
      assert.equal(activeHost.shown.errors.length, errorsBefore + 1);
      assert.match(activeHost.shown.errors.at(-1) ?? "", /Reopen Review Ticket/);
      assert.equal(activeHost.shown.successes.length, successesBefore);
      assert.equal(activeHost.refreshes, refreshesBefore);

      const after = await api("GET", `/tickets/${encodeURIComponent(id)}/review`);
      assert.equal(after.ticket.state, "submitted");
      assert.equal(after.submission.seq, replacement.seq);
    }

    // 8. Zero unprefixed proxy hits & zero token leakage.
    if (unprefixedHits) {
      assert.deepEqual(unprefixedHits, []);
    }
    const serializedShown = JSON.stringify(activeHost.shown);
    assert.ok(!serializedShown.includes(token), `[${label}] bearer token leaked into UI output`);
    assert.ok(!serializedShown.includes(wrongToken), `[${label}] invalid token leaked into UI output`);
  } finally {
    globalThis.fetch = originalFetch;
    for (const sub of context.subscriptions) {
      sub.dispose();
    }
  }
}

async function main() {
  const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), "tm-vscode-live-"));
  const projectDir = path.join(tempRoot, "project");
  const homeDir = path.join(tempRoot, "home");
  const tokenPath = path.join(tempRoot, "server.token");
  fs.mkdirSync(projectDir);
  fs.mkdirSync(homeDir);

  const childEnv = {
    ...process.env,
    HOME: homeDir,
    XDG_CONFIG_HOME: path.join(homeDir, ".config"),
    XDG_DATA_HOME: path.join(homeDir, ".local", "share"),
    XDG_CACHE_HOME: path.join(homeDir, ".cache"),
    TM_HOME: path.join(homeDir, ".tm-home"),
    GIT_CONFIG_GLOBAL: "/dev/null",
    GIT_CONFIG_NOSYSTEM: "1",
    TM_EMBEDDER: "hash",
    TM_EMBEDDER_DOWNLOAD: "0",
    TM_TEST_MOCK_PROVIDER: "1",
  };
  delete childEnv.TM_SERVER_TOKEN;

  const runTm = (args) =>
    execFileSync(tmBin, args, {
      cwd: projectDir,
      env: childEnv,
      encoding: "utf8",
    });

  const createActiveTicket = (objective) => {
    const id = JSON.parse(runTm(["--json", "ticket", "new", objective]));
    assert.equal(typeof id, "string");
    assert.match(id, /^T-\d+$/);
    runTm(["ticket", "activate", id]);
    return id;
  };

  let tmServer;
  let proxyServer;

  try {
    execFileSync("git", ["init", "-q"], {
      cwd: projectDir,
      env: childEnv,
      stdio: "pipe",
      encoding: "utf8",
    });
    runTm(["init", "--fresh", "--no-index"]);

    const directTickets = {
      acceptId: createActiveTicket("Direct accept review ticket"),
      rejectId: createActiveTicket("Direct send-back review ticket"),
      staleAcceptId: createActiveTicket("Direct stale accept conflict ticket"),
      staleRejectId: createActiveTicket("Direct stale send-back conflict ticket"),
    };
    const proxyTickets = {
      acceptId: createActiveTicket("Proxy accept review ticket"),
      rejectId: createActiveTicket("Proxy send-back review ticket"),
      staleAcceptId: createActiveTicket("Proxy stale accept conflict ticket"),
      staleRejectId: createActiveTicket("Proxy stale send-back conflict ticket"),
    };

    const token = crypto.randomBytes(24).toString("hex");
    fs.writeFileSync(tokenPath, `${token}\n`, { mode: 0o600 });
    fs.chmodSync(tokenPath, 0o600);

    tmServer = await startTmServe(projectDir, tokenPath, childEnv);
    proxyServer = await startReverseProxy(tmServer.baseUrl, "/isolated/ticketmaster");

    Module._load = function patchedLoad(request, parent, isMain) {
      if (request === "vscode") {
        return vscodeStub;
      }
      return originalLoad.apply(this, arguments);
    };
    const require = createRequire(import.meta.url);
    const extension = require(bundlePath);
    assert.equal(typeof extension.activate, "function", "Bundled extension must export activate()");

    await runScenario({
      label: "direct",
      extension,
      baseUrl: tmServer.baseUrl,
      token,
      ticketIds: directTickets,
      unprefixedHits: undefined,
    });

    await runScenario({
      label: "proxy",
      extension,
      baseUrl: proxyServer.baseUrl,
      token,
      ticketIds: proxyTickets,
      unprefixedHits: proxyServer.unprefixedHits,
    });

    // Verify final durable ticket states via plain `tm --json ticket show`.
    const expectedFinalStates = [
      [directTickets.acceptId, "closed"],
      [directTickets.rejectId, "ready"],
      [directTickets.staleAcceptId, "submitted"],
      [directTickets.staleRejectId, "submitted"],
      [proxyTickets.acceptId, "closed"],
      [proxyTickets.rejectId, "ready"],
      [proxyTickets.staleAcceptId, "submitted"],
      [proxyTickets.staleRejectId, "submitted"],
    ];
    for (const [id, expectedState] of expectedFinalStates) {
      const shown = JSON.parse(runTm(["--json", "ticket", "show", id]));
      assert.equal(
        shown.state,
        expectedState,
        `Expected ${id} final state via \`tm --json ticket show\` to be ${expectedState}, got ${shown.state}`,
      );
    }

    console.log(
      "PASS live-activation-fixture: built out/extension.js verified against real tm serve (direct loopback + /isolated/ticketmaster reverse proxy).",
    );
    console.log(
      "Note: executed with synthetic in-memory vscode/SecretStorage shims; native Electron VS Code host & OS keychain acceptance remain separate.",
    );
  } finally {
    globalThis.fetch = originalFetch;
    Module._load = originalLoad;
    if (proxyServer) {
      await proxyServer.close().catch(() => undefined);
    }
    if (tmServer) {
      await tmServer.stop().catch(() => undefined);
    }
    fs.rmSync(tempRoot, { recursive: true, force: true });
  }
}

await main();
