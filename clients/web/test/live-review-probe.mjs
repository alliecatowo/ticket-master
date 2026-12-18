#!/usr/bin/env node
/**
 * Reproducible zero-dependency headless Chromium E2E probe against a real `tm serve` instance.
 *
 * Drives the real built Web Review UI (`clients/web/dist` at `/app/review` and `/app/ticket/:id`)
 * over Chrome DevTools Protocol (built-in Node WebSocket + fetch) and verifies persisted state
 * via `tm --json ticket show`:
 *  1. Ordinary Accept (`closed` in CLI) + adjacent same-actor `kind: "review"` `"submission evidence"`
 *     attachment excluded from `[data-testid="submission-evidence"]` on `/app/review` and
 *     `/app/ticket/:id` and shown only in `[data-testid="other-evidence"]`.
 *  2. Ordinary Send Back (`ready` with reason in CLI) + blank and whitespace-only rejection disabled.
 *  3. Concurrent reject + resubmit -> stale `409` on Accept (`TicketView`) -> NO auto-retry,
 *     refreshes to Candidate B, displays `[data-testid="review-conflict"][role="alert"]`, ordinary
 *     retry Accept on `seq_B` succeeds (`closed` in CLI).
 *  4. Concurrent reject + resubmit while Send Back form is open (`ReviewView`) -> card + draft stay
 *     pinned across SSE flicker with `[data-testid="review-stale-banner"]` -> stale `409` on Send
 *     Back -> NO auto-retry, refreshes to Candidate B, clears stale draft, displays
 *     `[data-testid="review-conflict"][role="alert"]`, ordinary retry Send Back on `seq_B` succeeds
 *     (`ready` with the new reason in CLI).
 *  5. Zero unexpected browser console/page errors + deterministic teardown of `tm serve`, Chromium,
 *     and temp directories in `finally`.
 *
 * Usage:
 *   TM_BIN=/path/to/tm CHROME_BIN=/path/to/chrome-headless-shell \
 *     node clients/web/test/live-review-probe.mjs
 *   # or against an already-running server:
 *   node clients/web/test/live-review-probe.mjs --base-url http://127.0.0.1:4173 [--token <tok>]
 */

import { execFileSync, spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_WEB_DIR = path.resolve(__dirname, "../dist");

function parseArgs(argv) {
  const args = {
    baseUrl: process.env.TM_BASE_URL ?? "",
    token: process.env.TM_TOKEN ?? "",
    tmBin: process.env.TM_BIN ?? "",
    webDir: process.env.TM_WEB_DIR ?? DEFAULT_WEB_DIR,
    chromeBin: process.env.CHROME_BIN ?? "",
  };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--base-url" && argv[i + 1]) args.baseUrl = argv[++i];
    else if (argv[i] === "--token" && argv[i + 1]) args.token = argv[++i];
    else if (argv[i] === "--tm-bin" && argv[i + 1]) args.tmBin = argv[++i];
    else if (argv[i] === "--web-dir" && argv[i + 1]) args.webDir = argv[++i];
    else if (argv[i] === "--chrome-bin" && argv[i + 1]) args.chromeBin = argv[++i];
  }
  if (!args.baseUrl && !args.tmBin) {
    throw new Error("Provide either --base-url / TM_BASE_URL or --tm-bin / TM_BIN.");
  }
  if (args.baseUrl) args.baseUrl = args.baseUrl.replace(/\/+$/, "");
  return args;
}

function findChrome(explicitBin) {
  const candidates = [
    explicitBin,
    process.env.CHROME_BIN,
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
  ].filter(Boolean);
  for (const bin of candidates) {
    if (fs.existsSync(bin)) return bin;
  }
  throw new Error("Could not find Chrome/Chromium binary; set CHROME_BIN.");
}

async function stopChild(proc) {
  if (!proc || !proc.pid || proc.exitCode !== null || proc.signalCode !== null) return;
  const exited = new Promise((resolve) => proc.once("exit", resolve));
  try {
    proc.kill("SIGTERM");
  } catch {
    return;
  }
  const timer = setTimeout(() => {
    try {
      proc.kill("SIGKILL");
    } catch {
      // ignore
    }
  }, 3000);
  await exited;
  clearTimeout(timer);
}

async function launchTmServer(tmBin, webDir) {
  if (!fs.existsSync(tmBin)) throw new Error(`TM_BIN does not exist: ${tmBin}`);
  if (!fs.existsSync(path.join(webDir, "index.html"))) {
    throw new Error(`Built web dist not found at ${webDir}; run pnpm -C clients/web build first.`);
  }
  const projectDir = fs.mkdtempSync(path.join(os.tmpdir(), "tm-web-live-probe-"));
  let child = null;
  const cleanup = async () => {
    await stopChild(child);
    fs.rmSync(projectDir, { recursive: true, force: true });
  };

  try {
    const token = crypto.randomBytes(24).toString("hex");
    const tokenFile = path.join(projectDir, ".probe-token");
    fs.writeFileSync(tokenFile, `${token}\n`, { mode: 0o600 });

    execFileSync(tmBin, ["init", "--fresh", "--no-index", projectDir], {
      stdio: ["ignore", "pipe", "pipe"],
    });

    child = spawn(
      tmBin,
      [
        "--project",
        projectDir,
        "serve",
        "--addr",
        "127.0.0.1:0",
        "--no-workers",
        "--web-dir",
        webDir,
        "--token-file",
        tokenFile,
      ],
      { stdio: ["ignore", "pipe", "pipe"] },
    );

    let output = "";
    const baseUrl = await new Promise((resolve, reject) => {
      const cleanupListeners = () => {
        clearTimeout(timer);
        child.stdout.off("data", onData);
        child.stderr.off("data", onData);
        child.off("error", onError);
        child.off("exit", onExit);
      };
      const timer = setTimeout(() => {
        cleanupListeners();
        reject(new Error(`tm serve startup timeout. output:\n${output}`));
      }, 15_000);
      const onData = (chunk) => {
        output += chunk.toString();
        const match = output.match(/Serving the API at (http:\/\/127\.0\.0\.1:\d+)/);
        if (match) {
          cleanupListeners();
          resolve(match[1]);
        }
      };
      const onError = (err) => {
        cleanupListeners();
        reject(new Error(`tm serve failed to start: ${err.message}`));
      };
      const onExit = (code) => {
        cleanupListeners();
        reject(new Error(`tm serve exited early (${code}). output:\n${output}`));
      };
      child.stdout.on("data", onData);
      child.stderr.on("data", onData);
      child.once("error", onError);
      child.once("exit", onExit);
    });

    const deadline = Date.now() + 10_000;
    let healthy = false;
    let lastHealthError = "";
    while (Date.now() < deadline) {
      if (child.exitCode !== null || child.signalCode !== null) {
        throw new Error(`tm serve exited while waiting for /health. output:\n${output}`);
      }
      try {
        const res = await fetch(`${baseUrl}/health`, {
          headers: { authorization: `Bearer ${token}` },
        });
        if (res.ok) {
          healthy = true;
          break;
        }
        lastHealthError = `HTTP ${res.status}`;
      } catch (err) {
        lastHealthError = err instanceof Error ? err.message : String(err);
      }
      await new Promise((r) => setTimeout(r, 50));
    }
    if (!healthy) {
      throw new Error(
        `tm serve /health timed out (${lastHealthError || "no response"}). output:\n${output}`,
      );
    }

    const cliShow = (ticketId) => {
      const raw = execFileSync(tmBin, ["--project", projectDir, "--json", "ticket", "show", ticketId], {
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      });
      return JSON.parse(raw);
    };

    return { baseUrl, token, projectDir, cliShow, cleanup };
  } catch (err) {
    await cleanup();
    throw err;
  }
}

async function api(baseUrl, token, method, route, body) {
  const headers = {};
  if (body !== undefined) headers["content-type"] = "application/json";
  if (token) headers["authorization"] = `Bearer ${token}`;
  const res = await fetch(`${baseUrl}${route}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  if (!res.ok) {
    throw new Error(`${method} ${route} -> ${res.status}: ${text}`);
  }
  return text ? JSON.parse(text) : null;
}

async function createWorkTicket(baseUrl, token, objective) {
  const created = await api(baseUrl, token, "POST", "/tickets", {
    kind: "work",
    objective,
    actor: "human:probe",
  });
  const id = created.ticket.id;
  await api(baseUrl, token, "POST", `/tickets/${id}/transition`, {
    activate: { actor: "human:probe" },
  });
  return id;
}

async function createAndSubmitAttempt(baseUrl, token, ticketId, summary, workerActor) {
  await api(baseUrl, token, "POST", `/tickets/${ticketId}/lease`, {
    holder: workerActor,
    ttl_seconds: 120,
    actor: "human:probe",
  });
  await api(baseUrl, token, "POST", `/tickets/${ticketId}/transition`, {
    trigger: { trigger: "work_started", actor: workerActor },
  });
  const art = await api(baseUrl, token, "POST", "/artifacts", {
    kind: "report",
    media_type: "text/plain",
    bytes: Array.from(Buffer.from(summary, "utf8")),
    meta: { probe: summary },
    ticket: ticketId,
    actor: workerActor,
  });
  const artifactId = art.artifact.id;
  await api(baseUrl, token, "POST", `/tickets/${ticketId}/transition`, {
    submit: { summary, evidence: [artifactId], actor: workerActor },
  });
  const review = await api(baseUrl, token, "GET", `/tickets/${ticketId}/review`);
  return { artifactId, seq: review.submission.seq, review };
}

async function attachLookalikeEvidence(baseUrl, token, ticketId, label, workerActor) {
  const art = await api(baseUrl, token, "POST", "/artifacts", {
    kind: "report",
    media_type: "text/plain",
    bytes: Array.from(Buffer.from(label, "utf8")),
    meta: { probe: label },
    ticket: ticketId,
    actor: workerActor,
  });
  const artifactId = art.artifact.id;
  await api(baseUrl, token, "POST", `/tickets/${ticketId}/evidence`, {
    kind: "review",
    artifact: artifactId,
    summary: "submission evidence",
    actor: workerActor,
  });
  return artifactId;
}

class CdpSession {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.closed = false;
    this.closeReason = null;
    ws.addEventListener("message", (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(`CDP ${msg.error.code}: ${msg.error.message}`));
        else resolve(msg.result);
      } else if (msg.method) {
        const set = this.listeners.get(msg.method);
        if (set) for (const fn of set) fn(msg.params);
      }
    });
    ws.addEventListener("close", (event) => {
      const detail = event?.code
        ? `code ${event.code}${event.reason ? ` (${event.reason})` : ""}`
        : "connection closed";
      this.rejectAllPending(new Error(`CDP WebSocket closed unexpectedly: ${detail}`));
    });
    ws.addEventListener("error", () => {
      this.rejectAllPending(new Error("CDP WebSocket encountered an error"));
    });
  }

  rejectAllPending(err) {
    this.closed = true;
    if (!this.closeReason) this.closeReason = err;
    for (const { reject } of this.pending.values()) {
      reject(err);
    }
    this.pending.clear();
  }

  on(method, fn) {
    if (!this.listeners.has(method)) this.listeners.set(method, new Set());
    this.listeners.get(method).add(fn);
  }

  send(method, params = {}) {
    if (this.closed || this.ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(
        this.closeReason ?? new Error(`CDP WebSocket is not open (cannot send ${method})`),
      );
    }
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      try {
        this.ws.send(JSON.stringify({ id, method, params }));
      } catch (err) {
        this.pending.delete(id);
        reject(err);
      }
    });
  }

  async eval(expression) {
    const res = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(`Page eval exception: ${JSON.stringify(res.exceptionDetails)}`);
    }
    return res.result?.value;
  }

  async waitFor(description, expression, timeoutMs = 10_000) {
    const deadline = Date.now() + timeoutMs;
    let lastValue;
    while (Date.now() < deadline) {
      lastValue = await this.eval(expression);
      if (lastValue) return lastValue;
      await new Promise((r) => setTimeout(r, 80));
    }
    const bodyText = await this.eval("document.body ? document.body.innerText : ''");
    throw new Error(
      `Timed out waiting for: ${description} (last=${JSON.stringify(lastValue)})\n--- DOM text ---\n${bodyText}`,
    );
  }
}

async function launchBrowser(explicitChromeBin) {
  const chrome = findChrome(explicitChromeBin);
  const isHeadlessShell = path.basename(chrome).includes("headless-shell");
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "tm-web-chrome-"));
  let child = null;
  let ws = null;
  const cleanup = async () => {
    if (ws) {
      try {
        ws.close();
      } catch {
        // ignore
      }
      ws = null;
    }
    await stopChild(child);
    fs.rmSync(userDataDir, { recursive: true, force: true });
  };

  try {
    const flags = [
      ...(isHeadlessShell ? [] : ["--headless=new"]),
      "--disable-gpu",
      "--no-sandbox",
      "--remote-debugging-port=0",
      `--user-data-dir=${userDataDir}`,
      "about:blank",
    ];
    child = spawn(chrome, flags, { stdio: ["ignore", "pipe", "pipe"] });

    let stderr = "";
    const wsUrl = await new Promise((resolve, reject) => {
      const cleanupListeners = () => {
        clearTimeout(timer);
        child.stderr.off("data", onData);
        child.off("error", onError);
        child.off("exit", onExit);
      };
      const timer = setTimeout(() => {
        cleanupListeners();
        reject(new Error(`Chrome launch timeout. stderr:\n${stderr}`));
      }, 15_000);
      const onData = (chunk) => {
        stderr += chunk.toString();
        const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
        if (match) {
          cleanupListeners();
          resolve(match[1]);
        }
      };
      const onError = (err) => {
        cleanupListeners();
        reject(new Error(`Chrome failed to start: ${err.message}`));
      };
      const onExit = (code) => {
        cleanupListeners();
        reject(new Error(`Chrome exited early (${code}). stderr:\n${stderr}`));
      };
      child.stderr.on("data", onData);
      child.once("error", onError);
      child.once("exit", onExit);
    });

    const debugOrigin = new URL(wsUrl);
    const listRes = await fetch(`http://${debugOrigin.host}/json/list`);
    if (!listRes.ok) {
      throw new Error(`Chrome /json/list failed with HTTP ${listRes.status}`);
    }
    const targets = await listRes.json();
    const pageTarget = targets.find((t) => t.type === "page") ?? targets[0];
    if (!pageTarget?.webSocketDebuggerUrl) {
      throw new Error(`No debuggable page target returned by Chrome: ${JSON.stringify(targets)}`);
    }

    ws = new WebSocket(pageTarget.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        ws.removeEventListener("open", onOpen);
        ws.removeEventListener("error", onError);
        ws.removeEventListener("close", onClose);
        reject(new Error("CDP WebSocket open timeout"));
      }, 10_000);
      const onOpen = () => {
        clearTimeout(timer);
        ws.removeEventListener("error", onError);
        ws.removeEventListener("close", onClose);
        resolve();
      };
      const onError = (err) => {
        clearTimeout(timer);
        ws.removeEventListener("open", onOpen);
        ws.removeEventListener("close", onClose);
        reject(err instanceof Error ? err : new Error("CDP WebSocket error during connect"));
      };
      const onClose = () => {
        clearTimeout(timer);
        ws.removeEventListener("open", onOpen);
        ws.removeEventListener("error", onError);
        reject(new Error("CDP WebSocket closed before open"));
      };
      ws.addEventListener("open", onOpen, { once: true });
      ws.addEventListener("error", onError, { once: true });
      ws.addEventListener("close", onClose, { once: true });
    });

    const cdp = new CdpSession(ws);
    return { cdp, cleanup };
  } catch (err) {
    await cleanup();
    throw err;
  }
}

function assert(cond, msg) {
  if (!cond) throw new Error(`Assertion failed: ${msg}`);
}

async function setTextareaValue(cdp, selector, value) {
  await cdp.eval(`(() => {
    const ta = document.querySelector(${JSON.stringify(selector)});
    if (!ta) throw new Error("Missing textarea: " + ${JSON.stringify(selector)});
    const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
    setter.call(ta, ${JSON.stringify(value)});
    ta.dispatchEvent(new Event('input', { bubbles: true }));
  })()`);
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const workerActor = "agent:probe-worker";

  let server = null;
  let browser = null;

  try {
    if (!args.baseUrl) {
      server = await launchTmServer(args.tmBin, args.webDir);
    }
    const baseUrl = server ? server.baseUrl : args.baseUrl;
    const token = server ? server.token : args.token;
    const tokenFragment = token ? `#token=${encodeURIComponent(token)}` : "";
    const verifyCli = (ticketId) => (server ? server.cliShow(ticketId) : null);

    browser = await launchBrowser(args.chromeBin);
    const { cdp } = browser;

    const pageErrors = [];
    const consoleErrors = [];
    const transitionCalls = [];

    await cdp.send("Page.enable");
    await cdp.send("Runtime.enable");
    await cdp.send("Network.enable");

    cdp.on("Runtime.exceptionThrown", (params) => {
      pageErrors.push(params.exceptionDetails?.text ?? JSON.stringify(params));
    });
    cdp.on("Runtime.consoleAPICalled", (params) => {
      if (params.type === "error") {
        consoleErrors.push(params.args.map((a) => a.value ?? a.description).join(" "));
      }
    });
    cdp.on("Network.requestWillBeSent", (params) => {
      const m = params.request.url.match(/\/tickets\/([^/]+)\/transition$/);
      if (params.request.method === "POST" && m) {
        transitionCalls.push({
          requestId: params.requestId,
          ticketId: decodeURIComponent(m[1]),
          body: JSON.parse(params.request.postData ?? "{}"),
          status: null,
        });
      }
    });
    cdp.on("Network.responseReceived", (params) => {
      const entry = transitionCalls.find((c) => c.requestId === params.requestId);
      if (entry) entry.status = params.response.status;
    });

    const callsFor = (ticketId) => transitionCalls.filter((c) => c.ticketId === ticketId);

    // -------------------------------------------------------------------------
    // Scenario 1: Ordinary Accept + adjacent same-actor lookalike isolation
    //             on BOTH /app/ticket/:id and /app/review
    // -------------------------------------------------------------------------
    const tAccept = await createWorkTicket(baseUrl, token, "Ordinary accept + lookalike isolation");
    const sub1 = await createAndSubmitAttempt(baseUrl, token, tAccept, "T1 Candidate A", workerActor);
    const lookalike1 = await attachLookalikeEvidence(baseUrl, token, tAccept, "T1 adjacent lookalike", workerActor);
    assert(
      sub1.review.submission.evidence.length === 1 &&
        sub1.review.submission.evidence[0].artifact === sub1.artifactId,
      `expected server /review for ${tAccept} to include only ${sub1.artifactId}`,
    );

    await cdp.send("Page.navigate", { url: `${baseUrl}/app/ticket/${tAccept}${tokenFragment}` });
    await cdp.waitFor(
      `${tAccept} TicketView submission summary`,
      `document.querySelector('[data-testid="submission-summary"]')?.textContent?.includes('T1 Candidate A')`,
    );
    const t1TicketView = await cdp.eval(`(() => ({
      subEv: document.querySelector('[data-testid="submission-evidence"]')?.textContent ?? '',
      otherEv: document.querySelector('[data-testid="other-evidence"]')?.textContent ?? '',
    }))()`);
    assert(t1TicketView.subEv.includes(sub1.artifactId), `TicketView submission-evidence missing ${sub1.artifactId}`);
    assert(!t1TicketView.subEv.includes(lookalike1), `TicketView submission-evidence leaked ${lookalike1}`);
    assert(t1TicketView.otherEv.includes(lookalike1), `TicketView other-evidence missing ${lookalike1}`);
    assert(!t1TicketView.otherEv.includes(sub1.artifactId), `TicketView other-evidence duplicated ${sub1.artifactId}`);

    await cdp.send("Page.navigate", { url: `${baseUrl}/app/review` });
    await cdp.waitFor(
      `${tAccept} ReviewView card enabled`,
      `(() => {
        const card = document.querySelector('[data-testid="review-${tAccept}"]');
        const btn = card?.querySelector('[data-testid="action-accept"]');
        return Boolean(card && card.textContent.includes('T1 Candidate A') && btn && !btn.disabled);
      })()`,
    );
    const t1ReviewEv = await cdp.eval(
      `document.querySelector('[data-testid="review-${tAccept}"] [data-testid="submission-evidence"]')?.textContent ?? ''`,
    );
    assert(t1ReviewEv.includes(sub1.artifactId), `ReviewView missing ${sub1.artifactId}`);
    assert(!t1ReviewEv.includes(lookalike1), `ReviewView leaked adjacent lookalike ${lookalike1}`);

    await cdp.eval(`document.querySelector('[data-testid="review-${tAccept}"] [data-testid="action-accept"]').click()`);
    await cdp.waitFor(
      `${tAccept} removed from ReviewView after Accept`,
      `!document.querySelector('[data-testid="review-${tAccept}"]')`,
    );
    const t1Calls = callsFor(tAccept);
    assert(t1Calls.length === 1 && t1Calls[0].status === 200, `expected 1x 200 Accept for ${tAccept}`);
    assert(
      t1Calls[0].body?.accept?.expected_submission_seq === sub1.seq,
      `expected Accept seq ${sub1.seq}, got ${JSON.stringify(t1Calls[0].body)}`,
    );
    const t1Cli = verifyCli(tAccept);
    if (t1Cli) assert(t1Cli.state === "closed", `expected CLI state closed for ${tAccept}, got ${t1Cli.state}`);

    // -------------------------------------------------------------------------
    // Scenario 2: Ordinary Send Back + blank/whitespace rejection disabled
    // -------------------------------------------------------------------------
    const tReject = await createWorkTicket(baseUrl, token, "Ordinary send back + blank guard");
    const sub2 = await createAndSubmitAttempt(baseUrl, token, tReject, "T2 Candidate A", workerActor);

    await cdp.send("Page.navigate", { url: `${baseUrl}/app/review` });
    await cdp.waitFor(
      `${tReject} ReviewView card enabled`,
      `(() => {
        const card = document.querySelector('[data-testid="review-${tReject}"]');
        const btn = card?.querySelector('[data-testid="action-reject"]');
        return Boolean(card && card.textContent.includes('T2 Candidate A') && btn && !btn.disabled);
      })()`,
    );
    await cdp.eval(`document.querySelector('[data-testid="review-${tReject}"] [data-testid="action-reject"]').click()`);
    await cdp.waitFor(
      `${tReject} Send back form open`,
      `Boolean(document.querySelector('[data-testid="review-${tReject}"] textarea'))`,
    );
    const blankDisabled = await cdp.eval(
      `Boolean(document.querySelector('[data-testid="review-${tReject}"] button[type="submit"]')?.disabled)`,
    );
    assert(blankDisabled, "Send back must be disabled when empty");

    await setTextareaValue(cdp, `[data-testid="review-${tReject}"] textarea`, "   \n\t  ");
    const whitespaceDisabled = await cdp.eval(
      `Boolean(document.querySelector('[data-testid="review-${tReject}"] button[type="submit"]')?.disabled)`,
    );
    assert(whitespaceDisabled, "Send back must be disabled when whitespace-only");

    await setTextareaValue(cdp, `[data-testid="review-${tReject}"] textarea`, "add null-input test");
    await cdp.eval(`document.querySelector('[data-testid="review-${tReject}"] button[type="submit"]').click()`);
    await cdp.waitFor(
      `${tReject} removed from ReviewView after Send back`,
      `!document.querySelector('[data-testid="review-${tReject}"]')`,
    );
    const t2Calls = callsFor(tReject);
    assert(t2Calls.length === 1 && t2Calls[0].status === 200, `expected 1x 200 Reject for ${tReject}`);
    assert(
      t2Calls[0].body?.reject?.expected_submission_seq === sub2.seq,
      `expected Reject seq ${sub2.seq}, got ${JSON.stringify(t2Calls[0].body)}`,
    );
    const t2Cli = verifyCli(tReject);
    if (t2Cli) {
      assert(t2Cli.state === "ready", `expected CLI state ready for ${tReject}, got ${t2Cli.state}`);
      assert(
        t2Cli.failures?.some((f) => f.detail === "add null-input test"),
        `expected CLI failure detail 'add null-input test' for ${tReject}`,
      );
    }

    // -------------------------------------------------------------------------
    // Scenario 3: Concurrent reject + resubmit -> stale 409 on Accept (TicketView)
    //             -> NO auto-retry -> refresh to B -> conflict alert -> retry on seq_B
    // -------------------------------------------------------------------------
    const tStaleAccept = await createWorkTicket(baseUrl, token, "Stale 409 on Accept recovery");
    const sub3A = await createAndSubmitAttempt(baseUrl, token, tStaleAccept, "T3 Candidate A", workerActor);

    await cdp.send("Page.navigate", { url: `${baseUrl}/app/ticket/${tStaleAccept}` });
    await cdp.waitFor(
      `${tStaleAccept} Candidate A enabled on TicketView`,
      `(() => {
        const sum = document.querySelector('[data-testid="submission-summary"]')?.textContent ?? '';
        const btn = document.querySelector('[data-testid="action-accept"]');
        return sum.includes('T3 Candidate A') && Boolean(btn && !btn.disabled);
      })()`,
    );

    // Concurrent reject A + resubmit B + adjacent lookalike B
    await api(baseUrl, token, "POST", `/tickets/${tStaleAccept}/transition`, {
      reject: { reason: "superseded externally", actor: "human:other", expected_submission_seq: sub3A.seq },
    });
    const sub3B = await createAndSubmitAttempt(baseUrl, token, tStaleAccept, "T3 Candidate B", workerActor);
    const lookalike3B = await attachLookalikeEvidence(baseUrl, token, tStaleAccept, "T3 lookalike B", workerActor);
    assert(sub3B.seq > sub3A.seq, `expected seq3B > seq3A`);

    // Wait for SSE stale banner; verify TicketView stayed pinned on Candidate A.
    await cdp.waitFor(
      `${tStaleAccept} review-stale-banner on TicketView`,
      `Boolean(document.querySelector('[data-testid="review-stale-banner"]'))`,
    );
    const pinned3 = await cdp.eval(`(() => ({
      summary: document.querySelector('[data-testid="submission-summary"]')?.textContent ?? '',
      evidence: document.querySelector('[data-testid="submission-evidence"]')?.textContent ?? '',
    }))()`);
    assert(pinned3.summary.includes("T3 Candidate A"), "TicketView silently swapped summary before refresh");
    assert(pinned3.evidence.includes(sub3A.artifactId), "TicketView silently swapped evidence before refresh");

    // Click Accept on stale seq_A -> expect 409, NO auto-retry, refresh to B, conflict alert!
    await cdp.eval(`document.querySelector('[data-testid="action-accept"]').click()`);
    await cdp.waitFor(
      `${tStaleAccept} review-conflict alert and Candidate B loaded`,
      `(() => {
        const alert = document.querySelector('[data-testid="review-conflict"]');
        const summary = document.querySelector('[data-testid="submission-summary"]')?.textContent ?? '';
        return Boolean(alert && summary.includes('T3 Candidate B'));
      })()`,
    );
    await new Promise((r) => setTimeout(r, 250));
    let t3Calls = callsFor(tStaleAccept);
    assert(t3Calls.length === 1, `stale Accept must NOT auto-retry; got ${t3Calls.length} POSTs`);
    assert(t3Calls[0].status === 409, `expected 409 on stale Accept, got ${t3Calls[0].status}`);
    assert(t3Calls[0].body?.accept?.expected_submission_seq === sub3A.seq, "stale Accept sent wrong seq");

    const refreshed3 = await cdp.eval(`(() => ({
      alertRole: document.querySelector('[data-testid="review-conflict"]')?.getAttribute('role'),
      subEv: document.querySelector('[data-testid="submission-evidence"]')?.textContent ?? '',
      otherEv: document.querySelector('[data-testid="other-evidence"]')?.textContent ?? '',
    }))()`);
    assert(refreshed3.alertRole === "alert", "review-conflict must have role=alert");
    assert(refreshed3.subEv.includes(sub3B.artifactId), `refreshed TicketView missing ${sub3B.artifactId}`);
    assert(!refreshed3.subEv.includes(sub3A.artifactId), `refreshed TicketView leaked old ${sub3A.artifactId}`);
    assert(!refreshed3.subEv.includes(lookalike3B), `refreshed TicketView leaked lookalike ${lookalike3B}`);
    assert(refreshed3.otherEv.includes(sub3A.artifactId) && refreshed3.otherEv.includes(lookalike3B),
      "other-evidence should hold historical A and lookalike B");

    // Ordinary retry Accept on B succeeds with seq_B!
    await cdp.eval(`document.querySelector('[data-testid="action-accept"]').click()`);
    await cdp.waitFor(
      `${tStaleAccept} closed on TicketView after retry Accept`,
      `!document.querySelector('[data-testid="action-accept"]')`,
    );
    t3Calls = callsFor(tStaleAccept);
    assert(t3Calls.length === 2 && t3Calls[1].status === 200, `expected 200 on retry Accept for ${tStaleAccept}`);
    assert(t3Calls[1].body?.accept?.expected_submission_seq === sub3B.seq, "retry Accept sent wrong seq");
    const t3Cli = verifyCli(tStaleAccept);
    if (t3Cli) assert(t3Cli.state === "closed", `expected CLI state closed for ${tStaleAccept}, got ${t3Cli.state}`);

    // -------------------------------------------------------------------------
    // Scenario 4: Concurrent reject + resubmit while Send Back form is open (ReviewView)
    //             -> stale 409 on Send Back -> NO auto-retry -> refresh to B, clear draft,
    //             conflict alert -> ordinary retry Send Back on seq_B (`ready` + new reason in CLI)
    // -------------------------------------------------------------------------
    const tStaleReject = await createWorkTicket(baseUrl, token, "Stale 409 on open Send Back recovery");
    const sub4A = await createAndSubmitAttempt(baseUrl, token, tStaleReject, "T4 Candidate A", workerActor);

    await cdp.send("Page.navigate", { url: `${baseUrl}/app/review` });
    await cdp.waitFor(
      `${tStaleReject} ReviewView card A enabled`,
      `(() => {
        const card = document.querySelector('[data-testid="review-${tStaleReject}"]');
        const btn = card?.querySelector('[data-testid="action-reject"]');
        return Boolean(card && card.textContent.includes('T4 Candidate A') && btn && !btn.disabled);
      })()`,
    );

    await cdp.eval(`document.querySelector('[data-testid="review-${tStaleReject}"] [data-testid="action-reject"]').click()`);
    await cdp.waitFor(
      `${tStaleReject} Send back form open`,
      `Boolean(document.querySelector('[data-testid="review-${tStaleReject}"] textarea'))`,
    );
    await setTextareaValue(cdp, `[data-testid="review-${tStaleReject}"] textarea`, "Stale draft for T4 A");

    // Concurrent reject A + resubmit B + lookalike B
    await api(baseUrl, token, "POST", `/tickets/${tStaleReject}/transition`, {
      reject: { reason: "other reviewer sent back A", actor: "human:other", expected_submission_seq: sub4A.seq },
    });
    const sub4B = await createAndSubmitAttempt(baseUrl, token, tStaleReject, "T4 Candidate B", workerActor);
    const lookalike4B = await attachLookalikeEvidence(baseUrl, token, tStaleReject, "T4 lookalike B", workerActor);
    assert(sub4B.seq > sub4A.seq, `expected seq4B > seq4A`);

    await cdp.waitFor(
      `${tStaleReject} review-stale-banner visible with pinned draft`,
      `Boolean(document.querySelector('[data-testid="review-${tStaleReject}"] [data-testid="review-stale-banner"]'))`,
    );
    const pinned4 = await cdp.eval(`(() => {
      const card = document.querySelector('[data-testid="review-${tStaleReject}"]');
      return {
        summary: card?.querySelector('[data-testid="submission-summary"]')?.textContent ?? '',
        evidence: card?.querySelector('[data-testid="submission-evidence"]')?.textContent ?? '',
        draft: card?.querySelector('textarea')?.value ?? '',
      };
    })()`);
    assert(pinned4.summary.includes("T4 Candidate A"), "ReviewView silently swapped summary while draft open");
    assert(pinned4.evidence.includes(sub4A.artifactId), "ReviewView silently swapped evidence while draft open");
    assert(pinned4.draft === "Stale draft for T4 A", "open Send Back draft was dropped during flicker");

    // Submit stale draft on seq_A -> expect 409, NO auto-retry, refresh to B, clear draft, conflict alert!
    await cdp.eval(`document.querySelector('[data-testid="review-${tStaleReject}"] button[type="submit"]').click()`);
    await cdp.waitFor(
      `${tStaleReject} review-conflict alert and Candidate B loaded`,
      `(() => {
        const card = document.querySelector('[data-testid="review-${tStaleReject}"]');
        const alert = card?.querySelector('[data-testid="review-conflict"]');
        const summary = card?.querySelector('[data-testid="submission-summary"]')?.textContent ?? '';
        return Boolean(alert && summary.includes('T4 Candidate B'));
      })()`,
    );
    await new Promise((r) => setTimeout(r, 250));
    let t4Calls = callsFor(tStaleReject);
    assert(t4Calls.length === 1, `stale Send Back must NOT auto-retry; got ${t4Calls.length} POSTs`);
    assert(t4Calls[0].status === 409, `expected 409 on stale Send Back, got ${t4Calls[0].status}`);
    assert(t4Calls[0].body?.reject?.expected_submission_seq === sub4A.seq, "stale Send Back sent wrong seq");

    const refreshed4 = await cdp.eval(`(() => {
      const card = document.querySelector('[data-testid="review-${tStaleReject}"]');
      return {
        alertRole: card?.querySelector('[data-testid="review-conflict"]')?.getAttribute('role'),
        subEv: card?.querySelector('[data-testid="submission-evidence"]')?.textContent ?? '',
        hasTextarea: Boolean(card?.querySelector('textarea')),
      };
    })()`);
    assert(refreshed4.alertRole === "alert", "review-conflict must have role=alert");
    assert(refreshed4.subEv.includes(sub4B.artifactId), `refreshed card missing ${sub4B.artifactId}`);
    assert(!refreshed4.subEv.includes(sub4A.artifactId), `refreshed card leaked old ${sub4A.artifactId}`);
    assert(!refreshed4.subEv.includes(lookalike4B), `refreshed card leaked lookalike ${lookalike4B}`);
    assert(!refreshed4.hasTextarea, "stale Send Back form must close and clear on 409");

    // Re-open Reject form (confirm empty!), type new reason for B, submit -> 200 with seq_B!
    await cdp.eval(`document.querySelector('[data-testid="review-${tStaleReject}"] [data-testid="action-reject"]').click()`);
    await cdp.waitFor(
      `${tStaleReject} fresh Send back form open`,
      `Boolean(document.querySelector('[data-testid="review-${tStaleReject}"] textarea'))`,
    );
    const freshDraftValue = await cdp.eval(
      `document.querySelector('[data-testid="review-${tStaleReject}"] textarea')?.value ?? ''`,
    );
    assert(freshDraftValue === "", `expected cleared Send Back draft, got ${JSON.stringify(freshDraftValue)}`);

    await setTextareaValue(cdp, `[data-testid="review-${tStaleReject}"] textarea`, "fresh feedback for B");
    await cdp.eval(`document.querySelector('[data-testid="review-${tStaleReject}"] button[type="submit"]').click()`);
    await cdp.waitFor(
      `${tStaleReject} removed from ReviewView after retry Send back`,
      `!document.querySelector('[data-testid="review-${tStaleReject}"]')`,
    );
    t4Calls = callsFor(tStaleReject);
    assert(t4Calls.length === 2 && t4Calls[1].status === 200, `expected 200 on retry Send Back for ${tStaleReject}`);
    assert(t4Calls[1].body?.reject?.expected_submission_seq === sub4B.seq, "retry Send Back sent wrong seq");
    const t4Cli = verifyCli(tStaleReject);
    if (t4Cli) {
      assert(t4Cli.state === "ready", `expected CLI state ready for ${tStaleReject}, got ${t4Cli.state}`);
      assert(
        t4Cli.failures?.some((f) => f.detail === "fresh feedback for B"),
        `expected CLI failure detail 'fresh feedback for B' for ${tStaleReject}`,
      );
    }

    // -------------------------------------------------------------------------
    // Verify zero unexpected browser errors
    // -------------------------------------------------------------------------
    const unexpectedConsoleErrors = consoleErrors.filter((line) => !line.includes("409"));
    assert(pageErrors.length === 0, `unexpected page errors: ${pageErrors.join("; ")}`);
    assert(
      unexpectedConsoleErrors.length === 0,
      `unexpected console errors: ${unexpectedConsoleErrors.join("; ")}`,
    );

    console.log(
      JSON.stringify(
        {
          ok: true,
          scenarios: {
            ordinaryAcceptAndLookalikeIsolation: {
              ticketId: tAccept,
              seq: sub1.seq,
              artifact: sub1.artifactId,
              lookalikeExcluded: lookalike1,
              statuses: t1Calls.map((c) => c.status),
              cliState: t1Cli?.state ?? "skipped",
            },
            ordinarySendBackAndBlankGuard: {
              ticketId: tReject,
              seq: sub2.seq,
              statuses: t2Calls.map((c) => c.status),
              cliState: t2Cli?.state ?? "skipped",
              cliReason: "add null-input test",
            },
            stale409AcceptAndRetry: {
              ticketId: tStaleAccept,
              seqA: sub3A.seq,
              seqB: sub3B.seq,
              lookalikeExcluded: lookalike3B,
              statuses: t3Calls.map((c) => c.status),
              cliState: t3Cli?.state ?? "skipped",
            },
            stale409OpenSendBackAndRetry: {
              ticketId: tStaleReject,
              seqA: sub4A.seq,
              seqB: sub4B.seq,
              lookalikeExcluded: lookalike4B,
              statuses: t4Calls.map((c) => c.status),
              cliState: t4Cli?.state ?? "skipped",
              cliReason: "fresh feedback for B",
            },
          },
          pageErrors: pageErrors.length,
          unexpectedConsoleErrors: unexpectedConsoleErrors.length,
        },
        null,
        2,
      ),
    );
  } finally {
    if (browser) await browser.cleanup();
    if (server) await server.cleanup();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
