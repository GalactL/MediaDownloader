"use strict";
// Pure helpers shared by content.js (browser) and test/lib.test.js (Node).
(function (root) {
  const i18n = typeof module !== "undefined" && module.exports ? require("./i18n.js") : root.MDI18n;
  const YOUTUBE_HOST = /^(?:[a-z0-9-]+\.)*youtube\.com$/i;

  // "90", "1:30" or "1:02:03" -> seconds; "" -> null; invalid -> NaN.
  function parseTime(text) {
    const value = String(text ?? "").trim();
    if (value === "") return null;
    if (!/^\d+(?:\.\d+)?(?::\d{1,2}(?:\.\d+)?){0,2}$/.test(value)) return NaN;
    return value.split(":").reduce((total, part) => total * 60 + Number(part), 0);
  }

  // Same rules as the host: both or none, end > start. Returns a catalogue key (error.*) or "".
  function validateRange(start, end) {
    if (Number.isNaN(start) || Number.isNaN(end)) return "error.timeInvalid";
    if ((start === null) !== (end === null)) return "error.rangeTogether";
    if (start !== null && end <= start) return "error.rangeOrder";
    return "";
  }

  const MAX_SIZE_MB = 20; // Discord

  // "" -> null (no limit asked); number in ]0, 20] -> number; invalid -> NaN.
  function parseMaxSize(text) {
    const value = String(text ?? "").trim().replace(",", ".");
    if (value === "") return null;
    const number = /^\d+(?:\.\d+)?$/.test(value) ? Number(value) : NaN;
    return number > 0 && number <= MAX_SIZE_MB ? number : NaN;
  }

  function buildDownloadRequest({ url, quality, maxSizeMb, start, end, name, outputDirectory, lowResources }) {
    const request = { type: "download", url };
    if (lowResources === true) request.lowResources = true; // absent = unchanged engine behaviour
    if (typeof outputDirectory === "string" && outputDirectory.trim()) request.outputDirectory = outputDirectory.trim();
    if (name && name.trim()) request.title = name.trim(); // empty -> the engine keeps the video title
    if (quality && quality !== "best") request.quality = String(quality);
    if (maxSizeMb !== null && maxSizeMb !== undefined) request.maxSizeMb = maxSizeMb;
    if (start !== null && start !== undefined) {
      request.startTime = start;
      request.endTime = end;
    }
    return request;
  }

  // language: "auto" (browser language) or a supported code; lowResources: also reduces animations and background work.
  const DEFAULT_SETTINGS = { outputDirectory: "", theme: "dark", buttonMode: "page", language: "auto", lowResources: false };

  function normalizeSettings(raw) {
    const r = raw && typeof raw === "object" ? raw : {};
    return {
      outputDirectory: typeof r.outputDirectory === "string" ? r.outputDirectory.trim() : DEFAULT_SETTINGS.outputDirectory,
      theme: r.theme === "light" ? "light" : DEFAULT_SETTINGS.theme,
      buttonMode: r.buttonMode === "icon" ? "icon" : DEFAULT_SETTINGS.buttonMode,
      language: i18n.LANGUAGES.includes(r.language) ? r.language : DEFAULT_SETTINGS.language,
      lowResources: r.lowResources === true,
    };
  }

  // Animations are reduced when the user saved the resource-saving option or the system asks for reduced motion.
  function isCalm(settings, prefersReducedMotion) {
    return prefersReducedMotion === true || (!!settings && settings.lowResources === true);
  }

  // "" = engine default folder. Otherwise an absolute path (drive, UNC or POSIX). Returns a catalogue key or "".
  function validateOutputDirectory(text) {
    const value = String(text ?? "").trim();
    if (value === "") return "";
    const bad = "error.absolutePath";
    if (/[\u0000-\u001f\u007f]/.test(value)) return bad;
    if (value.startsWith("/") && !value.startsWith("//")) return "";
    const drive = /^[A-Za-z]:[\\/]/.test(value);
    const unc = /^\\\\[^\\/]+[\\/][^\\/]+/.test(value);
    if (!drive && !unc) return bad;
    return /[<>"|?*]/.test(drive ? value.slice(2) : value) ? bad : "";
  }

  // Same folder, ignoring trailing separators; Windows-looking paths (drive, UNC) also ignore case and / vs \\.
  function sameFolder(a, b) {
    const norm = (p) => {
      const t = String(p ?? "").trim();
      const win = /^[A-Za-z]:[\\/]|^\\\\/.test(t);
      const s = (win ? t.replace(/\//g, "\\").toLowerCase() : t).replace(/[\\/]+$/, "");
      return win ? s : s || t.slice(0, 1);
    };
    return norm(a) === norm(b);
  }

  function qualityOptions(heights, language) {
    const list = Array.isArray(heights) ? heights.filter((h) => Number.isInteger(h) && h > 0) : [];
    const unique = [...new Set(list)].sort((a, b) => b - a);
    // 2K and 4K are always offered; the engine falls back to the best available height.
    const all = [...new Set([...unique, 2160, 1440])].sort((a, b) => b - a);
    const labels = { 2160: "4K (2160p)", 1440: "2K (1440p)" };
    return [{ value: "best", label: i18n.translate(language, "quality.best") }].concat(
      all.map((h) => ({ value: String(h), label: labels[h] || h + "p" })));
  }

  // 75 -> "00:01:15" (placeholder example of a time field); invalid or <= 0 -> "00:00:00".
  function timecode(seconds) {
    const total = Math.max(0, Math.round(Number(seconds)) || 0);
    return [Math.floor(total / 3600), Math.floor((total % 3600) / 60), total % 60].map((n) => String(n).padStart(2, "0")).join(":");
  }

  // Engine/host error code -> catalogue key. Engine messages relay raw yt-dlp output, so only the code is ever shown.
  function errorKey(code) {
    const key = "error." + code;
    return i18n.hasKey(key) ? key : "error.generic";
  }

  // Page of the latest release, linked from the "host not installed" notice.
  const INSTALL_URL = "https://github.com/GalactL/MediaDownloader/releases/latest";

  // Non-YouTube sites: host, and the path of a post page (its match is also the canonical page URL). Unknown hosts: every page counts.
  const SITES = [
    { host: /^(?:[a-z0-9-]+\.)*(?:x|twitter)\.com$/i, post: /^\/[^/]+\/status\/\d+/ },
    { host: /^(?:[a-z0-9-]+\.)*tiktok\.com$/i, post: /^\/@[^/]+\/video\/\d+/ },
    { host: /^(?:[a-z0-9-]+\.)*instagram\.com$/i, post: /^\/(?:[^/]+\/)?(?:reel|p)\/[^/]+/ },
  ];
  const siteOf = (url) => SITES.find((site) => site.host.test(url.hostname));

  // YouTube and the other supported sites: pages that are not videos (home, search, profile...) get no button. Whether a post really holds a video is the adapter's DOM check.
  function isVideoPage(href) {
    let url;
    try { url = new URL(href); } catch { return false; }
    if (!/^https?:$/.test(url.protocol)) return false;
    if (url.hostname.toLowerCase() === "youtu.be") return url.pathname.length > 1;
    const site = siteOf(url);
    if (site) return site.post.test(url.pathname);
    if (!YOUTUBE_HOST.test(url.hostname)) return true;
    return (url.pathname === "/watch" && url.searchParams.has("v")) || /^\/(?:shorts|live)\/[^/]+/.test(url.pathname);
  }

  // The page URL (never a stream URL). YouTube: drops list=/index= so a playlist context never leaks. Other sites: the post path only (no tracking query, no /photo/1 suffix).
  function canonicalUrl(href) {
    let url;
    try { url = new URL(href); } catch { return href; }
    if (url.pathname === "/watch" && YOUTUBE_HOST.test(url.hostname) && url.searchParams.has("v"))
      return url.origin + "/watch?v=" + encodeURIComponent(url.searchParams.get("v"));
    const site = siteOf(url);
    const post = site && site.post.exec(url.pathname);
    return post ? url.origin + post[0] : href;
  }

  // Phase name from a `progress` or `phase` event (stage + optional pass). Unknown stages from a newer engine -> generic label.
  function phaseLabel(language, stage, pass) {
    if (stage === "encode" && pass) return i18n.translate(language, "phase.encodePass", { pass });
    const key = "phase." + stage;
    return i18n.translate(language, i18n.hasKey(key) ? key : "phase.working");
  }

  // One monotonic bar for the whole job. The engine's download percent covers 0-100 of the download; with a size
  // limit the download takes the first 40 % of the bar and the two encode passes the rest.
  function overallPercent(stage, percent, hasEncode) {
    const p = Math.min(100, Math.max(0, Number(percent)));
    if (stage === "download") return hasEncode ? p * 0.4 : p;
    if (stage === "encode") return 40 + p * 0.6;
    return null;
  }

  // -> { text, percent }; percent null = indeterminate bar (no number available for this phase).
  function progressView(language, { stage, percent, pass }, hasEncode) {
    const phase = phaseLabel(language, stage, pass);
    const overall = percent === undefined || percent === null || !Number.isFinite(Number(percent)) ? null : overallPercent(stage, percent, hasEncode);
    if (overall === null) return { text: i18n.translate(language, "progress.noPercent", { phase }), percent: null };
    return { text: i18n.translate(language, "progress.withPercent", { phase, percent: Math.round(overall) }), percent: overall };
  }

  const DEFAULT_BACKEND_URL = "http://127.0.0.1:48791";
  const TERMINAL_JOB_EVENTS = new Set(["completed", "error"]);

  // Strict transport guard: allows http://127.0.0.1 (loopback) and https:// remote hosts;
  // rejects any non-loopback http:// URL, embedded credentials, query strings, or fragments.
  function validateBackendUrl(raw) {
    const text = String(raw ?? "").trim();
    if (!text) return { ok: false, code: "invalid_backend_url" };
    let url;
    try { url = new URL(text); } catch { return { ok: false, code: "invalid_backend_url" }; }
    if (url.username || url.password || url.search || url.hash) return { ok: false, code: "invalid_backend_url" };
    if (url.protocol !== "http:" && url.protocol !== "https:") return { ok: false, code: "invalid_backend_url" };
    const isLoopback = url.hostname === "127.0.0.1";
    if (url.protocol === "http:" && !isLoopback) return { ok: false, code: "insecure_backend_url" };
    const basePath = url.pathname.replace(/\/+$/, "");
    const httpBase = url.origin + basePath;
    const wsBase = (url.protocol === "https:" ? "wss:" : "ws:") + "//" + url.host + basePath;
    return { ok: true, httpBase, wsBase, isLoopback, protocol: url.protocol, hostname: url.hostname, port: url.port };
  }

  // Token isolation: localToken is ONLY attached to 127.0.0.1 loopback requests.
  function buildHttpHeaders(backend, localToken, hasJsonBody) {
    const headers = {};
    if (hasJsonBody) headers["Content-Type"] = "application/json";
    const token = typeof localToken === "string" ? localToken.trim() : "";
    if (backend && backend.ok && backend.isLoopback && token) headers["Authorization"] = "Bearer " + token;
    return headers;
  }

  // Token isolation: ?token= is ONLY appended to 127.0.0.1 loopback WebSocket URLs.
  function buildWebSocketUrl(backend, path, localToken) {
    if (!backend || !backend.ok) throw new Error("Invalid backend configuration");
    const suffix = String(path || "").startsWith("/") ? String(path) : "/" + String(path || "");
    const base = backend.wsBase + suffix;
    const token = typeof localToken === "string" ? localToken.trim() : "";
    if (!backend.isLoopback || !token) return base;
    const sep = base.includes("?") ? "&" : "?";
    return base + sep + "token=" + encodeURIComponent(token);
  }

  // Maps an extension download message to the Rust HTTP daemon's POST /jobs body.
  function mapDownloadToJobBody(payload) {
    const p = payload && typeof payload === "object" ? payload : {};
    const body = { url: String(p.url || "") };
    const outputDir = typeof p.outputDir === "string" ? p.outputDir.trim()
      : typeof p.outputDirectory === "string" ? p.outputDirectory.trim() : "";
    if (outputDir) body.outputDir = outputDir;
    if (p.quality && p.quality !== "best") body.quality = String(p.quality);
    if (typeof p.format === "string" && p.format.trim()) body.format = p.format.trim();
    if (typeof p.title === "string" && p.title.trim()) body.title = p.title.trim();
    if (p.discord === true) body.discord = true;
    if (p.maxSizeMb !== null && p.maxSizeMb !== undefined) body.maxSizeMb = Number(p.maxSizeMb);
    else if (p.discord === true) body.maxSizeMb = MAX_SIZE_MB;
    if (p.startTime !== null && p.startTime !== undefined) body.startTime = Number(p.startTime);
    if (p.endTime !== null && p.endTime !== undefined) body.endTime = Number(p.endTime);
    if (typeof p.cookiesFromBrowser === "string") body.cookiesFromBrowser = p.cookiesFromBrowser;
    if (p.overwrite === true) body.overwrite = true;
    if (p.lowResources === true) body.lowResources = true;
    return body;
  }

  // Maps an HTTP error status + optional JSON error envelope to an extension error code.
  function mapHttpErrorCode(status, body) {
    const code = body && body.error && typeof body.error.code === "string" ? body.error.code.trim() : "";
    if (code) return code;
    if (status === 401 || status === 403) return "unauthorized";
    if (status === 404) return "job_not_found";
    if (status === 400) return "invalid_arguments";
    if (status === 413) return "message_too_large";
    if (status === 429) return "too_many_requests";
    if (status === 503) return "tool_missing";
    if (status === 504) return "timeout";
    return "generic";
  }

  function isTerminalJobEvent(event) {
    return !!(event && TERMINAL_JOB_EVENTS.has(event.type));
  }

  // Maps a daemon WebSocket JobEvent frame to the content-script host message contract.
  function mapJobEvent(frame, clientId) {
    if (!frame || typeof frame !== "object" || typeof frame.type !== "string") return null;
    const id = String(clientId);
    const jobId = typeof frame.jobId === "string" ? frame.jobId : undefined;
    switch (frame.type) {
      case "started":
        return { type: "started", id, jobId, outputDirectory: String(frame.outputDirectory || "") };
      case "phase":
        return { type: "phase", id, jobId, stage: String(frame.stage || "") };
      case "progress": {
        const msg = { type: "progress", id, jobId, stage: String(frame.stage || ""), percent: Number(frame.percent) };
        if (frame.pass !== undefined && frame.pass !== null) msg.pass = Number(frame.pass);
        return msg;
      }
      case "encodingPlan":
        return { type: "encodingPlan", id, jobId, durationSeconds: Number(frame.durationSeconds), videoKbps: Number(frame.videoKbps), audioKbps: Number(frame.audioKbps) };
      case "log":
        return { type: "log", id, jobId, level: String(frame.level || "info"), message: String(frame.message || "") };
      case "completed":
        return { type: "completed", id, jobId, path: String(frame.path || ""), bytes: Number(frame.bytes || 0) };
      case "error":
        return { type: "error", id, jobId, code: String(frame.code || "generic") };
      default:
        return null;
    }
  }

  // Exponential backoff reconnection state for an active job WebSocket.
  function createReconnectState(options) {
    const opts = options && typeof options === "object" ? options : {};
    return {
      attempt: 0,
      baseDelayMs: Number(opts.baseDelayMs) > 0 ? Number(opts.baseDelayMs) : 500,
      maxDelayMs: Number(opts.maxDelayMs) > 0 ? Number(opts.maxDelayMs) : 10000,
      maxAttempts: Number(opts.maxAttempts) >= 0 ? Number(opts.maxAttempts) : 10,
      stopped: false,
      terminal: false,
    };
  }

  function reconnectOnOpen(state) {
    state.attempt = 0;
  }

  function reconnectOnTerminal(state) {
    state.terminal = true;
    state.stopped = true;
  }

  function reconnectOnStop(state) {
    state.stopped = true;
  }

  function reconnectOnClose(state) {
    if (!state || state.stopped || state.terminal) return { shouldReconnect: false, exhausted: false, delayMs: 0 };
    if (state.attempt >= state.maxAttempts) {
      state.stopped = true;
      return { shouldReconnect: false, exhausted: true, delayMs: 0 };
    }
    const delayMs = Math.min(state.maxDelayMs, state.baseDelayMs * Math.pow(2, state.attempt));
    state.attempt += 1;
    return { shouldReconnect: true, exhausted: false, delayMs };
  }

  const api = {
    timecode, parseTime, validateRange, parseMaxSize, buildDownloadRequest, qualityOptions, errorKey, INSTALL_URL,
    DEFAULT_SETTINGS, normalizeSettings, isCalm, validateOutputDirectory, sameFolder, MAX_SIZE_MB, isVideoPage,
    canonicalUrl, phaseLabel, overallPercent, progressView,
    DEFAULT_BACKEND_URL, validateBackendUrl, buildHttpHeaders, buildWebSocketUrl, mapDownloadToJobBody,
    mapHttpErrorCode, isTerminalJobEvent, mapJobEvent, createReconnectState, reconnectOnOpen, reconnectOnTerminal,
    reconnectOnStop, reconnectOnClose,
  };
  if (typeof module !== "undefined" && module.exports) module.exports = api;
  else root.MDLib = api;
})(typeof globalThis !== "undefined" ? globalThis : this);
