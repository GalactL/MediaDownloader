"use strict";

const lib = globalThis.MDLib;
const FORWARDED_TYPES = new Set(["probe", "download", "cancel", "doctor", "openFolder", "pickFolder"]);

// Active download jobs keyed by jobId, plus per-tab lookup for cancellation and cleanup.
const activeJobs = new Map(); // jobId -> { jobId, tabId, clientId, config, ws, reconnectTimer, reconnect }
const tabActiveJob = new Map(); // tabId -> jobId
const activeProbes = new Map(); // tabId -> { clientId, controller }

function sendToTab(tabId, message) {
  browser.tabs.sendMessage(tabId, { kind: "host", message }).catch(() => {});
}

async function loadBackendConfig() {
  let stored = {};
  try {
    stored = (await browser.storage.local.get(["backendUrl", "localToken"])) || {};
  } catch {
    stored = {};
  }
  const rawUrl = typeof stored.backendUrl === "string" && stored.backendUrl.trim()
    ? stored.backendUrl.trim()
    : lib.DEFAULT_BACKEND_URL;
  const backend = lib.validateBackendUrl(rawUrl);
  if (!backend.ok) return { ok: false, code: backend.code };

  const localToken = typeof stored.localToken === "string" ? stored.localToken.trim() : "";
  if (backend.isLoopback && !localToken) return { ok: false, code: "missing_token" };

  return { ok: true, backend, localToken };
}

async function httpRequest(config, method, path, body, signal) {
  const hasBody = body !== undefined;
  const headers = lib.buildHttpHeaders(config.backend, config.localToken, hasBody);
  const url = config.backend.httpBase + path;
  const init = { method, headers };
  if (hasBody) init.body = JSON.stringify(body);
  if (signal) init.signal = signal;

  let response;
  try {
    response = await fetch(url, init);
  } catch (err) {
    if (err && err.name === "AbortError") return { ok: false, code: "cancelled" };
    return { ok: false, code: "daemon_unreachable" };
  }

  let data = null;
  try {
    data = await response.json();
  } catch {
    data = null;
  }

  if (!response.ok) return { ok: false, code: lib.mapHttpErrorCode(response.status, data) };
  return { ok: true, status: response.status, data };
}

function cleanupJob(jobId) {
  const job = activeJobs.get(jobId);
  if (!job) return;
  lib.reconnectOnStop(job.reconnect);
  if (job.reconnectTimer !== null) {
    clearTimeout(job.reconnectTimer);
    job.reconnectTimer = null;
  }
  if (job.ws) {
    const ws = job.ws;
    job.ws = null;
    try { ws.close(); } catch {}
  }
  activeJobs.delete(jobId);
  if (tabActiveJob.get(job.tabId) === jobId) tabActiveJob.delete(job.tabId);
}

function scheduleReconnect(job) {
  if (!activeJobs.has(job.jobId)) return;
  const decision = lib.reconnectOnClose(job.reconnect);
  if (decision.shouldReconnect) {
    job.reconnectTimer = setTimeout(() => {
      job.reconnectTimer = null;
      connectJobSocket(job);
    }, decision.delayMs);
    return;
  }
  if (decision.exhausted) {
    const { tabId, clientId } = job;
    cleanupJob(job.jobId);
    sendToTab(tabId, { type: "error", id: clientId, code: "daemon_unreachable" });
  }
}

function connectJobSocket(job) {
  if (!activeJobs.has(job.jobId) || job.reconnect.stopped || job.reconnect.terminal) return;
  let wsUrl;
  try {
    wsUrl = lib.buildWebSocketUrl(
      job.config.backend,
      "/ws/jobs/" + encodeURIComponent(job.jobId),
      job.config.localToken,
    );
  } catch {
    const { tabId, clientId } = job;
    cleanupJob(job.jobId);
    sendToTab(tabId, { type: "error", id: clientId, code: "invalid_backend_url" });
    return;
  }

  let ws;
  try {
    ws = new WebSocket(wsUrl);
  } catch {
    scheduleReconnect(job);
    return;
  }

  job.ws = ws;
  ws.onopen = () => {
    lib.reconnectOnOpen(job.reconnect);
  };
  ws.onmessage = (event) => {
    let frame;
    try {
      frame = JSON.parse(event.data);
    } catch {
      return;
    }
    const mapped = lib.mapJobEvent(frame, job.clientId);
    if (!mapped) return;
    if (lib.isTerminalJobEvent(mapped)) {
      lib.reconnectOnTerminal(job.reconnect);
      cleanupJob(job.jobId);
    }
    sendToTab(job.tabId, mapped);
  };
  ws.onerror = () => {};
  ws.onclose = () => {
    if (job.ws === ws) job.ws = null;
    scheduleReconnect(job);
  };
}

async function handleProbe(tabId, clientId, payload) {
  const prev = activeProbes.get(tabId);
  if (prev) {
    activeProbes.delete(tabId);
    prev.controller.abort();
  }
  const controller = new AbortController();
  const entry = { clientId, controller };
  activeProbes.set(tabId, entry);

  const config = await loadBackendConfig();
  if (!config.ok) {
    if (activeProbes.get(tabId) === entry) activeProbes.delete(tabId);
    sendToTab(tabId, { type: "error", id: clientId, code: config.code });
    return;
  }

  const body = { url: payload.url };
  if (typeof payload.cookiesFromBrowser === "string") body.cookiesFromBrowser = payload.cookiesFromBrowser;

  const res = await httpRequest(config, "POST", "/probe", body, controller.signal);
  if (activeProbes.get(tabId) === entry) activeProbes.delete(tabId);

  if (!res.ok) {
    sendToTab(tabId, { type: "error", id: clientId, code: res.code });
    return;
  }
  sendToTab(tabId, { type: "probe", id: clientId, data: res.data });
}

async function handleDoctor(tabId, clientId) {
  const config = await loadBackendConfig();
  if (!config.ok) {
    sendToTab(tabId, { type: "error", id: clientId, code: config.code });
    return;
  }

  const res = await httpRequest(config, "GET", "/doctor");
  if (!res.ok) {
    sendToTab(tabId, { type: "error", id: clientId, code: res.code });
    return;
  }
  sendToTab(tabId, {
    type: "doctor",
    id: clientId,
    ok: Boolean(res.data && res.data.ok),
    tools: res.data && res.data.tools,
    logs: Array.isArray(res.data && res.data.logs) ? res.data.logs : [],
  });
}

async function handleDownload(tabId, clientId, payload) {
  const config = await loadBackendConfig();
  if (!config.ok) {
    sendToTab(tabId, { type: "error", id: clientId, code: config.code });
    return;
  }

  const body = lib.mapDownloadToJobBody(payload);
  const res = await httpRequest(config, "POST", "/jobs", body);
  if (!res.ok) {
    sendToTab(tabId, { type: "error", id: clientId, code: res.code });
    return;
  }

  const jobId = res.data && typeof res.data.jobId === "string" ? res.data.jobId : "";
  if (!jobId) {
    sendToTab(tabId, { type: "error", id: clientId, code: "generic" });
    return;
  }

  const job = {
    jobId,
    tabId,
    clientId,
    config,
    ws: null,
    reconnectTimer: null,
    reconnect: lib.createReconnectState(),
  };
  activeJobs.set(jobId, job);
  tabActiveJob.set(tabId, jobId);
  connectJobSocket(job);
}

async function handleCancel(tabId, payload) {
  const probe = activeProbes.get(tabId);
  if (probe) {
    activeProbes.delete(tabId);
    probe.controller.abort();
  }

  const jobId = (payload && typeof payload.jobId === "string" && payload.jobId) || tabActiveJob.get(tabId);
  if (!jobId) return;

  const job = activeJobs.get(jobId);
  const config = job ? job.config : await loadBackendConfig();
  if (!config || !config.ok) {
    if (job) {
      const cid = job.clientId;
      cleanupJob(jobId);
      sendToTab(tabId, { type: "error", id: cid, code: (config && config.code) || "cancelled" });
    }
    return;
  }

  const res = await httpRequest(config, "DELETE", "/jobs/" + encodeURIComponent(jobId));
  if (!res.ok && job) {
    const cid = job.clientId;
    cleanupJob(jobId);
    sendToTab(tabId, { type: "error", id: cid, code: res.code === "job_not_found" ? "cancelled" : res.code });
  }
}

browser.runtime.onMessage.addListener((request, sender) => {
  const payload = request && request.payload;
  if (!sender.tab || !payload || !FORWARDED_TYPES.has(payload.type)) return;
  const tabId = sender.tab.id;
  const clientId = String(request.id);

  switch (payload.type) {
    case "probe":
      void handleProbe(tabId, clientId, payload);
      break;
    case "doctor":
      void handleDoctor(tabId, clientId);
      break;
    case "download":
      void handleDownload(tabId, clientId, payload);
      break;
    case "cancel":
      void handleCancel(tabId, payload);
      break;
    case "pickFolder":
      sendToTab(tabId, { type: "error", id: clientId, code: "pick_unsupported" });
      break;
    case "openFolder":
      sendToTab(tabId, { type: "error", id: clientId, code: "open_unsupported" });
      break;
  }
});

browser.tabs.onRemoved.addListener((tabId) => {
  const probe = activeProbes.get(tabId);
  if (probe) {
    activeProbes.delete(tabId);
    probe.controller.abort();
  }
  const jobId = tabActiveJob.get(tabId);
  if (jobId) cleanupJob(jobId);
});

// Toolbar icon: toggles the box of the current tab (ignored where no content script runs).
browser.browserAction.onClicked.addListener((tab) => {
  browser.tabs.sendMessage(tab.id, { kind: "toggle" }).catch(() => {});
});
