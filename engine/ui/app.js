/* opentag web UI: a static page that talks only to the public API under /api/v1 (ADR-0010).
 *
 * No build step: plain JS plus the vendored Alpine.js CSP build, so the page runs under a strict
 * Content-Security-Policy (no inline script, no eval). Expressions in index.html therefore stay
 * simple: property access, comparisons and calls of the component methods defined here.
 * Who is signed in has a session (RFC 0005). It is kept in this tab's sessionStorage and sent as `X-OpenTag-Session`.
 * A PLC value is written only through /api/v1/writes (RFC 0002), and that is offered only when the node says that writes
 * are built in and switched on. Everything else here reads the PLC side.
 */
(function () {
  "use strict";

  var BASE = (window.OPENTAG_API_BASE || "").replace(/\/$/, "");   // set by the desktop shell for remote nodes
  var DTYPES = ["bool", "int16", "uint16", "int32", "uint32", "int64", "uint64", "float32", "float64", "string", "int8", "uint8", "bcd16", "bcd32", "date"];
  var DEVICE_INTS = ["port", "scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms"];

  // ---------------------------------------------------------------- API client
  function ApiError(status, data, retryAfter) {
    this.status = status;
    this.data = data;
    this.reason = (data && data.reason) || "";             // why, for a program (RFC 0005 section 4)
    this.retryAfter = parseInt(retryAfter, 10) || 0;       // seconds
    var d = data && data.detail;
    this.message = typeof d === "string" ? d : (data && data.message) || tr("error.http", { status: status });
  }

  // The session is read at each request: the desktop app puts another one here when it opens the window again.
  var SESSION_KEY = "opentag.session";
  function readSession() {
    try { return sessionStorage.getItem(SESSION_KEY) || ""; } catch (e) { return ""; }
  }
  function writeSession(session) {
    try { if (session) { sessionStorage.setItem(SESSION_KEY, session); } else { sessionStorage.removeItem(SESSION_KEY); } } catch (e) { /* private mode */ }
  }
  try { sessionStorage.removeItem("opentag.token"); } catch (e) { /* private mode. It held an API token before there were accounts */ }

  // The session has ended: the page stays as it is, a dialog over it asks for the password (signin.js), and what the page asks of
  // the engine waits for that. Somebody else who signs in there gets a new page. Resolves when the same account goes on.
  var asking = null;
  function signInAgain() {
    if (!asking) {
      asking = new Promise(function (done) { window.dispatchEvent(new CustomEvent("opentag:signin", { detail: done })); });
      asking.then(function () { asking = null; window.dispatchEvent(new Event("opentag:signedin")); });
    }
    return asking;
  }
  function signingIn() { return !!asking; }

  // GETs already in flight, by path (D-657): a poll that comes round while the server is still answering the same GET joins
  // that request instead of opening another, so a slow server never collects a pile of requests from one tab. Every joiner gets
  // its own copy of the answer.
  var inflightGets = {};
  // How many changes the server has answered: a GET that was begun before the last of them may show what was there before it, so
  // nobody joins it any more, and who keeps what it says asks again. `ownChange`: the revision a change of this page was made over
  // and the one it led to. They differ by that change alone, or the server would have refused it (D-738).
  var changes = 0, ownChange = { from: "", to: "" };
  function call(method, path, opts) {
    opts = opts || {};
    if (method === "GET" && opts.session === undefined && !opts.headers) {
      var shared = inflightGets[path];
      if (shared) return shared.then(function (d) { return d === null || typeof d !== "object" ? d : JSON.parse(JSON.stringify(d)); });
      var p = send(method, path, opts);
      inflightGets[path] = p;
      var clear = function () { if (inflightGets[path] === p) delete inflightGets[path]; };
      p.then(clear, clear);
      return p;
    }
    if (method === "GET") return send(method, path, opts);
    var answered = function () { changes += 1; inflightGets = {}; };
    return send(method, path, opts).then(function (d) {
      answered();
      if (opts.rev && d && d.revision) ownChange = { from: opts.rev, to: d.revision };
      return d;
    }, function (e) { answered(); throw e; });
  }
  // `opts.session`: another session than that of the page, or "" for none. The page then does nothing about a 401 by itself.
  function send(method, path, opts) {
    var own = opts.session === undefined;
    if (own && asking) return asking.then(function () { return send(method, path, opts); });
    var headers = { "X-OpenTag-Client": "ui" };
    var session = own ? readSession() : opts.session;
    if (session) headers["X-OpenTag-Session"] = session;
    var body;
    if (opts.raw !== undefined) { headers["Content-Type"] = "application/json"; body = opts.raw; }
    else if (opts.body !== undefined) { headers["Content-Type"] = "application/json"; body = JSON.stringify(opts.body); }
    if (opts.rev) headers["If-Match"] = '"' + opts.rev + '"';
    if (opts.headers) Object.keys(opts.headers).forEach(function (k) { headers[k] = opts.headers[k]; });
    return fetch(BASE + path, { method: method, headers: headers, body: body, cache: "no-store" }).then(function (resp) {
      return resp.text().then(function (text) {
        var data = null;
        if (resp.ok && opts.asText) return text;
        if (text) { try { data = JSON.parse(text); } catch (e) { data = { detail: text }; } }
        if (resp.ok) return data;
        var e = new ApiError(resp.status, data, resp.headers.get("Retry-After"));
        if (own && resp.status === 401 && e.reason === "session_ended") {
          if (readSession() === session) signInAgain();      // else there is another one by now
          return send(method, path, opts);
        }
        // the page was read without an account, and now there is one: it begins again, with the login
        if (own && resp.status === 401 && e.reason === "sign_in" && Alpine.store("app").open) location.reload();
        throw e;
      });
    });
  }

  // Live values: the WebSocket /api/v1/ws (protocol opentag.v1). A browser cannot set headers on a WebSocket, so the session goes in
  // the subprotocol "opentag.session.<session>"; the server answers with "opentag.v1" and never echoes it.
  var LIVE_PATH = "/api/v1/ws", SESSION_ENDED = 4401;
  function openLive() {
    var origin = BASE || (location.protocol + "//" + location.host);
    var protocols = ["opentag.v1"], session = readSession();
    if (session) protocols.push("opentag.session." + session);
    var sock = new WebSocket(origin.replace(/^http/, "ws") + LIVE_PATH, protocols);
    sock.addEventListener("close", function (ev) {
      if (ev.code !== SESSION_ENDED || readSession() !== session) return;
      if (session) signInAgain(); else location.reload();    // without one: the first account was made
    });
    return sock;
  }
  // One that is still being opened is closed when it is open: a browser reports it as an error when it is closed before.
  function closeLive(sock) {
    if (sock.readyState !== 0) { sock.close(); return; }
    sock.onmessage = null;
    sock.onopen = function () { sock.close(); };
  }

  var STAGED_KEY = "opentag.import";      // a staged import's id, to reopen the review (#33)
  function readStaged() { try { return sessionStorage.getItem(STAGED_KEY) || ""; } catch (e) { return ""; } }
  function writeStaged(id) {
    try { if (id) { sessionStorage.setItem(STAGED_KEY, id); } else { sessionStorage.removeItem(STAGED_KEY); } } catch (e) { /* private mode */ }
  }

  function enc(s) { return encodeURIComponent(String(s)); }

  // somebody may use the page: signed in with a password of their own choice, or reading where there are no accounts yet
  function isIn() { var s = Alpine.store("app"); return !!s.name && !s.changePassword; }

  // The write path's status, for every view: an engine without the write routes answers 404 (null: not built in).
  function loadWritesInfo() {
    var s = Alpine.store("app");
    if (!isIn()) return Promise.resolve(null);
    return call("GET", "/api/v1/writes/status").then(function (w) { s.writes = w; return w; }).catch(function () { s.writes = null; return null; });
  }
  function newKey() {
    try { if (window.crypto && crypto.randomUUID) return crypto.randomUUID(); } catch (e) { /* older shell */ }
    return "k" + Date.now().toString(36) + Math.random().toString(36).slice(2, 12);
  }
  function encId(id) { return String(id).split("/").map(encodeURIComponent).join("/"); }   // "<channel>/<device>"

  // Errors of a failed write: {field: message} next to the inputs, the rest above the form.
  function splitErrors(err, known) {
    var fields = {}, general = [];
    if (!(err instanceof ApiError)) { general.push(String(err && err.message || err)); return { fields: fields, general: general }; }
    if (err.status === 412) {
      general.push(tr("error.conflict"));
    } else if (err.data && Array.isArray(err.data.detail)) {
      err.data.detail.forEach(function (e) {
        var loc = (e.loc || []).slice();
        var msg = e.msg || "";
        if (loc.length && known.indexOf(String(loc[0])) !== -1) {
          var f = String(loc.shift());
          if (!fields[f]) fields[f] = loc.length ? loc.join(".") + ": " + msg : msg;
        } else {
          general.push(loc.length ? loc.join(".") + ": " + msg : msg);
        }
      });
    } else {
      general.push(err.message);
    }
    return { fields: fields, general: general };
  }

  function parseJsonField(text, field, errors) {
    if (!text || !String(text).trim()) return null;
    try {
      var v = JSON.parse(text);
      if (v === null || typeof v !== "object" || Array.isArray(v)) { errors[field] = tr("error.json_object"); return undefined; }
      return v;
    } catch (e) {
      errors[field] = tr("error.json_invalid", { error: e.message });
      return undefined;
    }
  }

  function pretty(v) { return v && Object.keys(v).length ? JSON.stringify(v, null, 2) : ""; }
  function compact(v) { return v && Object.keys(v).length ? JSON.stringify(v) : ""; }

  // ---------------------------------------------------------------- strings (i18n/)
  // Every user-visible string comes from a table per language: i18n/en.json, plus i18n/<code>.json
  // for each other language listed in i18n/languages.json (code -> name in that language). The
  // language follows the browser's preferred languages, falls back to English, and a choice made in
  // the header is kept for this tab (sessionStorage). A key missing from a table falls back to
  // English; a key missing from English shows itself. Templates use t('key', {name: value}) for
  // text ("{name}" is replaced) and x-rich="rich('key', {...})" for text with a little markup.
  var LANG_KEY = "opentag.lang";
  var I18N_DIR = "i18n/";
  var I18N = { lang: "en", table: {}, languages: { en: "English" } };    // copied into Alpine.store("i18n")

  function strings() { return (window.Alpine && Alpine.store("i18n")) || I18N; }
  function hasText(key) { return Object.prototype.hasOwnProperty.call(strings().table, key); }
  function fill(text, vars) {
    if (!vars) return text;
    return text.replace(/\{([A-Za-z_][A-Za-z0-9_]*)\}/g, function (m, name) {
      if (!Object.prototype.hasOwnProperty.call(vars, name)) return m;
      var v = vars[name];
      return v === null || v === undefined ? "" : String(v);
    });
  }
  function tr(key, vars) { return fill(hasText(key) ? strings().table[key] : key, vars); }

  function readLang() {
    try { return sessionStorage.getItem(LANG_KEY) || ""; } catch (e) { return ""; }
  }
  function writeLang(code) {
    try { sessionStorage.setItem(LANG_KEY, code); } catch (e) { /* private mode */ }
  }
  // the tab's choice, else the first preferred language with a table (exact, then without region)
  function pickLanguage(codes, chosen, preferred) {
    var byLower = {};
    codes.forEach(function (c) { byLower[c.toLowerCase()] = c; });
    if (chosen && byLower[chosen.toLowerCase()]) return byLower[chosen.toLowerCase()];
    for (var i = 0; i < preferred.length; i++) {
      var p = String(preferred[i] || "").toLowerCase();
      if (byLower[p]) return byLower[p];
      if (byLower[p.split("-")[0]]) return byLower[p.split("-")[0]];
    }
    return "en";
  }
  // the tables are files of this bundle (not the API), loaded relative to the page
  function bundleJson(name) {
    return fetch(I18N_DIR + name, { cache: "no-cache" }).then(function (resp) {
      if (!resp.ok) throw new Error(name + ": HTTP " + resp.status);
      return resp.json();
    });
  }
  var english = bundleJson("en.json");
  function tableFor(code) {
    if (code === "en") return english;
    return Promise.all([english, bundleJson(code + ".json")]).then(function (r) { return Object.assign({}, r[0], r[1]); });
  }
  function useStrings(code, table, languages) {
    var patch = { lang: code, table: table };
    if (languages) patch.languages = languages;
    Object.assign(I18N, patch);
    if (window.Alpine && Alpine.store("i18n")) Object.assign(Alpine.store("i18n"), patch);
    document.documentElement.lang = code;
  }
  var STRINGS_READY = bundleJson("languages.json").catch(function () { return { en: "English" }; }).then(function (languages) {
    var preferred = navigator.languages && navigator.languages.length ? navigator.languages : [navigator.language];
    var code = pickLanguage(Object.keys(languages), readLang(), preferred);
    return tableFor(code).catch(function () { code = "en"; return english; }).then(function (table) { useStrings(code, table, languages); });
  }).catch(function () { /* no table at all: the keys show */ });
  function chooseLanguage(code) {
    writeLang(code);
    return tableFor(code).then(function (table) { useStrings(code, table); }, function () { /* keep the current table */ });
  }

  // x-rich: a table string with a little markup, built as DOM nodes (the CSP build has no x-html).
  // Only <code>, <strong>, <em> and <a href="..."> to a page of this UI or a relative file are made;
  // anything else stays text, and the {name} values are filled into text nodes only.
  var RICH_TAG = /<(\/?)(code|strong|em|a)(?:\s+href="(#\/[^"]*|[A-Za-z][A-Za-z0-9_.\/-]*)")?>/g;
  function renderRich(el, text, vars) {
    var root = document.createDocumentFragment(), stack = [root], last = 0, m;
    function addText(s) { if (s) stack[stack.length - 1].appendChild(document.createTextNode(fill(s, vars))); }
    RICH_TAG.lastIndex = 0;
    while ((m = RICH_TAG.exec(text)) !== null) {
      addText(text.slice(last, m.index));
      last = RICH_TAG.lastIndex;
      if (m[1]) {
        if (stack.length > 1 && stack[stack.length - 1].localName === m[2]) stack.pop();
        continue;
      }
      var node = document.createElement(m[2]);
      if (m[2] === "a" && m[3]) node.setAttribute("href", m[3]);
      if (m[3] && m[3].charAt(0) !== "#") { node.target = "_blank"; node.rel = "noopener"; }   // a file has no way back to this page
      stack[stack.length - 1].appendChild(node);
      stack.push(node);
    }
    addText(text.slice(last));
    el.replaceChildren(root);
  }

  // ---------------------------------------------------------------- routing
  // "#/name/arg?query"; only the Trends page has a query
  function parseHash() {
    var h = (location.hash || "").replace(/^#\/?/, ""), q = h.indexOf("?"), query = q === -1 ? "" : h.slice(q + 1);
    if (q !== -1) h = h.slice(0, q);
    if (!h) return { name: "tree", arg: "", query: "" };
    var i = h.indexOf("/");
    var name = i === -1 ? h : h.slice(0, i);
    var arg = i === -1 ? "" : h.slice(i + 1).split("/").map(decodeURIComponent).join("/");
    return { name: name, arg: arg, query: query };
  }
  function href(name, arg) { return "#/" + name + (arg ? "/" + encId(arg) : ""); }
  function go(name, arg) { location.hash = href(name, arg); }
  function changed() { window.dispatchEvent(new Event("opentag:changed")); }
  // the dialog of connections.js: `{name, types, done}`
  function openConnection(what) { window.dispatchEvent(new CustomEvent("opentag:connection", { detail: what })); }

  // ---------------------------------------------------------------- shared helpers (mixed into views)
  // Somebody has a role for the whole node, or access to some stations (channels). The engine is the one to refuse; the page leaves out
  // what it would refuse. `may` asks about `station`, or else the one that the page is at.
  function may(permission, station) {
    var s = Alpine.store("app"), at = s.at[station === undefined ? stationHere() : station] || [];
    return mayAll(permission) || at.indexOf(permission) !== -1;
  }
  function mayAll(permission) { return Alpine.store("app").may.indexOf(permission) !== -1; }
  function maySomewhere(permission) {
    var at = Alpine.store("app").at;
    return mayAll(permission) || Object.keys(at).some(function (name) { return at[name].indexOf(permission) !== -1; });
  }
  // sees only some stations, and nothing of the node
  function isLimited() { var s = Alpine.store("app"); return !!s.stations && !mayAll("read"); }
  // a page about the node, which somebody with access to some stations has no use for
  function isNodePage(href) { return isLimited() && /^#\/(streams|logger|opcua|north|import|audit|check|tree\/(sys|aliases|advanced))\b/.test(href || ""); }
  function stationHere() {
    var r = Alpine.store("app").route, parts = (r.arg || "").split("/");
    if (r.name === "tree") return ["ch", "dev", "tag"].indexOf(parts[0]) !== -1 ? parts[1] : "";
    return ["channel", "device", "edit", "quick"].indexOf(r.name) !== -1 ? parts[0] : "";
  }
  // "North (Read, Write) · South (Read)"
  function accessText(stations) {
    return Object.keys(stations || {}).map(function (name) {
      return (name === "*" ? tr("users.all_stations") : name) + " (" + stations[name].map(function (right) { return tr("users.right_" + right); }).join(", ") + ")";
    }).join(" · ");
  }

  var helpers = {
    // Each component's private handles (listeners, pollers, timers), declared here so every component owns them. Alpine writes an
    // undeclared property to the OUTERMOST scope, which every view shares: the Project view then overwrote the Alarms view's
    // `_onRoute`, and the Alarms view's destroy (it runs after the new view's init) removed the Project view's listener, so the
    // Project tab stopped following the URL.
    _onRoute: null, _stop: null, _clock: null, _fit: null, _ro: null, _key: null, _stopEvents: null, _stopStatus: null, _stopCfg: null, _stopDevs: null,
    _mv: null, _up: null, _wdTimer: null, _wpStop: null, _hintTimer: null, _onMessage: null, _stopPoll: null, _onVisible: null, _onHash: null,
    _pvTimer: null, _drvMsg: null, _drvStop: null,
    // the node's answer about the write path (GET /api/v1/writes/status), or null when it has none (no such route: not built in)
    writesInfo: function () { return Alpine.store("app").writes; },
    // writes can happen on this node right now: built in, switched on, not stopped
    writesLive: function () { var w = Alpine.store("app").writes; return !!(w && w.built && w.enabled && !w.kill_switch); },
    t: function (key, vars) { return tr(key, vars); },
    rich: function (key, vars) { return { text: tr(key), vars: vars || null }; },
    href: href,
    deviceHref: function (id) { return href("device", id); },
    editHref: function (id) { return href("edit", id); },
    quickHref: function (id) { return href("quick", id); },
    trendHref: function (id, tag) { return "#/trends?tag=" + enc(id + "/" + tag); },
    channelHref: function (name) { return "#/channel/" + enc(name); },
    // has whoever is signed in this permission here? The names are those of `/api/v1/roles`
    may: may, mayAll: mayAll, maySomewhere: maySomewhere, isLimited: isLimited, accessText: accessText,
    canEdit: function () { return Alpine.store("app").writable && may("project.edit"); },
    // what belongs to no single station: another channel
    canEditAll: function () { return Alpine.store("app").writable && mayAll("project.edit"); },
    // the import has an answer of its own in /api/v1/whoami (`import_writable`)
    canImport: function () { return Alpine.store("app").importWritable; },
    importBlockedText: function () {
      var s = Alpine.store("app");
      if (!may("project.edit")) return tr(s.open ? "blocked.open" : "blocked.role", { role: s.role });
      return s.importWritable ? "" : tr("blocked.readonly", { reason: s.writableReason });
    },
    // a tag's scale in words ("linear 0…100 → 0…10 bar, clamped"), for the tag table and the tag's properties
    scaleSummary: function (sc) {
      if (!sc || typeof sc !== "object") return "";
      var n = function (v, d) { v = v === undefined || v === null ? d : Number(v); return String(Math.round(v * 1e6) / 1e6); };
      var out = tr("tree.scale_summary", { type: sc.type || "linear", raw_lo: n(sc.raw_lo, 0), raw_hi: n(sc.raw_hi, 1000), eng_lo: n(sc.eng_lo, 0), eng_hi: n(sc.eng_hi, 1000) });
      if (sc.dtype) out += " " + tr("tree.scale_as", { dtype: sc.dtype });
      if (sc.units) out += " " + sc.units;
      var flags = [];
      if (sc.clamp_lo || sc.clamp_hi) flags.push(tr("tree.scale_clamped"));
      if (sc.negate) flags.push(tr("tree.scale_negated"));
      return flags.length ? out + ", " + flags.join(", ") : out;
    },
    editBlockedText: function () {
      var s = Alpine.store("app");
      var notHere = !!stationHere() && !may("project.edit");
      if (s.stations && s.writable) return tr(notHere ? "blocked.station" : "blocked.whole");
      if (!may("project.edit")) return tr(s.open ? "blocked.open" : "blocked.role", { role: s.role });
      return s.writable ? "" : tr("blocked.readonly", { reason: s.writableReason });
    },
    fmt: function (v) {
      if (v === null || v === undefined) return "—";
      if (typeof v === "boolean") return v ? "true" : "false";
      if (typeof v === "number") return Number.isInteger(v) ? String(v) : String(Number(v.toPrecision(6)));
      if (typeof v === "object") { var s = JSON.stringify(v); return s.length > 200 ? s.slice(0, 197) + "…" : s; }
      return String(v);
    },
    short: function (v, n) {
      var s = typeof v === "string" ? v : JSON.stringify(v);
      if (s === undefined) s = "";
      n = n || 120;
      return s.length > n ? s.slice(0, n - 1) + "…" : s;
    },
    ago: function (iso) {
      if (!iso) return tr("time.never");
      var s = (Date.now() - Date.parse(iso)) / 1000;
      if (isNaN(s)) return iso;
      if (s < 0) s = 0;
      if (s < 90) return tr("time.s_ago", { n: Math.round(s) });
      if (s < 5400) return tr("time.min_ago", { n: Math.round(s / 60) });
      if (s < 172800) return tr("time.h_ago", { n: Math.round(s / 3600) });
      return tr("time.d_ago", { n: Math.round(s / 86400) });
    },
    ms: function (v) { return v === null || v === undefined ? "—" : tr("unit.ms", { n: Math.round(v) }); },
    pct: function (v) { return v === null || v === undefined ? "—" : tr("unit.pct", { n: Math.round(v * 100) }); },
    stateClass: function (s) { return "badge state-" + (s || "offline"); },
    stateText: function (s) { s = s || "offline"; return hasText("state." + s) ? tr("state." + s) : s; },
    yesNo: function (v) { return tr(v ? "common.yes" : "common.no"); },
    qualityClass: function (q) { return "badge q-" + q; },
    rateText: function (r) { return r % 1000 === 0 ? tr("unit.rate_s", { n: r / 1000 }) : tr("unit.rate_ms", { n: r }); },
    join: function (list, sep) { return (list || []).join(sep || ", "); },
    count: function (list) { return (list || []).length; },
    has: function (list) { return !!(list && list.length); },
    err: function (name) { return (this.errors && this.errors[name]) || ""; },
  };

  // Per-browser preferences (theme, pane sizes). localStorage can be blocked: the page works without it.
  var THEME_KEY = "opentag.theme";
  var SIZES_KEY = "opentag.ws.sizes";
  function readPref(k) { try { return localStorage.getItem(k) || ""; } catch (e) { return ""; } }
  function writePref(k, v) { try { if (v) { localStorage.setItem(k, v); } else { localStorage.removeItem(k); } } catch (e) { /* blocked */ } }
  function applyTheme(t) {
    var r = document.documentElement;
    if (t === "dark" || t === "light") r.setAttribute("data-theme", t); else r.removeAttribute("data-theme");
  }
  function clamp(n, lo, hi) { return Math.max(lo, Math.min(hi, n)); }

  // poll fn() every `ms` while the tab is visible; returns a stop function
  // A tick is skipped while the previous one's promise (when fn returns one) has not settled (D-657): a slow answer stretches
  // the period instead of stacking requests.
  function poll(fn, ms) {
    var busy = false;
    var done = function () { busy = false; };
    var id = setInterval(function () {
      if (document.hidden || busy) return;
      var r = fn();
      if (r && typeof r.then === "function") { busy = true; r.then(done, done); }
    }, ms);
    return function () { clearInterval(id); };
  }


  // ---------------------------------------------------------------- output streams (RFC 0006): the page's model and summaries
  var SCRIPT_TEMPLATE = "/** @type {typeof import(\"opentag-script\").default} */\nexport default function shape(frame, ctx) {\n  const out = {};\n  for (const s of frame.samples) out[s.path] = s.value;\n  return { payload: out, key: frame.stream };\n}\n";
  var STREAM_ID = /^[a-z0-9][a-z0-9-]*$/;
  function lines(text) { return String(text || "").split("\n").map(function (l) { return l.trim(); }).filter(Boolean); }
  // what the picker gave, as lines of a selection, each once
  function addPatterns(text, list) {
    var have = lines(text);
    list.forEach(function (i) { if (have.indexOf(i.pattern) === -1) have.push(i.pattern); });
    return have.join("\n");
  }
  function period(ms) { return ms % 1000 === 0 ? (ms / 1000) + " s" : ms + " ms"; }
  function triggerSummary(t) {
    if (!t) return "";
    if (t.kind === "on_change") return tr("streams.sum_on_change", { per: tr("streams.per_" + (t.per || "tag")) });
    if (t.kind === "interval") return tr(t.per === "device" ? "streams.sum_interval_device" : "streams.sum_interval", { every: period(t.every_ms) });
    if (t.kind === "quality_change") return tr("streams.sum_quality", { to: tr("streams.quality_to_" + (t.to || "any")) });
    if (t.kind === "event") return tr("streams.sum_event", { n: (t.events || []).length });
    if (t.kind === "batch") return tr("streams.sum_batch", { flush: tr("streams.flush_" + (t.flush || "window")) });
    if (t.kind === "any_of") return tr("streams.sum_any_of", { n: (t.triggers || []).length });
    return String(t.kind);
  }
  function shapeSummary(s) {
    if (!s) return "";
    if (s.kind === "template") return tr("streams.shape_template");
    if (s.kind === "jq") return tr("streams.shape_jq");
    if (s.kind === "fields") return tr(s.rows === "snapshot" ? "streams.shape_fields_snapshot" : "streams.shape_fields_tag");
    if (s.kind === "script") return s.file ? tr("streams.shape_script_file", { file: s.file }) : tr("streams.shape_script");
    if (s.kind === "preset") return tr("streams.shape_preset", { name: s.name });
    return String(s.kind);
  }
  function sinkSummary(k) {
    if (!k) return "";
    if (k.type === "mqtt") return k.connection + " · " + k.topic;
    if (k.type === "http") return k.connection + " · " + (k.method || "POST") + " " + k.path;
    if (k.type === "file") return k.connection + " · " + k.path;
    if (k.type === "sql") return k.connection + " · " + (k.table || tr("streams.sink_sql"));
    if (k.type === "kafka") return k.connection + " · " + k.topic;
    if (k.type === "nats") return k.connection + " · " + k.subject;
    return "";
  }
  // `Name: value` lines <-> the headers of an http sink
  function headersToText(h) { return Object.keys(h || {}).sort().map(function (k) { return k + ": " + h[k]; }).join("\n"); }
  function textToHeaders(text, errs) {
    var out = {};
    lines(text).forEach(function (l) {
      var i = l.indexOf(":");
      if (i < 1) { errs["sink.headers"] = tr("streams.bad_headers"); return; }
      out[l.slice(0, i).trim()] = l.slice(i + 1).trim();
    });
    return out;
  }

  // ---- the Fields tab (D-683): one entry per field of the row. What a source can be made into, the first is its default
  // (`""`: a value as the tag has it, which a column of a table cannot be), and the units of the engine's table by group (north/streams/tests/ui_units.rs compares them)
  var FIELD_TYPES = { value: ["", "number", "integer", "boolean", "text", "time"], time: ["time", "integer", "text"], at: ["time", "integer", "text"],
    quality: ["text", "integer"], fixed: ["text", "number", "integer", "boolean", "time"] };
  var FIELD_UNITS = [["degC","degF","K"],["Pa","kPa","MPa","mbar","bar","psi","atm","mmHg"],["m3/s","m3/h","L/s","L/min","L/h","gal/min"],["m3","L","mL","gal"],["m","mm","cm","km","in","ft"],["m/s","km/h","mph","kn"],["J","kJ","MJ","Wh","kWh","MWh"]];
  // a snapshot's fields read a named tag, except these
  var ROW_SOURCES = ["at", "stream", "fixed"];
  function fieldTypes(source) { return FIELD_TYPES[source] || ["text"]; }
  function newField(name, source) { return { name: name, source: source, tag: "", value: "", type: fieldTypes(source)[0], from: "", to: "", round: "" }; }
  function firstFields(rows) {
    return rows === "snapshot" ? [newField("ts", "at")]
      : [newField("ts", "time"), newField("tag", "path"), newField("value", "value"), newField("quality", "quality")];
  }
  function fieldToForm(x) {
    var f = newField(x.name || "", x.source);
    f.tag = x.tag || ""; f.value = x.value || "";
    f.type = x.type || f.type;
    if (x.convert) { f.from = x.convert.from; f.to = x.convert.to; }
    if (x.round !== undefined && x.round !== null) f.round = String(x.round);
    return f;
  }
  function formToFields(f, errs) {
    var table = f.stype === "sql" && f.smode === "table";
    return f.fields.map(function (r, i) {
      var x = { name: r.name.trim(), source: r.source }, key = "shape.fields." + i;
      if (!x.name) errs[key] = tr("streams.need_field_name");
      if (f.rows === "snapshot" && ROW_SOURCES.indexOf(r.source) === -1) { x.tag = r.tag.trim(); if (!x.tag && !errs[key]) errs[key] = tr("streams.need_field_tag"); }
      if (r.source === "fixed") x.value = r.value;
      if (r.type !== fieldTypes(r.source)[0]) x.type = r.type;
      if (table && r.source === "value" && !r.type && !errs[key]) errs[key] = tr("streams.need_column_type");
      if (r.source === "value" && r.type === "number") {
        if (r.from && r.to) x.convert = { from: r.from, to: r.to };
        else if ((r.from || r.to) && !errs[key]) errs[key] = tr("streams.need_both_units");
        var d = numberField(r.round, key, errs, { optional: true, int: true, min: 0, max: 15 });
        if (d !== null && d !== undefined) x.round = d;
      }
      return x;
    });
  }
  // the column a tag gets when it is added by a click: its name in lower case, other characters as _
  function columnName(path, taken) {
    var base = String(path).split("/").slice(2).join("_").toLowerCase().replace(/[^a-z0-9]+/g, "_").replace(/^_+|_+$/g, "") || "value";
    if (/^\d/.test(base)) base = "t_" + base;
    base = base.slice(0, 55);
    var name = base, n = 2;
    while (taken.indexOf(name) !== -1) { name = base + "_" + n; n += 1; }
    return name;
  }

  function blankStream() {
    return {
      id: "", name: "", enabled: true,
      include: "", exclude: "", quality: "any", system: false,
      tkind: "on_change", per: "tag", db_kind: "none", db_val: "", heartbeat: "", every: "1000", frame_per: "stream", align: "none", offset: "0", to: "any",
      ev_status: true, ev_values: false, flush: "window", max_samples: "", window: "",
      skind: "fields", template: "", ctype: "json", program: "", source: SCRIPT_TEMPLATE, persist: false,
      rows: "per_tag", ftype: "json", fields: firstFields("per_tag"), smode: "table", table: "", key_column: "",
      stype: "mqtt", connection: "", topic: "", qos: "1", retain: false, statement: "", params: "", key: "",
      method: "POST", headers: "", rotate: "none", rotate_mb: "10", max_files: "0", file_header: "",
      durable: true, max_mb: "256", drop: "oldest", retry_initial: "500", retry_max: "30000", rate: "", dead_max: "1000"
    };
  }
  // a stored stream as form fields; what the form cannot edit (any_of triggers, presets, script files) is kept as it is
  function streamToForm(s) {
    var f = blankStream(), sel = s.select || {}, t = s.trigger || {}, sh = s.shape || {}, k = s.sink || {}, d = s.delivery || {};
    f.id = s.id; f.name = s.name || ""; f.enabled = s.enabled !== false;
    f.include = (sel.include || []).join("\n"); f.exclude = (sel.exclude || []).join("\n"); f.quality = sel.quality || "any"; f.system = !!sel.system;
    f.tkind = t.kind || "on_change";
    if (t.kind === "interval") f.frame_per = t.per || "stream"; else f.per = t.per || "tag";
    if (t.deadband && t.deadband.absolute !== undefined) { f.db_kind = "absolute"; f.db_val = String(t.deadband.absolute); }
    else if (t.deadband && t.deadband.percent !== undefined) { f.db_kind = "percent"; f.db_val = String(t.deadband.percent); }
    if (t.heartbeat_ms) f.heartbeat = String(t.heartbeat_ms);
    if (t.every_ms) f.every = String(t.every_ms);
    f.align = t.align || "none"; f.offset = String(t.offset_ms || 0); f.to = t.to || "any";
    f.ev_status = (t.events || []).indexOf("device_status_changed") !== -1; f.ev_values = !!t.include_values;
    f.flush = t.flush || "window"; f.max_samples = t.max_samples ? String(t.max_samples) : ""; f.window = t.window_ms ? String(t.window_ms) : "";
    f.skind = sh.kind === "script" && sh.file ? "script_file" : (sh.kind || "script");
    f.template = sh.template || ""; f.ctype = sh.content_type || "json"; f.program = sh.program || "";
    f.source = sh.kind === "script" && sh.source ? sh.source : SCRIPT_TEMPLATE; f.persist = !!sh.persist;
    if (sh.kind === "fields") { f.rows = sh.rows || "per_tag"; f.ftype = sh.content_type || "json"; f.fields = (sh.fields || []).map(fieldToForm); f.ctype = "json"; }
    f.stype = k.type || "mqtt";
    f.connection = k.connection || ""; f.qos = String(k.qos === undefined ? 1 : k.qos); f.retain = !!k.retain;
    // what the sink calls its target: a topic (MQTT, Kafka), a subject (NATS), a path (HTTP, file)
    f.topic = k.type === "mqtt" || k.type === "kafka" ? (k.topic || "") : k.type === "nats" ? (k.subject || "") : (k.path || "");
    f.key = k.key || "";
    f.method = k.method || "POST"; f.headers = headersToText(k.headers);
    f.rotate = (k.rotate && k.rotate.by) || "none"; f.rotate_mb = k.rotate && k.rotate.max_bytes ? String(k.rotate.max_bytes / 1048576) : "10";
    f.max_files = String(k.max_files || 0); f.file_header = k.header || "";
    f.smode = k.type === "sql" && !k.table ? "statement" : "table"; f.table = k.table || ""; f.key_column = k.key_column || "";
    f.statement = k.statement || ""; f.params = (k.params || []).join("\n");
    f.durable = d.durable !== false; f.max_mb = d.max_bytes ? String(Math.round(d.max_bytes / 1048576)) : "256"; f.drop = d.drop || "oldest";
    f.retry_initial = String((d.retry && d.retry.initial_ms) || 500); f.retry_max = String((d.retry && d.retry.max_ms) || 30000);
    f.rate = d.rate_limit && d.rate_limit.messages_per_s ? String(d.rate_limit.messages_per_s) : "";
    f.dead_max = d.dead_max === undefined ? "1000" : String(d.dead_max);
    return f;
  }
  // a number from a text field: undefined (and an error under `key`) when it is not one in range
  function numberField(text, key, errs, o) {
    var t = String(text === undefined || text === null ? "" : text).trim();
    if (t === "") { if (o.optional) return null; errs[key] = tr("streams.need_number"); return undefined; }
    var n = Number(t);
    if (!isFinite(n)) { errs[key] = tr("streams.need_number"); return undefined; }
    if (o.int && Math.floor(n) !== n) { errs[key] = tr("streams.need_integer"); return undefined; }
    if (o.min !== undefined && n < o.min) { errs[key] = tr("streams.at_least", { n: o.min }); return undefined; }
    if (o.max !== undefined && n > o.max) { errs[key] = tr("streams.at_most", { n: o.max }); return undefined; }
    return n;
  }
  // the form as a stream (JSON), or null with the errors by field
  function formToStream(f, keep, errs) {
    var s = { id: f.id.trim(), enabled: !!f.enabled };
    if (!s.id) errs.id = tr("streams.need_id");
    else if (s.id.length > 40 || !STREAM_ID.test(s.id)) errs.id = tr("streams.bad_id");
    if (f.name.trim()) s.name = f.name.trim();
    s.select = { include: lines(f.include), exclude: lines(f.exclude), quality: f.quality, system: !!f.system };
    if (!s.select.include.length) errs["select.include"] = tr("streams.need_select");
    var t;
    if (keep.trigger) t = keep.trigger;
    else if (f.tkind === "on_change") {
      t = { kind: "on_change", per: f.per };
      if (f.db_kind !== "none") {
        var dv = numberField(f.db_val, "trigger.deadband", errs, { min: 0, max: f.db_kind === "percent" ? 100 : undefined });
        if (dv !== undefined) t.deadband = f.db_kind === "percent" ? { percent: dv } : { absolute: dv };
      }
      var hb = numberField(f.heartbeat, "trigger.heartbeat_ms", errs, { optional: true, int: true, min: 50, max: 604800000 });
      if (hb) t.heartbeat_ms = hb;
    } else if (f.tkind === "interval") {
      t = { kind: "interval", align: f.align, per: f.frame_per };
      var ev = numberField(f.every, "trigger.every_ms", errs, { int: true, min: 50, max: 604800000 });
      if (ev !== undefined) t.every_ms = ev;
      var of = numberField(f.offset, "trigger.offset_ms", errs, { int: true, min: 0 });
      if (of !== undefined) t.offset_ms = of;
    } else if (f.tkind === "quality_change") t = { kind: "quality_change", to: f.to };
    else if (f.tkind === "event") {
      t = { kind: "event", events: f.ev_status ? ["device_status_changed"] : [], include_values: !!f.ev_values };
      if (!t.events.length) errs["trigger.events"] = tr("streams.need_event");
    } else {
      t = { kind: "batch", flush: f.flush };
      var w = numberField(f.window, "trigger.window_ms", errs, { optional: true, int: true, min: 50, max: 604800000 });
      if (w) t.window_ms = w;
      var ms = numberField(f.max_samples, "trigger.max_samples", errs, { optional: true, int: true, min: 1, max: 100000 });
      if (ms) t.max_samples = ms;
      if (f.flush === "window" && !t.window_ms) errs["trigger.window_ms"] = tr("streams.need_window");
      if (f.flush === "count" && !t.max_samples) errs["trigger.max_samples"] = tr("streams.need_count");
    }
    s.trigger = t;
    var sh;
    if (keep.shape) sh = keep.shape;
    else if (f.skind === "template") { sh = { kind: "template", template: f.template, content_type: f.ctype }; if (!f.template.trim()) errs["shape.template"] = tr("streams.need_template"); }
    else if (f.skind === "jq") { sh = { kind: "jq", program: f.program }; if (!f.program.trim()) errs["shape.program"] = tr("streams.need_program"); }
    else if (f.skind === "fields") {
      sh = { kind: "fields", rows: f.rows, content_type: f.stype === "sql" ? "json" : f.ftype, fields: formToFields(f, errs) };
      if (!sh.fields.length) errs["shape.fields"] = tr("streams.need_field");
    }
    else { sh = { kind: "script", source: f.source, persist: !!f.persist }; if (!f.source.trim()) errs["shape.source"] = tr("streams.need_script"); }
    s.shape = sh;
    var target = f.topic.trim();
    if (f.stype === "http") {
      s.sink = { type: "http", connection: f.connection.trim(), path: target, method: f.method };
      var hdr = textToHeaders(f.headers, errs);
      if (Object.keys(hdr).length) s.sink.headers = hdr;
    } else if (f.stype === "sql" && f.skind === "fields" && !keep.shape && f.smode === "table") {
      s.sink = { type: "sql", connection: f.connection.trim(), table: f.table.trim() };
      if (!s.sink.table) errs["sink.table"] = tr("streams.need_table");
      if (f.key_column.trim()) s.sink.key_column = f.key_column.trim();
    } else if (f.stype === "sql") {
      s.sink = { type: "sql", connection: f.connection.trim(), statement: f.statement.trim(), params: lines(f.params) };
      if (!s.sink.statement) errs["sink.statement"] = tr("streams.need_statement");
      else {
        var top = 0, m, re = /\$(\d+)/g;
        while ((m = re.exec(s.sink.statement))) top = Math.max(top, parseInt(m[1], 10));
        var at = /@P(\d+)/gi;
        while ((m = at.exec(s.sink.statement))) top = Math.max(top, parseInt(m[1], 10));
        if (!top) top = (s.sink.statement.replace(/'(?:[^']|'')*'|"(?:[^"]|"")*"/g, "").match(/\?/g) || []).length;
        if (top !== s.sink.params.length) errs["sink.params"] = tr("streams.params_mismatch", { used: top, named: s.sink.params.length });
      }
    } else if (f.stype === "kafka") {
      s.sink = { type: "kafka", connection: f.connection.trim(), topic: target };
      if (f.key.trim()) s.sink.key = f.key.trim();
    } else if (f.stype === "nats") {
      s.sink = { type: "nats", connection: f.connection.trim(), subject: target };
    } else if (f.stype === "file") {
      s.sink = { type: "file", connection: f.connection.trim(), path: target };
      if (f.rotate === "size") {
        // MiB, fractions allowed: 1 KiB to 1 TiB is what the engine accepts, and a size set elsewhere keeps its exact value
        var rb = numberField(f.rotate_mb, "sink.rotate", errs, { min: 1024 / 1048576, max: 1048576 });
        if (rb !== undefined) s.sink.rotate = { by: "size", max_bytes: Math.round(rb * 1048576) };
      } else if (f.rotate !== "none") s.sink.rotate = { by: f.rotate };
      var mf = numberField(f.max_files, "sink.max_files", errs, { int: true, min: 0, max: 100000 });
      if (mf) s.sink.max_files = mf;
      if (f.file_header.trim()) s.sink.header = f.file_header.trim();
    } else s.sink = { type: "mqtt", connection: f.connection.trim(), topic: target, qos: parseInt(f.qos, 10), retain: !!f.retain };
    if (!s.sink.connection) errs["sink.connection"] = tr("streams.need_connection");
    else if (!STREAM_ID.test(s.sink.connection)) errs["sink.connection"] = tr("streams.bad_id");
    if (f.stype === "sql") { /* a SQL sink has no topic or path */ }
    else if (!target) errs["sink.topic"] = tr(f.stype === "mqtt" || f.stype === "kafka" ? "streams.need_topic" : f.stype === "nats" ? "streams.need_subject" : "streams.need_path");
    else if (f.stype === "mqtt" && /[+#]/.test(target)) errs["sink.topic"] = tr("streams.topic_wildcards");
    // a Kafka topic and a NATS subject are checked here only when they have no {{ }} hole (the engine checks what a hole makes)
    else if (f.stype === "kafka" && target.indexOf("{{") === -1 && !/^[A-Za-z0-9._-]+$/.test(target)) errs["sink.topic"] = tr("streams.kafka_topic_chars");
    else if (f.stype === "nats" && target.indexOf("{{") === -1 && (/[\s*>]|^\$|\.\.|^\.|\.$/.test(target))) errs["sink.topic"] = tr("streams.nats_subject_chars");
    else if (f.stype !== "mqtt" && f.stype !== "kafka" && f.stype !== "nats" && /(^|\/)\.\.(\/|$)/.test(target)) errs["sink.topic"] = tr("streams.path_dotdot");
    var d = { durable: f.stype === "mqtt" ? !!f.durable : true, drop: f.drop, retry: {} };
    var mb = numberField(f.max_mb, "delivery.max_bytes", errs, { int: true, min: 1, max: 1048576 });
    if (mb !== undefined) d.max_bytes = mb * 1048576;
    var ri = numberField(f.retry_initial, "delivery.retry", errs, { int: true, min: 10, max: 3600000 });
    var rm = numberField(f.retry_max, "delivery.retry", errs, { int: true, min: 10, max: 86400000 });
    if (ri !== undefined) d.retry.initial_ms = ri;
    if (rm !== undefined) d.retry.max_ms = rm;
    var rl = numberField(f.rate, "delivery.rate_limit", errs, { optional: true, min: 0.001, max: 100000 });
    if (rl) d.rate_limit = { messages_per_s: rl };
    var dm = numberField(f.dead_max, "delivery.dead_max", errs, { int: true, min: 0, max: 100000 });
    if (dm !== undefined) d.dead_max = dm;
    s.delivery = d;
    return Object.keys(errs).length ? null : s;
  }
  // the server's field errors ({loc, msg}) as {field: message} by the form's own keys; the rest as general text
  function streamErrors(e) {
    var fields = {}, general = [];
    if (e instanceof ApiError && e.data && Array.isArray(e.data.detail)) {
      e.data.detail.forEach(function (x) {
        var loc = (x.loc || []).map(String);
        if (loc[0] === "body") loc.shift();
        else if (loc[0] === "streams") loc = loc.slice(2);    // ["streams", "<id>", field...]: the id is the stream being saved
        var key = loc.length === 0 ? "" : (["id", "name", "enabled"].indexOf(loc[0]) !== -1 ? loc[0] : loc.slice(0, 2).join("."));
        if (key === "sink.subject") key = "sink.topic";      // a NATS subject is edited in the field that holds a topic or a path
        if (key === "shape.fields" && /^\d+$/.test(loc[2] || "")) key += "." + loc[2];   // the line of the field
        var rest = loc.slice(key.split(".").length);
        var msg = (x.msg || "").replace(/^streams\[\d+\] \([^)]*\)\.[^:]*: /, "");
        if (rest.length && key.indexOf("shape.fields.") !== 0 && !/^\d+$/.test(rest.join("."))) msg = rest.join(".") + ": " + msg;
        if (key && !fields[key]) fields[key] = msg; else general.push((key ? key + ": " : "") + msg);
      });
    } else general.push(e && e.message ? e.message : String(e));
    return { fields: fields, general: general };
  }
  // the editor document, in an iframe made here (the CSP build of Alpine does not evaluate expressions on an iframe)
  function makeEditorFrame(hostId) {
    var host = document.getElementById(hostId);
    if (!host || document.getElementById("script-frame")) return;
    var f = document.createElement("iframe");
    f.id = "script-frame"; f.className = "script-frame"; f.src = "editor.html"; f.title = tr("script.frame_title");
    f.setAttribute("referrerpolicy", "same-origin");
    host.appendChild(f);
  }
  // a message from the editor document of this page (same origin, this frame), or null
  function fromEditor(ev) {
    var f = document.getElementById("script-frame");
    if (ev.origin !== location.origin || !f || ev.source !== f.contentWindow || !ev.data || typeof ev.data.type !== "string") return null;
    return ev.data;
  }
  function toEditor(msg) { var f = document.getElementById("script-frame"); if (f && f.contentWindow) f.contentWindow.postMessage(msg, location.origin); }
  function darkNow() {
    var t = document.documentElement.getAttribute("data-theme");
    return t ? t === "dark" : !!(window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches);
  }

  // dialogs that live in their own files (browse.js, derived.js): each registers `window.opentagMixins.<name>(ui)`, which returns
  // the state and methods to merge into a page component; `ui` is the little of this file they need
  // One line of a tag box ("name, address[, data type]") as its fields. A tab separates when there is one. Otherwise a comma or
  // semicolon does, except inside "double quotes" ("" is a quote) and inside (), [] and {}: RAMP(10000,0,100,1) is one address.
  function splitTagLine(line) {
    line = String(line);
    if (line.indexOf("\t") >= 0) return line.split("\t").map(function (x) { return x.trim(); });
    var parts = [], cur = "", inQuote = false, depth = 0, i, c;
    for (i = 0; i < line.length; i += 1) {
      c = line.charAt(i);
      if (inQuote) {
        if (c === '"') { if (line.charAt(i + 1) === '"') { cur += '"'; i += 1; } else inQuote = false; } else cur += c;
        continue;
      }
      if (c === '"' && cur.trim() === "") { inQuote = true; cur = ""; continue; }
      if (c === "(" || c === "[" || c === "{") depth += 1;
      else if ((c === ")" || c === "]" || c === "}") && depth > 0) depth -= 1;
      if ((c === "," || c === ";") && depth === 0) { parts.push(cur.trim()); cur = ""; continue; }
      cur += c;
    }
    parts.push(cur.trim());
    return parts;
  }
  // a field for such a line: quoted when it holds a separator or a quote
  function tagField(v) { v = String(v); return /[,;"\t]/.test(v) ? '"' + v.replace(/"/g, '""') + '"' : v; }
  // The keyboard goes to a dialog that has just opened: to its first field to type in, or to the dialog when it has none, so that
  // Enter or Space cannot press what is behind it. A browser focuses nothing that is not shown yet, so this waits for that (D-736).
  function focusDialog(id) {
    var tries = 0;
    (function again() {
      var box = document.getElementById(id);
      if (box && box.getClientRects().length) {
        if (box.contains(document.activeElement)) return;                      // the person was faster
        var fields = Array.prototype.filter.call(box.querySelectorAll("input:not([type=checkbox]):not([type=radio]):not([type=file]), select, textarea"),
          function (f) { return !f.disabled && !f.readOnly && f.getClientRects().length > 0; });
        (fields[0] || box).focus();
      } else if ((tries += 1) < 50) setTimeout(again, 20);
    })();
  }
  // The keyboard goes to something that is about to be shown, unless the person was faster and put it somewhere else.
  function focusWhenShown(selector) {
    var tries = 0, was = document.activeElement;
    (function again() {
      var el = document.querySelector(selector), now = document.activeElement;
      if (now !== was && now !== document.body) return;
      if (el && el.getClientRects().length) el.focus();
      else if ((tries += 1) < 50) setTimeout(again, 20);
    })();
  }
  // A dialog about who is signed in lies over the whole page and over what is open in it: nothing behind it gets a key or a click,
  // and it all is there again afterwards, with the keyboard where it was. The last one that was opened is on top.
  var covers = [], keyboardWas = null;
  function coverOnTop() { return covers.length ? document.getElementById(covers[covers.length - 1]) : null; }
  function cover(id) {
    if (!covers.length) keyboardWas = document.activeElement;
    covers = covers.filter(function (c) { return c !== id; }).concat(id);
    blockBehind();
    focusDialog(id);
  }
  function uncover(id) {
    covers = covers.filter(function (c) { return c !== id; });
    blockBehind();
    if (covers.length) { focusDialog(covers[covers.length - 1]); return; }
    if (keyboardWas && keyboardWas.isConnected) keyboardWas.focus();
    keyboardWas = null;
  }
  function blockBehind() {
    var top = coverOnTop();
    Array.prototype.forEach.call(document.body.children, function (el) { el.inert = !!top && !el.contains(top); });
  }
  // a click on the page behind takes the keyboard away from the dialog: the keys of that page must not work then either
  window.addEventListener("keydown", function (ev) {
    var top = coverOnTop();
    if (top && !top.contains(ev.target)) { ev.stopImmediatePropagation(); if (ev.key !== "Tab") focusDialog(top.id); }
  }, true);
  // a script of the bundle that the page does not load by itself; one request, also when asked twice
  var scripts = {};
  function loadScript(src) {
    if (!scripts[src]) {
      scripts[src] = new Promise(function (done, fail) {
        var el = document.createElement("script");
        el.src = src; el.onload = done;
        el.onerror = function () { delete scripts[src]; el.remove(); fail(new Error(src)); };
        document.head.appendChild(el);
      });
    }
    return scripts[src];
  }
  // The tag picker (D-775). `o` is described in picker.js.
  function pickTags(o) {
    loadScript("picker.js").then(function () { window.opentagPicker({ call: call, tr: tr, enc: enc, cover: cover, uncover: uncover }, o); })
      .catch(function () { Alpine.store("app").flash = { message: tr("pick.not_loaded"), level: "error" }; });
  }
  function mixin(name, more) {
    var make = window.opentagMixins && window.opentagMixins[name];
    return make ? make(Object.assign({ call: call, tr: tr, hasText: hasText, encId: encId, enc: enc, changed: changed, ApiError: ApiError, DTYPES: DTYPES, go: go, splitTagLine: splitTagLine, tagField: tagField,
                                       poll: poll, toEditor: toEditor, fromEditor: fromEditor, makeEditorFrame: makeEditorFrame, darkNow: darkNow, focusDialog: focusDialog, focusWhenShown: focusWhenShown, splitErrors: splitErrors, pickTags: pickTags, addPatterns: addPatterns, cover: cover, uncover: uncover,
                                       may: may, mayAll: mayAll, maySomewhere: maySomewhere, isLimited: isLimited, accessText: accessText }, more)) : {};
  }

  document.addEventListener("alpine:init", function () {
    Alpine.store("i18n", Object.assign({}, I18N));
    Alpine.directive("rich", function (el, dir, utils) {
      var get = utils.evaluateLater(dir.expression);
      utils.effect(function () { get(function (r) { renderRich(el, (r && r.text) || "", r && r.vars); }); });
    });
    Alpine.store("app", { name: "", role: "", may: [], at: {}, stations: null, open: false, writable: false, writableReason: "", streamsWritable: false, importWritable: false, ready: false, route: parseHash(), pending: null, pair: null, flash: null, writes: null,
                          // auth-info; the first login, where it can be done: what it needs, whether it is shown, whether somebody put it off
                          info: null, setup: null, setupNeeded: false, setupSkipped: false, changePassword: false });

    // ------------------------------------------------------------ shell
    Alpine.data("shell", function () {
      return Object.assign({}, helpers, {
        init: function () {
          var self = this;
          window.addEventListener("hashchange", function () { self.route(); });
          window.addEventListener("opentag:changed", function () { self.loadPending(); });
          window.addEventListener("opentag:entered", function () { self.route(); });
          // the page shows once the strings and the caller are known (no flash of empty labels)
          STRINGS_READY.then(function () { self.language = strings().lang; return begin(); });
          this.stopPending = poll(function () { self.loadPending(); }, 30000);
          this.stopPair = poll(function () { self.loadPair(); }, 3000);
        },
        app: function () { return Alpine.store("app"); },
        view: function (name) { return Alpine.store("app").ready && Alpine.store("app").route.name === name; },
        active: function (names) { return Alpine.store("app").ready && names.split(" ").indexOf(Alpine.store("app").route.name) !== -1; },
        // the script of a view that few open: it is fetched when the view is first shown, which stands once it is there. Several of them
        // ("a.js b.js") run one after the other: each may use those before it
        scripts: {},
        loaded: function (src) {
          var self = this;
          if (this.scripts[src]) return true;
          src.split(" ").reduce(function (before, one) { return before.then(function () { return loadScript(one); }); }, Promise.resolve()).then(function () { self.scripts[src] = true; }, function () { shellFlash(tr("shell.not_loaded"), "error"); });
          return false;
        },
        // language picker (shown when i18n/languages.json lists more than English)
        language: "",
        languageList: function () {
          var l = strings().languages;
          return Object.keys(l).sort().map(function (code) { return { code: code, name: l[code] }; });
        },
        languageChoice: function () { return Object.keys(strings().languages).length > 1; },
        pickLanguage: function () { if (this.language && this.language !== strings().lang) chooseLanguage(this.language); },
        route: function () {
          var s = Alpine.store("app");
          if (!s.ready) return;            // who is here is not known yet: begin() calls this again
          var r = parseHash();
          s.setupNeeded = !!s.setup && (!s.setupSkipped || r.name === "setup");
          // These three are shown in the place of the page that was asked for. The address stays, so that page opens afterwards. A
          // password somebody else chose is changed in the dialog of account.js, over an empty page.
          var first = s.setupNeeded ? "setup" : !s.name ? "login" : s.changePassword ? "password" : "";
          if (first) { s.route = { name: first, arg: "" }; if (first === "password") window.dispatchEvent(new Event("opentag:password")); return; }
          if (r.name === "setup" || r.name === "login") { go("tree"); return; }
          s.route = r;
          window.dispatchEvent(new Event("opentag:route"));
          this.loadPending();
        },
        loadPending: function () {
          var s = Alpine.store("app");
          if (!isIn()) return;
          call("GET", "/api/v1/project/pending").then(function (p) { s.pending = p; }).catch(function () { /* keep */ });
          loadWritesInfo();
          this.loadPair();
        },
        // the node's place in its active and standby pair (RFC 0003), when it has one
        loadPair: function () {
          var s = Alpine.store("app");
          if (!isIn() || isLimited()) return;
          call("GET", "/api/v1/redundancy").then(function (p) { s.pair = p && p.enabled && p.status ? p : null; }).catch(function () { /* keep */ });
        },
        pairShown: function () { return !!Alpine.store("app").pair; },
        pairRole: function () { var p = Alpine.store("app").pair; return p && p.status && p.status.role ? p.status.role : "starting"; },
        pairClass: function () { return this.pairRole() === "active" && !this.pairTls().error ? "banner info" : "banner warn"; },
        // what became of the copy over TLS, when one of the two nodes has it on
        pairTls: function () {
          var p = Alpine.store("app").pair, st = (p && p.status) || {};
          if (st.tls_error) return { error: true, text: tr("pair.tls_failed", { error: st.tls_error }) };
          return { error: false, text: st.tls && st.tls_ok_at ? tr("pair.tls_ok") : "" };
        },
        pairTlsText: function () { return this.pairTls().text; },
        pairText: function () {
          var p = Alpine.store("app").pair;
          if (!p) return "";
          var st = p.status || {}, role = this.pairRole();
          var peer = st.peer_up ? tr("pair.peer_up", { role: tr("pair.role_" + (st.peer_role || "starting")) }) : tr("pair.peer_down");
          return tr("pair." + role, { epoch: st.epoch === undefined ? 0 : st.epoch, peer: peer });
        },
        canSwitch: function () {
          var p = Alpine.store("app").pair;
          return !!p && may("node.operate") && this.pairRole() === "active" && p.witness !== "none" && !!(p.status && p.status.peer_up);
        },
        switchover: function () {
          var self = this;
          if (!window.confirm(tr("pair.confirm_switch"))) return;
          call("POST", "/api/v1/redundancy/switchover").then(function () {
            self.flash(tr("pair.switched"), "ok");
            self.loadPair();
          }).catch(function (e) { self.flash(e.message, "error"); });
        },
        pendingShown: function () { var p = Alpine.store("app").pending; return !!(p && p.available && p.pending_reload); },
        pendingText: function () {
          var p = Alpine.store("app").pending;
          if (!p) return "";
          if (p.disk_valid === false) return tr("pending.disk_invalid", { error: p.error });      // the files were changed by hand and do not load: canReload is false
          var parts = [];
          var c = p.channels || {};
          if (c.changed && c.changed.length) parts.push(tr("pending.changed", { n: c.changed.length, names: c.changed.slice(0, 3).join(", ") + (c.changed.length > 3 ? ", …" : "") }));
          if (c.added && c.added.length) parts.push(tr("pending.added", { n: c.added.length }));
          if (c.removed && c.removed.length) parts.push(tr("pending.removed", { n: c.removed.length }));
          if (p.poller_changed && p.poller_changed.length) parts.push(tr("pending.poller", { fields: p.poller_changed.join(", ") }));
          if (!parts.length) return tr("pending.unspecified");
          var text = tr("pending.text", { parts: parts.join("; ") });
          if (p.restart_needed && p.restart_needed.length) text += " " + tr("pending.restart", { names: p.restart_needed.join(", ") });
          return text;
        },
        canReload: function () { var p = Alpine.store("app").pending; return (mayAll("node.operate") || maySomewhere("project.edit")) && !!p && p.disk_valid !== false; },
        reload: function () {
          var self = this;
          call("POST", "/api/v1/reload").then(function (r) {
            var parts = [];
            ["started", "restarted", "stopped"].forEach(function (k) { if (r[k] && r[k].length) parts.push(tr("reload." + k, { names: r[k].join(", ") })); });
            self.flash(tr("reload.done", { what: parts.length ? parts.join("; ") : tr("reload.nothing") }), "ok");
            changed();
          }).catch(function (e) { self.flash(e.message, "error"); });
        },
        flash: function (message, level) {
          var s = Alpine.store("app");
          s.flash = { message: message, level: level || "ok" };
          if (level === "ok") setTimeout(function () { if (s.flash && s.flash.message === message) s.flash = null; }, 8000);
        },
        flashClass: function () { var f = Alpine.store("app").flash; return "flash flash-" + (f ? f.level : "ok"); },
        flashText: function () { var f = Alpine.store("app").flash; return f ? f.message : ""; },
        closeFlash: function () { Alpine.store("app").flash = null; },
        isIn: isIn,
      });
    });
    function shellFlash(message, level) {
      var s = Alpine.store("app");
      s.flash = { message: message, level: level || "ok" };
      if (level === "ok") setTimeout(function () { if (s.flash && s.flash.message === message) s.flash = null; }, 8000);
    }

    // what the engine says about this stream in the answer to a change of it (it sends where something else sends): it stays until it is closed
    function warnOfStream(r, id) {
      var said = ((r && r.warnings) || []).filter(function (w) { return w.indexOf("stream " + id + ": ") === 0; });
      if (said.length) shellFlash(said.join(" "), "warn");
      return said.length > 0;
    }

    // the desktop app says where it put a file (desktop/src-tauri/src/windows.rs); a browser shows that itself
    document.addEventListener("opentag-saved", function (ev) {
      if (ev.detail) shellFlash(tr("shell.saved", { path: ev.detail }), "ok"); else shellFlash(tr("shell.not_saved"), "error");
    });

    // a view reloads when the route changes while it stays on screen (e.g. device A -> device B)
    function routed(self, load) {
      self._onRoute = function () { load.call(self); };
      window.addEventListener("opentag:route", self._onRoute);
    }
    function unrouted(self) {
      if (self._onRoute) window.removeEventListener("opentag:route", self._onRoute);
      if (self._stop) self._stop();
    }

    // ------------------------------------------------------------ who is signed in (signin.js, account.js)
    // What whoami said, or null when nobody is signed in.
    function enter(me) {
      var s = Alpine.store("app");
      me = me || {};
      s.name = me.name || ""; s.role = me.role || ""; s.may = me.permissions || []; s.at = me.permissions_at || {}; s.stations = me.stations || null; s.open = !!me.open; s.changePassword = !!me.change_password;
      s.writable = !!me.config_writable; s.writableReason = me.config_writable_reason || ""; s.streamsWritable = !!me.streams_writable; s.importWritable = !!me.import_writable;
      s.setup = null; s.ready = true;
    }
    // Who is here: when the page is loaded, and again while the login page waits for the engine. A session that is still in the tab
    // goes on, and the first login is offered where it can be done.
    function begin() {
      var info = null, setup = null;
      return call("GET", "/api/v1/auth-info", { session: "" }).then(function (i) {
        info = i;
        return info.first_login === "here" ? call("GET", "/api/v1/setup", { session: "" }) : null;
      }).then(function (st) {
        if (st && st.needed) setup = st;
        if (info.open) writeSession("");                              // there is no account it could belong to
        var session = readSession();
        return info.open || session ? call("GET", "/api/v1/whoami", { session: session }) : null;
      }).catch(function (e) {
        if (e.status === 401) writeSession("");
        else if (!info || !info.problem) info = null;                 // the engine does not answer as it should
        return null;
      }).then(function (me) {
        enter(me);
        var s = Alpine.store("app");
        s.info = info; s.setup = setup;
        entered();
      });
    }
    function entered() { window.dispatchEvent(new Event("opentag:entered")); }
    var signin = { begin: begin, enter: enter, entered: entered, signInAgain: signInAgain, readSession: readSession, writeSession: writeSession, writeStaged: writeStaged, shellFlash: shellFlash };
    Alpine.data("loginView", function () { return Object.assign({}, helpers, mixin("login", signin)); });
    Alpine.data("setupView", function () { return Object.assign({}, helpers, mixin("setup", signin)); });
    Alpine.data("signInAgain", function () { return Object.assign({}, helpers, mixin("signInAgain", signin)); });
    Alpine.data("accountMenu", function () { return Object.assign({}, helpers, mixin("accountMenu", signin)); });
    Alpine.data("ownPassword", function () { return Object.assign({}, helpers, mixin("ownPassword", signin)); });
    Alpine.data("rolesView", function () { return Object.assign({}, helpers, mixin("roles", { routed: routed, unrouted: unrouted, shellFlash: shellFlash })); });
    Alpine.data("settingsView", function () { return Object.assign({}, helpers, mixin("settings", { routed: routed, unrouted: unrouted, shellFlash: shellFlash })); });
    Alpine.data("historyView", function () { return Object.assign({}, helpers, mixin("history", { routed: routed, unrouted: unrouted, shellFlash: shellFlash })); });
    Alpine.data("usersView", function () { return Object.assign({}, helpers, mixin("users", { routed: routed, unrouted: unrouted, shellFlash: shellFlash })); });

    // ------------------------------------------------------------ the page Writes, and the dialogs of the write path (writes.js)
    Alpine.data("copyDialog", function () { return Object.assign({}, helpers, mixin("streamcopy", { shellFlash: shellFlash })); });
    Alpine.data("moveDialog", function () { return Object.assign({}, helpers, mixin("move")); });
    Alpine.data("channelDialog", function () { return Object.assign({}, helpers, mixin("line")); });
    Alpine.data("traceView", function () { return Object.assign({}, helpers, mixin("trace", {})); });
    Alpine.data("writesView", function () { return Object.assign({}, helpers, mixin("writes", { shellFlash: shellFlash, routed: routed, unrouted: unrouted, loadWritesInfo: loadWritesInfo })); });
    Alpine.data("writeDialogs", function () { return Object.assign({}, helpers, mixin("writeDialogs", { loadWritesInfo: loadWritesInfo, newKey: newKey, shellFlash: shellFlash })); });

    // ------------------------------------------------------------ dashboard
    // the rows of a page that lists the devices below their channels: `{key, ch, n}` for a channel, `{key, ch, d, name}` for a device of it
    function channelsAndDevices(channels, keep) {
      var out = [];
      (channels || []).forEach(function (ch) {
        var devices = keep ? ch.devices.filter(keep) : ch.devices;
        if (devices.length || !keep) out.push({ key: "ch:" + ch.name, ch: ch, n: devices.length });
        devices.forEach(function (d) { out.push({ key: d.id, ch: ch, d: d, name: d.id.indexOf(ch.name + "/") === 0 ? d.id.slice(ch.name.length + 1) : d.id }); });
      });
      return out;
    }
    Alpine.data("dashboardView", function () {
      return Object.assign({}, helpers, {
        data: null, q: "", error: "",
        init: function () {
          var self = this;
          this.load();
          this._stop = poll(function () { self.load(); }, 5000);
        },
        destroy: function () { unrouted(this); },
        load: function () {
          var self = this;
          return call("GET", "/api/v1/status").then(function (d) {
            self.data = d; self.error = "";
            if (d.config) Alpine.store("app").pending = d.config;
          }).catch(function (e) { self.error = e.message; });
        },
        health: function () { return (this.data && this.data.health) || { devices: {} }; },
        mqttText: function () { return tr(this.health().mqtt_connected ? "dashboard.mqtt_up" : "dashboard.mqtt_down"); },
        mqttClass: function () { return "value " + (this.health().mqtt_connected ? "ok" : "bad"); },
        outboxClass: function () { return "value" + (this.health().saf_queue > 100 ? " warn" : ""); },
        stateCount: function (s) { var d = this.health().devices || {}; return d[s] || 0; },
        rows: function () {
          var q = this.q.trim().toLowerCase();
          return channelsAndDevices(this.data && this.data.channels, function (d) {
            return !q || (d.id + " " + d.driver + " " + (d.state || "offline")).toLowerCase().indexOf(q) !== -1;
          });
        },
        noChannels: function () { return !!this.data && !(this.data.channels || []).length; },
        errorsText: function (d) { return d.errors === null || d.errors === undefined ? "—" : String(d.errors); },
      });
    });

    var VALUES_WHOLE = 500;            // a device with more tags is asked for the values of the rows in view only (D-797)
    // the values of these tags of a device, in as many requests as their names need
    function valuesOfTags(id, names) {
      var asks = [];
      names.forEach(function (n) {
        var last = asks.length - 1, one = "tag=" + enc(n);
        if (last < 0 || asks[last].length + one.length > 4000) asks.push(one); else asks[last] += "&" + one;
      });
      return Promise.all(asks.map(function (q) { return call("GET", "/api/v1/devices/" + encId(id) + "/values?" + q); })).then(function (r) { return Object.assign.apply(null, [{}].concat(r)); });
    }

    // ------------------------------------------------------------ device page
    Alpine.data("deviceView", function () {
      var shown = [], asked = {}, soon = null;      // the tags that the list draws; the ones whose values were asked for last
      var tags = 0, since = 0;                      // how many tags there were, and how often only some values were read, since all were
      return Object.assign({}, helpers, {
        id: "", detail: null, names: [], values: {}, plan: null, ident: null, readNote: "", missing: false, error: "", busy: false,
        init: function () {
          var self = this;
          routed(this, this.load);
          this.load();
          this._stop = poll(function () { return self.refresh(); }, 2000);
        },
        destroy: function () { clearTimeout(soon); unrouted(this); },
        load: function () {
          var r = Alpine.store("app").route;
          if (r.name !== "device") return;
          this.id = r.arg; this.detail = null; this.names = []; this.values = {}; shown = []; this.plan = null; this.ident = null;
          this.readNote = ""; this.missing = false; this.error = "";
          var self = this;
          this.refresh();
          call("GET", "/api/v1/devices/" + encId(this.id) + "/plan").then(function (p) { self.plan = p; }).catch(function () {});
          this.loadIdentity();
        },
        refresh: function () {
          var self = this, id = this.id, base = "/api/v1/devices/" + encId(id);
          if (!id || this.missing) return;
          return call("GET", base + "/status").then(function (d) {
            if (self.id !== id) return;
            self.detail = d;
            // all values also tell which tags there are, so they are read now and then, and when the number of tags is another
            if (d.tags > VALUES_WHOLE && self.names.length && d.tags === tags && since < 15) { since += 1; return self.readShown(); }
            return call("GET", base + "/values").then(function (v) {
              if (self.id !== id) return;
              tags = d.tags; since = 0; asked = v;
              self.names = Object.keys(v).sort(); self.values = v;
            });
          }).catch(function (e) {
            if (self.id !== id) return;
            if (e.status === 404) self.missing = true; else self.error = e.message;
          });
        },
        // the values of the tags in view (D-817)
        readShown: function () {
          var self = this, id = this.id, names = shown;
          asked = {};
          names.forEach(function (n) { asked[n] = true; });
          return valuesOfTags(id, names).then(function (v) {
            if (self.id !== id) return;
            if (names.some(function (n) { return !v[n]; })) tags = 0;      // one is gone: which are there is read again
            var all = {};
            shown.forEach(function (n) { var one = v[n] || self.values[n]; if (one) all[n] = one; });
            self.values = all;
          });
        },
        // what the list is about to draw; a value that nobody asked for yet is, when the list has stood still for a moment
        drawn: function (part) {
          var self = this;
          shown = part.slice();
          if (shown.some(function (n) { return !asked[n]; })) {
            clearTimeout(soon);
            soon = setTimeout(function () { if (self.names.length) self.readShown().catch(function (e) { self.error = e.message; }); }, 100);
          }
          return part;
        },
        liveOf: function (name) { return this.values[name] || {}; },
        loadIdentity: function (refresh) {
          var self = this;
          this.ident = null;
          call("GET", "/api/v1/devices/" + encId(this.id) + "/identity" + (refresh ? "?refresh=true" : "")).then(function (i) {
            self.ident = { connected: i.connected, error: i.error || "", rows: Object.keys(i.identity || {}).sort().map(function (k) { return { key: k, value: i.identity[k] }; }) };
          }).catch(function (e) { self.ident = { connected: false, error: e.message, rows: [] }; });
        },
        readOnce: function () {
          var self = this;
          this.busy = true;
          call("POST", "/api/v1/devices/" + encId(this.id) + "/read-once").then(function () {
            self.readNote = tr("device.read_once_at", { time: new Date().toLocaleTimeString(strings().lang) });
            self.refresh();
          }).catch(function (e) { shellFlash(tr("device.read_once_failed", { error: e.message }), "error"); }).then(function () { self.busy = false; });
        },
        qualityCount: function (q) { return (this.detail && this.detail.qualities && this.detail.qualities[q]) || 0; },
        countsText: function () {
          var self = this, parts = [tr("common.n_quality", { n: this.qualityCount("good"), quality: "good" })];
          ["bad_comm", "bad_config", "bad_decode", "stale"].forEach(function (q) { var n = self.qualityCount(q); if (n) parts.push(tr("common.n_quality", { n: n, quality: q })); });
          return parts.join(" · ");
        },
        subtitle: function () {
          var d = this.detail;
          if (!d) return "";
          var text = tr("device.subtitle", { driver: d.driver, host: d.host, port: d.port, topic: d.topic, sub: d.sub_device_id || tr("common.none") });
          return d.enabled ? text : text + " · " + tr("device.disabled");
        },
        planText: function () {
          var p = this.plan;
          if (!p || p.plan_error) return "";
          return tr("device.plan_text", { tags: p.enabled_tags, blocks: p.blocks, requests: p.wire_requests,
                                          ms: Math.round(p.est_cycle_ms), pct: Math.round(p.load * 100) });
        },
        invalidRows: function () { var inv = (this.plan && this.plan.invalid) || {}; return Object.keys(inv).sort().map(function (k) { return { name: k, reason: inv[k] }; }); },
        blockRows: function () { return (this.plan && this.plan.block_plan) || []; },
      });
    });

    // ------------------------------------------------------------ Quick Client (live values)
    Alpine.data("quickView", function () {
      // the socket and the row index live outside Alpine's reactive state (a proxied WebSocket breaks)
      var sock = null, index = {}, retry = null, failures = 0, everOpen = false, closing = false, stopPoll = null, onSignedIn = null;
      return Object.assign({}, helpers, {
        channels: [], q: "", tq: "", id: "", rows: [], loaded: false, version: 0, unavailable: "", error: "",
        devError: "", busy: false, readNote: "", mode: "connecting", now: Date.now(), config: {},
        init: function () {
          var self = this;
          routed(this, this.select);
          this.loadDevices();
          this._stop = poll(function () { self.loadDevices(); }, 10000);
          this._clock = setInterval(function () { self.now = Date.now(); }, 1000);
          this.select();
          this.connect();
          // Somebody signed in again: the feed does not wait for its next try. Until then there is none, for the engine would refuse it.
          onSignedIn = function () { if (retry) { clearTimeout(retry); retry = null; self.connect(); } };
          window.addEventListener("opentag:signedin", onSignedIn);
        },
        destroy: function () {
          closing = true;
          unrouted(this);
          window.removeEventListener("opentag:signedin", onSignedIn);
          clearInterval(this._clock);
          if (retry) clearTimeout(retry);
          if (stopPoll) stopPoll();
          if (sock) closeLive(sock);
          sock = null;
        },
        // --- devices
        loadDevices: function () {
          var self = this;
          call("GET", "/api/v1/status").then(function (d) { self.channels = d.channels || []; self.devError = ""; })
            .catch(function (e) { self.devError = e.message; });
        },
        // a tag of any device: its device opens with the table on that tag; a system tag is shown in the project tree
        pickTag: function () {
          var self = this;
          pickTags({ title: tr("quick.pick"), system: true, done: function (l) {
            var tag = l[0], parts = tag.path.split("/");
            if (tag.system) { go("tree", "sys/" + tag.path); return; }
            self.tq = parts.slice(2).join("/");
            go("quick", parts.slice(0, 2).join("/"));
          } });
        },
        tree: function () {
          var q = this.q.trim().toLowerCase();
          return channelsAndDevices(this.channels, function (d) { return !q || d.id.toLowerCase().indexOf(q) !== -1; });
        },
        stateDot: function (s) { return "dot state-" + (s || "offline"); },
        select: function () {
          var r = Alpine.store("app").route;
          if (r.name !== "quick") return;
          this.id = r.arg; this.rows = []; index = {}; this.loaded = false; this.version = 0;
          this.unavailable = ""; this.error = ""; this.readNote = ""; this.config = {};
          if (!this.id) { this.subscribe(); return; }
          var self = this, id = this.id;
          // address and type from the configuration (best effort: the feed works without it)
          call("GET", "/api/v1/devices/" + encId(id) + "/tags").then(function (t) {
            if (self.id !== id) return;
            var cfg = {};
            (t.tags || []).forEach(function (tag) { cfg[tag.name] = tag; });
            self.config = cfg;
            self.rows.forEach(function (row) { self.describe(row); });
          }).catch(function () { /* no config directory, or not in the config */ });
          this.subscribe();
          if (this.mode === "polling") this.pollOnce();
        },
        describe: function (row) {
          var c = this.config[row.tag];
          row.address = c ? c.address : ""; row.dtype = c ? c.dtype : "";
        },
        // --- the socket
        connect: function () {
          var self = this;
          if (closing) return;
          try { sock = openLive(); } catch (e) { this.fallback(); return; }
          this.mode = "connecting";
          sock.onopen = function () { everOpen = true; failures = 0; self.mode = "live"; self.subscribe(); };
          sock.onmessage = function (ev) {
            var m;
            try { m = JSON.parse(ev.data); } catch (e) { return; }
            self.receive(m);
          };
          sock.onclose = function () {
            sock = null;
            if (closing) return;
            failures += 1;
            // never opened three times in a row: the live feed cannot be reached; poll the REST API instead
            if (!everOpen && failures >= 3) { self.fallback(); return; }
            self.mode = "connecting";
            retry = setTimeout(function () { if (signingIn()) return; retry = null; self.connect(); }, Math.min(15000, 1000 * Math.pow(2, failures - 1)));
          };
        },
        subscribe: function () {
          if (!sock || sock.readyState !== 1) return;
          sock.send(JSON.stringify({ subscribe: { devices: this.id ? [this.id] : [] } }));
        },
        receive: function (m) {
          if (m.type === "error") { this.error = m.detail; return; }
          if (m.device !== this.id) return;
          if (m.type === "unavailable") { this.unavailable = m.detail; this.rows = []; index = {}; this.loaded = true; return; }
          if (m.type === "snapshot") { this.unavailable = ""; this.version = m.version; this.replace(m.changes); return; }
          if (m.type === "changes" && m.version > this.version) {
            this.version = m.version;
            var self = this;
            m.changes.forEach(function (c) { self.apply(c.tag, c); });
          }
        },
        replace: function (list) {
          var self = this, now = Date.now();
          var rows = list.map(function (c) {
            var old = index[c.tag];
            var row = { tag: c.tag, value: c.value, quality: c.quality, ts: c.source_ts, updates: old ? old.updates : 0,
                        changedAt: 0, address: "", dtype: "" };
            if (old && (old.value !== c.value || old.quality !== c.quality || old.ts !== c.source_ts)) { row.updates += 1; row.changedAt = now; }
            self.describe(row);
            return row;
          });
          rows.sort(function (a, b) { return a.tag < b.tag ? -1 : (a.tag > b.tag ? 1 : 0); });
          this.rows = rows;
          index = {};
          this.rows.forEach(function (r) { index[r.tag] = r; });    // the reactive rows
          this.loaded = true;
        },
        apply: function (tag, tv) {
          var row = index[tag];
          if (!row) return;
          if (row.value === tv.value && row.quality === tv.quality && row.ts === tv.source_ts) return;
          row.value = tv.value; row.quality = tv.quality; row.ts = tv.source_ts;
          row.updates += 1; row.changedAt = Date.now();
        },
        // --- REST fallback (when /api/v1/ws does not open)
        fallback: function () {
          var self = this;
          this.mode = "polling";
          if (stopPoll) return;
          this.pollOnce();
          stopPoll = poll(function () { self.pollOnce(); }, 2000);
        },
        pollOnce: function () {
          var self = this, id = this.id;
          if (!id) return;
          call("GET", "/api/v1/devices/" + encId(id) + "/values").then(function (v) {
            if (self.id !== id) return;
            self.unavailable = "";
            var list = Object.keys(v).map(function (k) { return { tag: k, value: v[k].value, quality: v[k].quality, source_ts: v[k].source_ts }; });
            if (!self.loaded || list.length !== self.rows.length) self.replace(list);
            else list.forEach(function (c) { self.apply(c.tag, c); });
          }).catch(function (e) {
            if (self.id !== id) return;
            if (e.status === 404) { self.unavailable = e.message; self.rows = []; index = {}; self.loaded = true; } else self.error = e.message;
          });
        },
        modeText: function () { return tr("quick.mode_" + this.mode); },
        modeClass: function () { return "badge mode-" + this.mode; },
        modeTitle: function () {
          return tr("quick.title_" + this.mode);
        },
        // --- demand read
        readDisabled: function () { return this.busy || !!this.unavailable; },
        readNow: function () {
          var self = this, id = this.id;
          this.busy = true; this.readNote = "";
          call("POST", "/api/v1/devices/" + encId(id) + "/read-once").then(function (v) {
            if (self.id !== id) return;
            Object.keys(v).forEach(function (k) { self.apply(k, v[k]); });
            self.readNote = tr("quick.read_now_at", { time: new Date().toLocaleTimeString(strings().lang) });
          }).catch(function (e) { shellFlash(tr("quick.read_now_failed", { error: e.message }), "error"); }).then(function () { self.busy = false; });
        },
        // --- table
        shown: function () {
          var q = this.tq.trim().toLowerCase(), rows = Alpine.raw(this.rows), config = this.config;
          return q ? rows.filter(function (r) { return r.tag.toLowerCase().indexOf(q) !== -1 || ((config[r.tag] || {}).address || "").toLowerCase().indexOf(q) !== -1; }) : rows;
        },
        countsText: function () {
          var counts = {}, parts = [];
          this.rows.forEach(function (r) { counts[r.quality] = (counts[r.quality] || 0) + 1; });
          parts.push(tr("quick.tags_n", { n: this.rows.length }));
          ["good", "bad_comm", "bad_config", "bad_decode", "stale"].forEach(function (q) { if (counts[q]) parts.push(tr("common.n_quality", { n: counts[q], quality: q })); });
          return parts.join(" · ");
        },
        rowClass: function (r) { return this.now - r.changedAt < 1500 ? "changed" : ""; },
        valueClass: function (r) { return "num" + (r.quality === "good" ? "" : " old-value"); },
        tsText: function (r) { return r.ts ? String(r.ts).replace("T", " ").replace(/(\.\d{3})\d*/, "$1") : tr("time.never"); },
        ageSeconds: function (r) { var t = r.ts ? Date.parse(r.ts) : NaN; return isNaN(t) ? null : Math.max(0, (this.now - t) / 1000); },
        age: function (r) {
          var s = this.ageSeconds(r);
          if (s === null) return "—";
          if (s < 60) return tr("unit.s", { n: Math.floor(s) });
          if (s < 3600) return tr("unit.min", { n: Math.floor(s / 60) });
          if (s < 172800) return tr("unit.h", { n: Math.floor(s / 3600) });
          return tr("unit.d", { n: Math.floor(s / 86400) });
        },
        ageClass: function (r) { var s = this.ageSeconds(r); return "small nowrap" + (s !== null && s > 60 ? " age-old" : ""); },
      });
    });

    // ------------------------------------------------------------ project tree (KEPServerEX-style)
    // Channels > Devices > Tags (plus the _System tags) on the left, the properties of the selected node on the
    // right: the configuration joined with /api/v1/status, /devices/<id>/values and /system/tags. An admin edits the
    // project here. The route is #/tree/<kind>/<path>: ch/<channel>, dev/<channel>/<device>,
    // tag/<channel>/<device>/<tag>, sys, sys/<path>.
    // KEPServerEX's data type names, for tag CSV files exported from it
    var KEP_DTYPES = { boolean: "bool", short: "int16", word: "uint16", long: "int32", dword: "uint32", llong: "int64", qword: "uint64", float: "float32", double: "float64", string: "string",
                       char: "int8", byte: "uint8", bcd: "bcd16", lbcd: "bcd32", date: "date" };
    // a driver without 8-bit reads takes KEPServerEX Char and Byte as the 16-bit type, as the server's own import does
    var KEP_WIDER = { int8: "int16", uint8: "uint16" };
  // An array tag's shape (D-471) as text: "4" or "2 x 3"; and as typed: "4", "2 x 3", "2,3", "[2][3]". null: not a shape.
  function arrayText(a) { return a && a.length ? a.join(" x ") : ""; }
  function arraySuffix(a) { return a && a.length ? "[" + a.join("][") + "]" : ""; }
  function parseArrayShape(text) {
    var m = /^\[?\s*(\d{1,5})\s*\]?(?:\s*[x*,]?\s*\[?\s*(\d{1,5})\s*\]?)?$/i.exec(String(text).trim());
    if (!m) return null;
    var dims = [parseInt(m[1], 10)];
    if (m[2] !== undefined) dims.push(parseInt(m[2], 10));
    return dims.every(function (n) { return n >= 1; }) ? dims : null;
  }
    // one CSV (or tab/semicolon separated) text as rows of cells: quotes, doubled quotes, CRLF and a BOM are handled
    function parseCsv(text) {
      text = String(text || "").replace(/^\uFEFF/, "");
      var first = text.split(/\r?\n/)[0] || "";
      var delim = ",";
      [["\t", /\t/g], [";", /;/g]].forEach(function (d) { if ((first.match(d[1]) || []).length > (first.match(/,/g) || []).length && delim === ",") delim = d[0]; });
      var rows = [], row = [], cell = "", q = false, i, c;
      for (i = 0; i < text.length; i++) {
        c = text[i];
        if (q) {
          if (c === '"') { if (text[i + 1] === '"') { cell += '"'; i++; } else q = false; } else cell += c;
        } else if (c === '"') q = true;
        else if (c === delim) { row.push(cell); cell = ""; }
        else if (c === "\n" || c === "\r") { if (c === "\r" && text[i + 1] === "\n") i++; row.push(cell); cell = ""; rows.push(row); row = []; }
        else cell += c;
      }
      if (cell !== "" || row.length) { row.push(cell); rows.push(row); }
      return rows.filter(function (r) { return r.some(function (x) { return String(x).trim() !== ""; }); });
    }
    function csvCell(v) { v = v === undefined || v === null ? "" : String(v); return /[",\r\n]/.test(v) ? '"' + v.replace(/"/g, '""') + '"' : v; }
    var DEVICE_DEFAULTS = { port: "", scan_ms: 1000, min_scan_ms: 1000, timeout_ms: 3000, retries: 2, demote_after: 3, demote_for_ms: 30000 };
    // a device that is read on demand and was not asked yet, or answered: that is no fault, so not "offline"
    function devState(d) { return d.scan_mode === "demand" && d.state === "offline" && !d.errors && !d.last_error ? "demand" : d.state; }
    var SYS_PAGE = 200;                // system tags asked for at once (D-796)
    var TREE_REFRESH_DEVICES = 25;     // expanded devices refreshed at once
    var TREE_LOAD_ALL = 60;            // devices loaded to search their tags
    function treeRow(key, kind, depth, label, extra) {
      return Object.assign({ key: key, kind: kind, depth: depth, cls: "tree-row d" + depth, label: label, expandable: false, open: false, state: "", quality: "", hint: "", href: "", selected: false, level: depth + 1 }, extra);
    }
    Alpine.data("treeView", function () {
      var cfgInflight = {};                                            // device configs being fetched
      var inView = { tree: {}, pane: {}, sys: {} };                    // what the lists draw: tags by device; pages of system tags by list
      var asked = {}, soon = {};                                       // the tags of a large device that were asked for; what is to be loaded in a moment
      var namesOf = new WeakMap(), markSet = new WeakMap();
      var chMemo = { data: null, devs: null, chs: null, value: [] };   // channelList() is called a lot per render
      return Object.assign({}, helpers, {
        data: null, error: "", q: "", initialOpen: false, opened: {}, devs: {}, cfgKnown: false, sys: {}, sysN: {}, sysAt: {}, sysTag: undefined, diag: { scope: "", items: {} },
        cfgDevices: {}, cfgChannels: {}, cfgRevision: "", cfg: {}, cfgTags: {}, sel: { kind: "root", id: "", tag: "", path: "" },
        menu: "", ctx: { open: false, kind: "", href: "" }, dlg: { open: false, tab: "general", kind: "" }, logOpen: true,
        events: [], eventsState: "loading", evMin: "info", evTab: "events", traceReady: false, hint: "",
        wr: { open: false, mode: "", what: "channel", name: "", enabled: true, busy: false, error: "", errors: [], fieldError: "", info: "" },
        gd: { open: false, mode: "", device: "", path: "", parent: "", name: "", description: "", enabled: true, scan: "", recursive: false, tags: 0, groups: 0, busy: false, error: "", errors: [], done: "", notes: [] },
        devDlg: { open: false, mode: "", channel: "", id: "", orig: null, f: {}, errors: {}, error: "", busy: false, test: "", testClass: "" },
        tagDlg: { open: false, mode: "", device: "", name: "", orig: null, f: {}, bulk: "", errors: {}, error: "", busy: false },
        dtypeNames: DTYPES,
        driverCat: [], driversLoaded: false, drvInfo: {}, drvLoading: {}, theme: "", paneFilter: "",
        marks: [], marksDev: "", anchor: "",                                      // tags picked together in the table (ctrl/shift-click)
        edit: { open: false, dev: "", name: "", col: "", text: "", busy: false },  // the table cell being edited in place
        init: function () {
          var self = this;
          this.theme = readPref(THEME_KEY) || "";
          applyTheme(this.theme);
          this._fit = function () { self.fit(); };
          window.addEventListener("resize", this._fit);
          if (window.ResizeObserver) { this._ro = new ResizeObserver(this._fit); this._ro.observe(document.body); }      // banners appear after the first paint
          this._key = function (e) { self.onGlobalKey(e); };
          window.addEventListener("keydown", this._key);
          this.restoreSizes();
          setTimeout(function () { self.fit(); }, 0);
          this.loadEvents();
          this._stopEvents = poll(function () { var r = self.loadEvents(); self.fit(); return r; }, 5000);
          routed(this, this.select);
          this.select();
          this.loadStatus();
          this.loadSystem();
          this.loadConfig();
          this._stopStatus = poll(function () { return self.loadStatus(); }, 5000);
          this._stopCfg = poll(function () { return self.loadConfig(); }, 10000);
          this._stopDevs = poll(function () { self.refreshDevices(); }, 2000);
          this.drvInit();
        },
        destroy: function () {
          if (this._fit) window.removeEventListener("resize", this._fit);
          if (this._ro) this._ro.disconnect();
          if (this._key) window.removeEventListener("keydown", this._key);
          if (this._stopEvents) this._stopEvents();
          this.endDrag();
          this.drvDestroy();
          this.closeDiscover();
          Object.keys(soon).forEach(function (k) { clearTimeout(soon[k]); });
          if (this._stopStatus) this._stopStatus(); if (this._stopDevs) this._stopDevs(); if (this._stopCfg) this._stopCfg(); unrouted(this); },

        // ---- route -> selection
        select: function () {
          var r = Alpine.store("app").route;
          if (r.name !== "tree") return;
          var parts = r.arg ? r.arg.split("/") : [];
          var kind = parts[0] || "root", s = { kind: "root", id: "", tag: "", path: "" };
          if (kind === "ch" && parts.length >= 2) { s.kind = "channel"; s.id = parts.slice(1).join("/"); }
          else if (kind === "dev" && parts.length >= 3) { s.kind = "device"; s.id = parts[1] + "/" + parts[2]; }
          else if (kind === "tag" && parts.length >= 4) { s.kind = "tag"; s.id = parts[1] + "/" + parts[2]; s.tag = parts.slice(3).join("/"); }
          else if (kind === "sys") { s.kind = parts.length > 1 ? "systag" : "sys"; s.path = parts.slice(1).join("/"); }
          else if (kind === "advanced") { s.kind = kind; s.derived = parts.slice(1).join("/"); }
          else if (kind === "aliases" || kind === "events") { s.kind = kind; }
          this.sel = s;
          if (this.marksDev !== s.id) { this.marks = []; this.marksDev = ""; this.anchor = ""; }
          if (this.edit.open && this.edit.dev !== s.id) this.edit = { open: false, dev: "", name: "", col: "", text: "", busy: false };
          var o = Object.assign({}, this.opened);
          o.root = true;
          if (s.kind === "channel" || s.kind === "device" || s.kind === "tag") o["ch:" + this.channelOf(s.id)] = true;
          if (s.kind === "device" || s.kind === "tag") o["dev:" + s.id] = true;
          if (s.kind === "tag") this.groupKeys(s.id, s.tag).forEach(function (k) { o[k] = true; });
          if (s.kind === "sys" || s.kind === "systag") o.sys = true;
          this.opened = o;
          if (s.kind === "systag") { this.sysTag = undefined; this.sysFind(this.q); this.sysFind(this.paneFilter); this.loadSystem(); }
          if (s.id && (s.kind === "device" || s.kind === "tag")) this.loadDevice(s.id);
          this.loadDiagnostics();
        },
        // "Pump.Motor.Speed" lives in the groups "Pump" and "Pump.Motor" (TAG-14: groups come from dotted names)
        groupKeys: function (id, tag) {
          var parts = String(tag).split("."), keys = [], prefix = "";
          for (var i = 0; i < parts.length - 1; i += 1) { prefix += parts[i] + "."; keys.push("grp:" + id + "/" + prefix); }
          return keys;
        },
        channelOf: function (id) { var i = String(id).indexOf("/"); return i === -1 ? String(id) : String(id).slice(0, i); },

        // ---- data
        loadStatus: function () {
          var self = this;
          return call("GET", "/api/v1/status").then(function (d) {
            self.data = d; self.error = "";
            if (!self.initialOpen) {
              self.initialOpen = true;
              var o = Object.assign({}, self.opened);
              (d.channels || []).forEach(function (c) { if (o["ch:" + c.name] === undefined) o["ch:" + c.name] = true; });
              self.opened = o;
            }
          }).catch(function (e) { self.error = e.message; });
        },
        // The system tags of a project can be many, so only the pages in view are asked for (D-796). A list of them is known by its filter:
        // `sysN` says how many it has, `sys` has its pages, `sysAt` the place of the tag that the address names.
        loadSystem: function () {
          var self = this, path = this.sel.path;
          if (isLimited()) return Promise.resolve();
          Object.keys(inView.sys).forEach(function (which) { var v = inView.sys[which]; v.pages.forEach(function (p) { self.sysAsk(v.q, p); }); });
          if (this.sel.kind === "systag") call("GET", "/api/v1/system/tags?limit=1&prefix=" + enc(path)).then(function (r) {
            if (self.sel.path === path) self.sysTag = r.items[0] && r.items[0].path === path ? r.items[0] : null;
          }).catch(function () { /* keep */ });
          return this.sysAsk("", 0);
        },
        sysAsk: function (q, page, at) {
          var self = this, key = q + "\n" + (at || page);
          if (cfgInflight[key]) return cfgInflight[key];
          cfgInflight[key] = call("GET", "/api/v1/system/tags?limit=" + SYS_PAGE + "&offset=" + page * SYS_PAGE + "&q=" + enc(q) + (at ? "&at=" + enc(at) : "")).then(function (r) {
            var used = Object.keys(inView.sys).map(function (w) { return inView.sys[w].q; }), pages = {}, all = {};
            if (self.sysN[q] === r.total) Object.assign(pages, self.sys[q]);                  // of a list that got longer every place is another one
            else { var n = Object.assign({}, self.sysN); n[q] = r.total; self.sysN = n; }
            pages[r.offset / SYS_PAGE] = r.items;
            Object.keys(self.sys).forEach(function (k) { if (!k || used.indexOf(k) !== -1) all[k] = self.sys[k]; });
            all[q] = pages;
            self.sys = all;
            return r;
          }).catch(function () { /* an engine that does not have them, or no answer: the next round asks again */ })
            .then(function (r) { delete cfgInflight[key]; return r; });
          return cfgInflight[key];
        },
        sysFind: function (q) {
          var self = this, path = this.sel.path;
          q = this.sysFilter(q);
          if (!isLimited()) this.sysAsk(q, 0, path).then(function (r) {
            var i = r ? r.items.findIndex(function (t) { return t.path === path; }) : -1, at = Object.assign({}, self.sysAt);
            if (self.sel.path !== path) return;
            at[q] = i < 0 ? "" : "sys:" + (r.offset + i);
            self.sysAt = at;
          });
        },
        sysFilter: function (q) { return q.trim().toLowerCase().slice(0, 200); },
        // an entry for each system tag that the filter lets through: its place is all that is known of most
        sysItems: function (which, q) {
          q = this.sysFilter(q);
          var n = this.sysN[q], out = [];
          if (n === undefined && !isLimited()) { inView.sys[which] = { q: q, pages: [0] }; this.later("sys"); }
          for (var i = 0; i < n; i += 1) out.push({ key: "sys:" + i, level: 2, i: i });
          return out;
        },
        // the tags at these entries, null for one that is still to come
        sysPart: function (which, q, part) {
          var pages, want = {};
          q = this.sysFilter(q);
          pages = this.sys[q] || {};
          var out = part.map(function (e) { var p = Math.floor(e.i / SYS_PAGE); want[p] = true; return (pages[p] && pages[p][e.i % SYS_PAGE]) || null; });
          want = Object.keys(want).map(Number);
          inView.sys[which] = { q: q, pages: want };
          if (want.some(function (p) { return !pages[p]; })) this.later("sys");
          return out;
        },
        // What came into view is asked for when the list has stood still for a moment. `what` is "sys", or a device.
        later: function (what) {
          var self = this;
          clearTimeout(soon[what]);
          soon[what] = setTimeout(function () {
            if (what !== "sys") { self.loadDevice(what); return; }
            Object.keys(inView.sys).forEach(function (which) {
              var v = inView.sys[which];
              v.pages.forEach(function (p) { if (!self.sys[v.q] || !self.sys[v.q][p]) self.sysAsk(v.q, p); });
            });
          }, 100);
        },
        loadConfig: function () {
          var self = this, asked = changes;
          // the menus of an admin ask which drivers can look for devices
          if (may("project.edit") || may("devices.probe")) this.loadDrivers();
          return Promise.all([call("GET", "/api/v1/devices"), call("GET", "/api/v1/channels")]).then(function (r) {
            if (asked !== changes) return self.loadConfig();
            var devs = {}, chs = {};
            (r[0].devices || []).forEach(function (d) { devs[d.id] = d; });
            (r[1].channels || []).forEach(function (c) { chs[c.name] = c; });
            self.atRevision(r[0].revision || "");
            self.cfgDevices = devs; self.cfgChannels = chs; self.cfgKnown = true;
            self.pruneGone();
          }).catch(function () { /* an engine without the configuration read routes: the tree shows what is polled */ });
        },
        // The project is at another revision. The first one makes nothing stale; after a later one the shown devices are asked for
        // again now, not at the next round.
        atRevision: function (rev) {
          if (rev === this.cfgRevision) return;
          var self = this, first = !this.cfgRevision, shown = Object.keys(this.cfg);
          this.cfgRevision = rev;
          if (first) return;
          this.cfg = {}; this.cfgTags = {};
          shown.slice(0, TREE_REFRESH_DEVICES).forEach(function (id) { self.loadDeviceConfig(id); });
        },
        // a device removed from the configuration is gone from the tree even while the running engine still polls it (until Reload):
        // its cached values, its expanded state and its configuration are dropped
        pruneGone: function () {
          var self = this, gone = Object.keys(this.devs).filter(function (id) { return !self.cfgDevices[id]; });
          var open = Object.keys(this.opened).filter(function (k) { return k.indexOf("dev:") === 0 && !self.cfgDevices[k.slice(4)]; });
          if (gone.length) { var m = Object.assign({}, this.devs); gone.forEach(function (id) { delete m[id]; }); this.devs = m; }
          if (open.length) { var o = Object.assign({}, this.opened); open.forEach(function (k) { delete o[k]; }); this.opened = o; }
        },
        loadDeviceConfig: function (id) {
          var self = this, asked = changes;
          if (this.cfg[id] !== undefined || cfgInflight[id]) return;
          cfgInflight[id] = true;
          call("GET", "/api/v1/devices/" + encId(id)).then(function (r) {
            if (asked !== changes) return;
            if (!self.cfgRevision) self.atRevision(r.revision || "");      // the lists are slower: its dialog can be saved all the same
            var d = r.device || false, idx = {};
            if (d) (d.tags || []).forEach(function (t) { idx[t.name] = t; });
            var m = Object.assign({}, self.cfg), t = Object.assign({}, self.cfgTags);
            m[id] = d; t[id] = idx;
            self.cfg = m; self.cfgTags = t;
            if (d && d.driver) self.ensureDriverInfo(d.driver);      // what the driver offers (browse, address help) is asked for once
          }).catch(function () {
            var m = Object.assign({}, self.cfg);
            m[id] = false;
            self.cfg = m;
          }).then(function () {
            delete cfgInflight[id];
            if (asked !== changes) self.loadDeviceConfig(id);
          });
        },
        // the tags of a device that a list draws, and the selected one
        tagsInView: function (id) {
          var names = {};
          (inView.tree[id] || []).concat(inView.pane[id] || [], this.sel.kind === "tag" && this.sel.id === id ? [this.sel.tag] : []).forEach(function (n) { names[n] = true; });
          return names;
        },
        // the values of a device: all of them, or of a large one those in view
        valuesOf: function (id, tags) {
          delete asked[id];
          if (tags <= VALUES_WHOLE || this.cfg[id] === false) return call("GET", "/api/v1/devices/" + encId(id) + "/values");
          asked[id] = this.tagsInView(id);
          return valuesOfTags(id, Object.keys(asked[id]));
        },
        // the value of a tag that a list is about to draw
        valueInView: function (which, id, name) {
          var e = this.devs[id];
          (inView[which][id] = inView[which][id] || []).push(name);
          if (asked[id] && !asked[id][name]) this.later(id);
          return (e && e.values && e.values[name]) || null;
        },
        loadDevice: function (id) {
          var self = this, status = call("GET", "/api/v1/devices/" + encId(id) + "/status"), known = this.cfgDevices[id];
          this.loadDeviceConfig(id);
          var values = known ? this.valuesOf(id, known.tags) : status.then(function (d) { return self.valuesOf(id, d.tags); });
          return Promise.all([status, values]).then(function (r) {
            var values = r[1], names = asked[id] ? [] : Object.keys(values).sort();      // some of them are no list of its tags
            var m = Object.assign({}, self.devs);
            m[id] = { detail: r[0], names: names, values: values, error: "", loaded: true };
            self.devs = m;
          }).catch(function (e) {
            var m = Object.assign({}, self.devs), old = m[id] || { names: [], values: {}, detail: null };
            m[id] = { detail: old.detail, names: old.names, values: old.values, error: e.status === 404 ? tr("tree.not_polled") : e.message, loaded: true };
            self.devs = m;
          });
        },
        refreshDevices: function () {
          var self = this, ids = [];
          if (this.sel.id && (this.sel.kind === "device" || this.sel.kind === "tag")) ids.push(this.sel.id);
          Object.keys(inView.tree).forEach(function (id) { if (ids.indexOf(id) === -1) ids.push(id); });
          ids.slice(0, TREE_REFRESH_DEVICES).forEach(function (id) { self.loadDevice(id); });
          if (this.sel.kind === "sys" || this.sel.kind === "systag" || this.opened.sys || this.q.trim()) this.loadSystem();
          this.loadDiagnostics();
        },
        // ---- diagnostics: the statistics and health system tags of the selected node (DIAG-10), read from
        // GET /api/v1/system/tags with the node's prefix. Keys are the paths without that prefix.
        diagScope: function () {
          var s = this.sel;
          if (s.kind === "root") return { scope: "root", prefix: "_System" };
          if (s.kind === "channel") return { scope: "ch:" + s.id, prefix: s.id + "._" };
          if (s.kind === "device" || s.kind === "tag") return { scope: "dev:" + s.id, prefix: s.id.replace("/", ".") + "._" };
          return null;
        },
        loadDiagnostics: function () {
          var self = this, sc = isLimited() ? null : this.diagScope();
          if (!sc) { if (this.diag.scope) this.diag = { scope: "", items: {} }; return; }
          call("GET", "/api/v1/system/tags?prefix=" + enc(sc.prefix)).then(function (r) {
            var cur = self.diagScope();
            if (!cur || cur.scope !== sc.scope) return;
            var items = {}, cut = sc.scope === "root" ? 0 : sc.prefix.length - 1;
            (r.items || []).forEach(function (t) { items[sc.scope === "root" ? t.path : t.path.slice(cut)] = t; });
            self.diag = { scope: sc.scope, items: items };
          }).catch(function () { self.diag = { scope: sc.scope, items: {} }; });
        },
        dv: function (key) { var t = this.diag.items[key]; return t ? t.value : undefined; },
        dn: function (key) { var v = this.dv(key); return typeof v === "number" ? v : null; },
        duration: function (secs) {
          if (secs === null || secs === undefined) return "—";
          secs = Math.floor(secs);
          var d = Math.floor(secs / 86400), h = Math.floor(secs % 86400 / 3600), m = Math.floor(secs % 3600 / 60), s = secs % 60;
          if (d) return tr("tree.dur_d", { d: d, h: h });
          if (h) return tr("tree.dur_h", { h: h, m: m });
          if (m) return tr("tree.dur_m", { m: m, s: s });
          return tr("tree.dur_s", { s: s });
        },
        bytes: function (n) {
          if (n === null || n === undefined) return "—";
          var u = ["B", "KB", "MB", "GB"], i = 0;
          while (n >= 1024 && i < u.length - 1) { n /= 1024; i += 1; }
          return (i ? n.toFixed(1) : String(n)) + " " + u[i];
        },
        // cards (the figures worth a glance) and rows (the rest) for the selected node
        diagCards: function () {
          var self = this, sc = this.diagScope(), out = [];
          if (!sc || this.diag.scope !== sc.scope || !Object.keys(this.diag.items).length) return out;
          function card(label, value, cls) { out.push({ label: label, value: value === null || value === undefined ? "—" : String(value), cls: cls || "" }); }
          if (sc.scope === "root") {
            card(tr("tree.uptime"), this.duration(this.dn("_System._UptimeS")));
            card(tr("tree.total_tags"), this.dv("_System._TotalTagCount"));
            card(tr("tree.active_tags"), this.dv("_System._ActiveTagCount"));
            card(tr("tree.clients"), this.dv("_System._ClientCount"));
            card(tr("tree.devices_ok"), this.dv("_System._DevicesOk"), "ok");
            card(tr("tree.devices_offline"), this.dv("_System._DevicesOffline"), this.dn("_System._DevicesOffline") ? "bad" : "");
            card(tr("tree.devices_demoted"), this.dv("_System._DevicesDemoted"), this.dn("_System._DevicesDemoted") ? "warn" : "");
            card(tr("tree.outbox_messages"), this.dv("_System._OutboxMessages"), this.dn("_System._OutboxMessages") > 100 ? "warn" : "");
          } else {
            var failed = this.dn("_Statistics._FailedReads"), t = this.dn("_Statistics._Timeouts"), c = this.dn("_Statistics._ConnErrors");
            card(tr("tree.reads_ok"), this.dv("_Statistics._SuccessfulReads"), "ok");
            card(tr("tree.reads_failed"), this.dv("_Statistics._FailedReads"), failed ? "bad" : "");
            card(tr("tree.timeouts"), this.dv("_Statistics._Timeouts"), t ? "warn" : "");
            card(tr("tree.conn_errors"), this.dv("_Statistics._ConnErrors"), c ? "warn" : "");
            card(tr("tree.overruns"), this.dv(sc.scope.indexOf("ch:") === 0 ? "_Statistics._Overruns" : "_System._Overruns"));
            if (sc.scope.indexOf("dev:") === 0) card(tr("tree.seconds_in_error"), this.dv("_System._SecondsInError"), this.dn("_System._SecondsInError") ? "bad" : "");
            else card(tr("tree.pending_reads"), this.dv("_Statistics._PendingReads"));
          }
          return out;
        },
        diagRows: function () {
          var self = this, sc = this.diagScope(), rows = [];
          if (!sc || this.diag.scope !== sc.scope || !Object.keys(this.diag.items).length) return rows;
          function add(label, value, cls) { if (value !== undefined) rows.push({ label: label, value: value === null || value === "" ? "—" : String(value), cls: cls || "" }); }
          if (sc.scope === "root") {
            add(tr("tree.mqtt"), this.dv("_System._MqttConnected") === undefined ? undefined : tr(this.dv("_System._MqttConnected") ? "dashboard.mqtt_up" : "dashboard.mqtt_down"), this.dv("_System._MqttConnected") ? "ok" : "bad");
            add(tr("tree.outbox_age"), this.duration(this.dn("_System._OutboxAgeS")));
            add(tr("tree.outbox_dropped"), this.dv("_System._OutboxDropped"), this.dn("_System._OutboxDropped") ? "warn" : "");
            add(tr("tree.devices_disabled"), this.dv("_System._DevicesDisabled"));
            add(tr("tree.revision"), this.dv("_System._ProjectRevision"));
            add(tr("tree.engine"), this.dv("_System._Engine") === undefined ? undefined : this.dv("_System._Engine") + " " + (this.dv("_System._ProductVersion") || ""));
            var mq = "_System._North.mqtt.";
            if (this.diag.items[mq + "_Published"]) {
              add(tr("tree.mqtt_published"), this.dv(mq + "_Published"));
              add(tr("tree.forward_mode"), this.dv(mq + "_ForwardMode"));
              add(tr("tree.outbox_size"), this.bytes(this.dn(mq + "_OutboxBytes")) + " / " + this.bytes(this.dn(mq + "_OutboxCapacityBytes")));
              if (this.dv(mq + "_LastError")) add(tr("tree.last_error"), this.dv(mq + "_LastError"), "bad");
            }
            add(tr("tree.redundancy"), this.dv("_System._Redundancy._Mode") === undefined ? undefined : this.dv("_System._Redundancy._Mode") + " / " + this.dv("_System._Redundancy._Role"));
          } else {
            var ok = this.dn("_Statistics._RequestsOk"), bad = (this.dn("_Statistics._Timeouts") || 0) + (this.dn("_Statistics._ConnErrors") || 0) +
              (this.dn("_Statistics._BadConfig") || 0) + (this.dn("_Statistics._OtherErrors") || 0);
            if (ok !== null) add(tr("tree.success_rate"), ok + bad === 0 ? "—" : (100 * ok / (ok + bad)).toFixed(ok + bad < 1000 ? 1 : 2) + " %");
            add(tr("tree.requests_ok"), this.dv("_Statistics._RequestsOk"));
            add(tr("tree.bad_config"), this.dv("_Statistics._BadConfig"), this.dn("_Statistics._BadConfig") ? "warn" : "");
            add(tr("tree.other_errors"), this.dv("_Statistics._OtherErrors"), this.dn("_Statistics._OtherErrors") ? "warn" : "");
            if (sc.scope.indexOf("ch:") === 0) add(tr("tree.max_pending"), this.dv("_Statistics._MaxPendingReads"));
            if (sc.scope.indexOf("dev:") === 0) {
              add(tr("tree.error_count"), this.dv("_System._ErrorCount"));
              add(tr("tree.auto_demoted"), this.dv("_System._AutoDemoted") === undefined ? undefined : this.yesNo(this.dv("_System._AutoDemoted")), this.dv("_System._AutoDemoted") ? "warn" : "");
            }
          }
          return rows;
        },
        showDiag: function () { return this.diagCards().length > 0; },
        cardClass: function (c) { return "value " + c.cls; },
        searchChanged: function () {
          var self = this;
          if (!this.q.trim()) return;
          var n = 0;
          this.deviceList().forEach(function (d) {
            if (n < TREE_LOAD_ALL && !self.devs[d.id]) { n += 1; self.loadDevice(d.id); }
          });
        },

        // ---- the tree
        channelList: function () {
          if (chMemo.data === this.data && chMemo.devs === this.cfgDevices && chMemo.chs === this.cfgChannels) return chMemo.value;
          var self = this, out = [], seen = {}, polled = {};
          function notPolled(cd) {
            return { id: cd.id, driver: cd.driver, state: cd.enabled === false ? "disabled" : "not_polled", last_good: null, errors: null, cycle_ms: null };
          }
          var byChannel = {};
          Object.keys(this.cfgDevices).forEach(function (id) {
            var cd = self.cfgDevices[id];
            (byChannel[cd.channel] = byChannel[cd.channel] || []).push(cd);
          });
          ((this.data && this.data.channels) || []).forEach(function (c) {
            if (self.cfgKnown && !self.cfgChannels[c.name]) return;                // deleted from the configuration, still polled until Reload
            var devices = c.devices.filter(function (d) { return !self.cfgKnown || self.cfgDevices[d.id]; }).map(function (d) {
              var cd = self.cfgDevices[d.id];
              return cd && cd.enabled === false ? Object.assign({}, d, { state: "disabled" }) : Object.assign({}, d, { state: devState(d) });      // configured off: not "offline"
            });
            devices.forEach(function (d) { polled[d.id] = true; });
            (byChannel[c.name] || []).forEach(function (cd) { if (!polled[cd.id]) devices.push(notPolled(cd)); });
            out.push({ name: c.name, devices: devices });
            seen[c.name] = true;
          });
          Object.keys(this.cfgChannels).forEach(function (name) {
            if (!seen[name]) out.push({ name: name, devices: (byChannel[name] || []).map(notPolled) });
          });
          chMemo = { data: this.data, devs: this.cfgDevices, chs: this.cfgChannels, value: out };
          return out;
        },
        tagCount: function (id) {
          var cd = this.cfgDevices[id], e = this.devs[id];
          if (cd) return cd.tags;
          return e && e.names ? e.names.length : null;
        },
        // the tags of a device as the tree lists them: the configured ones (in file order) when the engine
        // serves its configuration, otherwise the ones it reports values for
        tagList: function (id) {
          var c = this.cfg[id], e;
          if (c && c.tags) {
            var tags = Alpine.raw(c.tags), names = namesOf.get(tags);
            if (!names) { names = tags.map(function (t) { return t.name; }); namesOf.set(tags, names); }
            return names;
          }
          e = this.devs[id];
          return e && e.names ? e.names : [];
        },
        tagConf: function (id, name) { var m = this.cfgTags[id]; return (m && m[name]) || null; },
        deviceList: function () {
          var out = [];
          this.channelList().forEach(function (c) { c.devices.forEach(function (d) { out.push(d); }); });
          return out;
        },
        deviceName: function (d, chName) { return d.id.indexOf(chName + "/") === 0 ? d.id.slice(chName.length + 1) : d.id; },
        isOpen: function (key) { return !!this.opened[key]; },
        toggle: function (key) { var o = Object.assign({}, this.opened); o[key] = !o[key]; this.opened = o; if (key.indexOf("dev:") === 0) this.loadDevice(key.slice(4)); },
        toggleRow: function (r) { if (r.expandable) this.toggle(r.key); },
        matches: function (text) { var q = this.q.trim().toLowerCase(); return !q || String(text).toLowerCase().indexOf(q) !== -1; },
        tagHref: function (id, tag) { return "#/tree/tag/" + encId(id) + "/" + tag.split("/").map(encodeURIComponent).join("/"); },
        // The rows of the tree, each as little as it takes to know which there are: `make` gives the whole row when it is drawn (D-795).
        treeItems: function () {
          var self = this, out = [], searching = !!this.q.trim(), open = searching || this.isOpen("root");
          function item(key, depth, make) { out.push({ key: key, level: depth + 1, make: make }); }
          // tag rows of one device: grouped by the dotted names, flat while a filter is on
          function tagRows(id, names, depth) {
            function tagRow(name, label, d) {
              item("tag:" + id + "/" + name, d, function () {
                var v = self.valueInView("tree", id, name) || {}, c = self.tagConf(id, name), s = self.sel;
                return treeRow("tag:" + id + "/" + name, "tag", d, label, { quality: v.quality || "", hint: v.quality === undefined ? "" : self.fmt(v.value),
                  href: self.tagHref(id, name), dim: !!(c && c.enabled === false) || !!self.groupEff(id, name, false).off, selected: s.kind === "tag" && s.id === id && s.tag === name });
              });
            }
            // group objects of the device (TAG-15): a group shows without a tag below it, and carries its description
            var objects = (self.cfg[id] && self.cfg[id].groups) || [];
            if (searching || (!objects.length && !names.some(function (n) { return n.indexOf(".") !== -1; }))) {
              names.forEach(function (n) { tagRow(n, n, depth); });
              return;
            }
            var root = { groups: [], idx: {}, tags: [] };
            function groupNode(node, name) {
              var g = node.idx[name];
              if (!g) { g = { name: name, groups: [], idx: {}, tags: [], count: 0, desc: "" }; node.idx[name] = g; node.groups.push(g); }
              return g;
            }
            names.forEach(function (n) {
              var parts = n.split("."), node = root;
              for (var i = 0; i < parts.length - 1; i += 1) {
                var g = groupNode(node, parts[i]);
                g.count += 1;
                node = g;
              }
              node.tags.push({ name: n, label: parts[parts.length - 1] });
            });
            objects.forEach(function (o) {
              var node = root;
              String(o.path || "").split(".").forEach(function (p) { node = groupNode(node, p); });
              node.desc = o.description || "";
            });
            (function emit(node, d, prefix) {
              node.groups.forEach(function (g) {
                var key = "grp:" + id + "/" + prefix + g.name + ".", open = self.isOpen(key);
                item(key, d, function () {
                  var ge = self.groupEff(id, prefix + g.name, true), own = self.groupObj(id, prefix + g.name);
                  return treeRow(key, "group", d, g.name, { expandable: true, open: open, hint: String(g.count), dev: id, group: prefix + g.name,
                    title: g.desc + (ge.off ? (g.desc ? " — " : "") + tr("grp.off_title", { group: ge.off }) : ""), dim: !!ge.off,
                    off: ge.off ? (ge.off === prefix + g.name ? tr("grp.off_badge") : tr("grp.off_by", { group: ge.off })) : "",
                    rate: own && own.scan_ms ? self.ms(own.scan_ms) : "" });
                });
                if (open) emit(g, d + 1, prefix + g.name + ".");
              });
              node.tags.forEach(function (t) { tagRow(t.name, t.label, d); });
            })(root, depth, "");
          }
          item("root", 0, function () { return treeRow("root", "root", 0, tr("ws.connectivity"), { expandable: true, open: open, href: "#/tree", selected: self.sel.kind === "root" }); });
          if (!open) { this.extraRows(out, treeRow, searching); return out; }
          this.channelList().forEach(function (ch) {
            var devs = [], chHit = self.matches(ch.name);
            ch.devices.forEach(function (d) {
              var name = self.deviceName(d, ch.name), tags = self.tagList(d.id), devHit = chHit || self.matches(name);
              if (searching && !devHit) tags = tags.filter(function (t) { return self.matches(t); });
              if (!searching || devHit || tags.length) devs.push({ d: d, name: name, tags: tags });
            });
            if (searching && !chHit && !devs.length) return;
            var cKey = "ch:" + ch.name, cOpen = searching || self.isOpen(cKey);
            item(cKey, 1, function () {
              return treeRow(cKey, "channel", 1, ch.name, { expandable: true, open: cOpen, href: "#/tree/ch/" + encId(ch.name), hint: String(ch.devices.length),
                                                            dim: !!(self.cfgChannels[ch.name] && self.cfgChannels[ch.name].enabled === false),
                                                            selected: self.sel.kind === "channel" && self.sel.id === ch.name });
            });
            if (!cOpen) return;
            devs.forEach(function (e) {
              var id = e.d.id, dKey = "dev:" + id, dOpen = (searching && e.tags.length > 0) || self.isOpen(dKey);
              item(dKey, 2, function () {
                var n = self.tagCount(id);
                if (dOpen && !inView.tree[id]) { inView.tree[id] = []; if (!self.devs[id]) self.later(id); }
                return treeRow(dKey, "device", 2, e.name, { expandable: true, open: dOpen, state: e.d.state || "offline", href: "#/tree/dev/" + encId(id),
                                                            hint: n === null ? "" : String(n), dim: e.d.state === "disabled",
                                                            selected: self.sel.kind === "device" && self.sel.id === id });
              });
              if (!dOpen) return;
              if (!self.cfgDevices[id] && self.devs[id] && self.devs[id].error) out.push(treeRow(dKey + "!err", "note", 3, self.devs[id].error, {}));
              tagRows(id, e.tags, 3);
            });
          });
          var sOpen = searching || this.isOpen("sys"), sys = sOpen ? this.sysItems("tree", this.q) : [];
          if (this.sysN[""] !== undefined && (!searching || sys.length)) {
            item("sys", 0, function () { return treeRow("sys", "sys", 0, "_System", { expandable: true, open: sOpen, href: "#/tree/sys", hint: String(self.sysN[""]), selected: self.sel.kind === "sys" }); });
            out = out.concat(sys);
          }
          this.extraRows(out, treeRow, searching);
          if (out.length === 1 && this.data && !this.channelList().length) out.push(treeRow("empty", "note", 1, tr("tree.empty"), {}));
          return isLimited() ? out.filter(function (r) { return !isNodePage(r.href); }) : out;
        },
        treeRows: function (part) {
          var self = this, sys = part.filter(function (e) { return e.i !== undefined; }), k = 0;
          inView.tree = {};
          if (sys.length) sys = this.sysPart("tree", this.q, sys);
          else if (this.sysN[this.sysFilter(this.q)] !== undefined) delete inView.sys.tree;
          return part.map(function (e) {
            if (e.i === undefined) return e.make ? e.make() : e;
            var t = sys[k];
            k += 1;
            return Object.assign(t ? treeRow("systag:" + t.path, "systag", 1, t.path.replace(/^_System\./, ""), { quality: t.quality || "", hint: self.fmt(t.value),
              href: "#/tree/sys/" + encId(t.path), selected: self.sel.kind === "systag" && self.sel.path === t.path }) : treeRow(e.key, "note", 1, "…", {}), { at: e.key });
          });
        },
        // the row of what is selected
        treeAt: function () {
          var s = this.sel;
          return s.kind === "channel" ? "ch:" + s.id : s.kind === "device" ? "dev:" + s.id : s.kind === "tag" ? "tag:" + s.id + "/" + s.tag : s.kind === "systag" ? this.sysAt[this.sysFilter(this.q)] : "";
        },
        // Aliases, Advanced Tags and the Event Log close the tree (KEPServerEX-style project layout)
        extraRows: function (out, row, searching) {
          var s = this.sel;
          if (searching) return;      // they name nothing that is searched for
          out.push(row("aliases", "aliases", 0, tr("ws.aliases"), { href: "#/tree/aliases", selected: s.kind === "aliases" }));
          this.drvTreeRows(out, row, searching);
          out.push(row("alarms", "alarms", 0, tr("alarms.nav"), { href: "#/alarms" }));
          out.push(row("logger", "logger", 0, tr("logger.nav"), { href: "#/logger" }));
          out.push(row("trends", "trends", 0, tr("trends.nav"), { href: "#/trends" }));
          out.push(row("opcua", "opcua", 0, tr("opcua.nav"), { href: "#/opcua" }));
          out.push(row("north", "north", 0, tr("north.nav"), { href: "#/north" }));
          out.push(row("events", "events", 0, tr("ws.event_log"), { href: "#/tree/events", selected: s.kind === "events", hint: this.events.length ? String(this.events.length) : "" }));
        },
        rowClass: function (r) { return (r.selected ? r.cls + " selected" : r.cls) + (r.dim ? " dim" : ""); },
        isGroup: function (r) { return r.kind === "group"; },
        rowAria: function (r) { return r.selected ? "true" : null; },
        isLink: function (r) { return !!r.href; },
        isNote: function (r) { return r.kind === "note"; },
        dotClass: function (r) { return r.state ? "dot state-" + r.state : "dot hidden"; },
        showQuality: function (r) { return r.kind === "tag" || r.kind === "systag" || r.kind === "derivedtag"; },
        toggleLabel: function (r) { return tr(r.open ? "tree.collapse" : "tree.expand", { name: r.label }); },
        onKey: function (e) {
          var li = e.target.closest("li");
          if (!li) return;
          var list = li.parentNode.longList, open = li.getAttribute("aria-expanded"), down = e.key === "ArrowDown" || e.key === "Home";
          if (down || e.key === "ArrowUp" || e.key === "End") {
            var to = e.key === "Home" ? 0 : e.key === "End" ? list.count() - 1 : list.at(li) + (down ? 1 : -1);
            list.go(to, true, down ? 1 : -1);
          } else if ((e.key === "ArrowRight" && open === "false") || (e.key === "ArrowLeft" && open === "true")) this.toggle(li.getAttribute("data-key"));
          else return;
          e.preventDefault();
        },

        // ---- the Configuration window: menus, context menu, splitters, event log, status bar
        wsEl: function () { return document.getElementById("view-tree"); },
        fit: function () {
          var el = this.wsEl();
          if (!el) return;
          var top = el.getBoundingClientRect().top + window.pageYOffset;
          el.style.height = Math.max(360, window.innerHeight - top - 2) + "px";
        },
        sizes: { tree: 300, log: 190 },
        restoreSizes: function () {
          var saved = null;
          try { saved = JSON.parse(readPref(SIZES_KEY) || "null"); } catch (e) { saved = null; }
          if (saved && saved.tree && saved.log) this.sizes = { tree: clamp(saved.tree, 160, 700), log: clamp(saved.log, 60, 600) };
          this.applySizes();
        },
        applySizes: function () {
          var el = this.wsEl();
          if (!el) return;
          el.style.setProperty("--ws-tree", this.sizes.tree + "px");
          el.style.setProperty("--ws-log", this.sizes.log + "px");
        },
        saveSizes: function () { writePref(SIZES_KEY, JSON.stringify(this.sizes)); },
        beginDrag: function (ev, which) {
          var self = this, el = this.wsEl();
          if (!el) return;
          ev.preventDefault();
          var rect = el.getBoundingClientRect();
          this.endDrag();
          this._mv = function (e) {
            if (which === "tree") self.sizes = { tree: clamp(e.clientX - rect.left, 160, Math.max(200, rect.width - 260)), log: self.sizes.log };
            else self.sizes = { tree: self.sizes.tree, log: clamp(rect.bottom - e.clientY - 26, 60, Math.max(80, rect.height - 200)) };
            self.applySizes();
          };
          this._up = function () { self.endDrag(); self.saveSizes(); };
          window.addEventListener("pointermove", this._mv);
          window.addEventListener("pointerup", this._up);
        },
        endDrag: function () {
          if (this._mv) window.removeEventListener("pointermove", this._mv);
          if (this._up) window.removeEventListener("pointerup", this._up);
          this._mv = null; this._up = null;
        },
        dragTree: function (ev) { this.beginDrag(ev, "tree"); },
        dragLog: function (ev) { this.beginDrag(ev, "log"); },
        splitTreeKey: function (ev) {
          var d = ev.key === "ArrowLeft" ? -24 : ev.key === "ArrowRight" ? 24 : 0;
          if (!d) return;
          ev.preventDefault();
          this.sizes = { tree: clamp(this.sizes.tree + d, 160, 700), log: this.sizes.log };
          this.applySizes(); this.saveSizes();
        },
        splitLogKey: function (ev) {
          var d = ev.key === "ArrowUp" ? 24 : ev.key === "ArrowDown" ? -24 : 0;
          if (!d) return;
          ev.preventDefault();
          this.sizes = { tree: this.sizes.tree, log: clamp(this.sizes.log + d, 60, 600) };
          this.applySizes(); this.saveSizes();
        },
        onGlobalKey: function (e) {
          if (e.key === "Escape") {
            if (this.edit.open) this.cancelEdit(); else if (this.marks.length && !this.devDlg.open && !this.wr.open && !this.dlg.open) { this.marks = []; this.marksDev = ""; }
            else if (this.devDlg.open) this.closeDv(); else if (this.wr.open) this.closeWr(); else if (this.dlg.open) this.closeDlg(); else if (this.ctx.open) this.ctx = { open: false, kind: "", href: "" }; else this.menu = "";
            return;
          }
          var tag = e.target && e.target.tagName ? e.target.tagName.toLowerCase() : "";
          var typing = tag === "input" || tag === "select" || tag === "textarea";
          if (e.key === "F5") { e.preventDefault(); this.refreshAll(); this.say(tr("ws.refreshed")); return; }
          if (typing || this.dialogOpen() || e.ctrlKey || e.metaKey || e.altKey) return;
          if (e.key === "F2" && this.hasProps()) { e.preventDefault(); this.openProps("general"); }
          else if (e.key === "Delete" && this.hasProps()) { e.preventDefault(); if (this.canDeleteHere()) this.openDelete(); else this.say(this.writeBlocked("delete")); }
        },
        // a key must not act on the page behind a dialog
        dialogOpen: function () {
          var self = this;
          return ["dlg", "wr", "gd", "devDlg", "tagDlg", "wz", "br", "gn", "ah", "fc", "ds", "dd"].some(function (k) { return self[k].open; }) || window.opentagWrites.isOpen();
        },
        // ---- channel changes (D-119 routes): New Channel, Delete, enable/disable. For an admin, with a writable config.
        channelEnabled: function (name) { var c = this.cfgChannels[name]; return !c || c.enabled !== false; },
        canDeleteHere: function () { return (this.sel.kind === "channel" ? this.canEditAll() : this.canEdit()) && (this.markedCount() > 0 || this.sel.kind === "channel" || this.sel.kind === "device" || (this.sel.kind === "tag" && !!this.tagConf(this.sel.id, this.sel.tag))); },
        // the device the selection stands for (a tag belongs to its device), and the channel a new device would join
        selDeviceId: function () { return this.sel.kind === "device" || this.sel.kind === "tag" ? this.sel.id : ""; },
        newDeviceChannel: function () {
          if (this.sel.kind === "channel") return this.sel.id;
          var d = this.selDeviceId();
          return d ? this.channelOf(d) : "";
        },
        // why an item is off: the reason the config cannot be changed, or what has to be selected first
        writeBlocked: function (key) {
          if (!this.canEdit() || ((key === "new_channel" || (key === "delete" && this.sel.kind === "channel")) && !this.canEditAll())) return this.editBlockedText();
          if (key === "delete" && !this.canDeleteHere()) return tr("ws.pick_deletable");
          if (key === "new_device" && !this.newDeviceChannel()) return tr("ws.pick_channel");
          if (key === "edit_device" && !this.selDeviceId()) return tr("ws.pick_device");
          if ((key === "new_tag" || key === "new_tags" || key === "import_tags") && !this.selDeviceId()) return tr("ws.pick_device");
          if (key === "edit_tag" && !(this.sel.kind === "tag" && this.tagConf(this.sel.id, this.sel.tag))) return tr("ws.pick_tag");
          return "";
        },
        openNewChannel: function () { this.wr = { open: true, mode: "new", name: "", enabled: true, busy: false, error: "", fieldError: "", info: "" }; this.focusWr(); },
        openDelete: function () {
          if (!this.canDeleteHere()) return;
          var id = this.sel.id, ch = this.channelList().filter(function (c) { return c.name === id; })[0];
          if (this.markedCount() > 0 && (this.sel.kind === "tag" || this.sel.kind === "device")) {
            var picked = this.marked().slice();
            this.wr = { open: true, mode: "delete", what: "tags", name: "", names: picked, device: id, enabled: true, busy: false, error: "", fieldError: "",
                        info: tr("ws.delete_tags_info", { n: picked.length, device: id }) };
          } else if (this.sel.kind === "tag") {
            var tg = this.sel.tag;
            this.wr = { open: true, mode: "delete", what: "tag", name: tg, device: id, enabled: true, busy: false, error: "", fieldError: "",
                        info: tr("ws.delete_tag_info", { name: tg, device: id }) };
          } else if (this.sel.kind === "device") {
            var cd = this.cfgDevices[id];
            this.wr = { open: true, mode: "delete", what: "device", name: id, enabled: true, busy: false, error: "", fieldError: "",
                        info: tr("ws.delete_device_info", { name: id, n: cd && cd.tags !== undefined ? cd.tags : "?" }) };
          } else {
            this.wr = { open: true, mode: "delete", what: "channel", name: id, enabled: true, busy: false, error: "", fieldError: "",
                        info: tr("ws.delete_info", { name: id, n: ch ? ch.devices.length : 0 }) };
          }
          this.focusWr();
        },
        focusWr: function () { focusDialog("ws-wdlg"); },
        closeWr: function () { this.wr = { open: false, mode: "", what: "channel", name: "", enabled: true, busy: false, error: "", errors: [], fieldError: "", info: "" }; },
        wrTitle: function () { return this.wr.mode === "delete" ? tr(this.wr.what === "tags" ? "ws.delete_tags" : this.wr.what === "tag" ? "ws.delete_tag" : this.wr.what === "device" ? "ws.delete_device" : "ws.delete_channel") : tr("ws.new_channel"); },
        wrOk: function () { return this.wr.mode === "delete" ? tr("ws.delete") : tr("ws.create"); },
        wrIsNew: function () { return this.wr.mode === "new"; },
        wrIsDelete: function () { return this.wr.mode === "delete"; },
        wrDisabled: function () { return this.wr.busy || (this.wr.mode === "new" && !this.wr.name.trim()); },
        // the loader's message names the file it read; the person needs only what is wrong
        clean: function (text) { return String(text || "").replace(/(^|\s)(?:channels: )?(?:\S*\/)?project\.json: /g, "$1"); },
        failText: function (e) {
          if (e.status === 404 && e.data && typeof e.data.detail === "string") return e.data.detail;      // in the engine's own words
          if (e.status === 412 || e.status === 428) return tr("ws.write_stale");
          if (e.status === 403) return tr("ws.write_forbidden");
          var s = splitErrors(e, ["name"]);
          return this.clean(s.general.join(" ") || e.message);
        },
        submitWr: function () {
          var self = this, w = this.wr, req;
          if (this.wrDisabled()) return;
          w.busy = true; w.error = ""; w.errors = []; w.fieldError = "";
          var rev = this.cfgRevision;
          if (w.mode === "new") req = call("POST", "/api/v1/channels", { body: { name: w.name.trim(), enabled: !!w.enabled }, rev: rev });
          else if (w.what === "tags") req = call("DELETE", "/api/v1/devices/" + encId(w.device) + "/tags", { body: w.names, rev: rev });
          else if (w.what === "tag") req = call("DELETE", "/api/v1/devices/" + encId(w.device) + "/tags/" + enc(w.name), { rev: rev });
          else if (w.what === "device") req = call("DELETE", "/api/v1/devices/" + encId(w.name), { rev: rev });
          else req = call("DELETE", "/api/v1/channels/" + enc(w.name), { rev: rev });
          req.then(function () {
            var mode = w.mode, name = w.name.trim(), what = w.what;
            self.closeWr(); changed(); self.refreshAll();
            if (mode === "new") { self.say(tr("ws.channel_created", { name: name })); location.hash = "#/tree/ch/" + enc(name); }
            else if (what === "tags") { self.marks = []; self.marksDev = ""; self.say(tr("ws.tags_deleted", { n: w.names.length })); self.cfg = {}; self.cfgTags = {}; self.refreshAll(); location.hash = "#/tree/dev/" + encId(w.device); }
            else if (what === "tag") { self.say(tr("ws.tag_deleted", { name: name })); self.cfg = {}; self.cfgTags = {}; self.refreshAll(); location.hash = "#/tree/dev/" + encId(w.device); }
            else if (what === "device") { self.say(tr("ws.device_deleted", { name: name })); location.hash = "#/tree/ch/" + enc(self.channelOf(name)); }
            else { self.say(tr("ws.channel_deleted", { name: name })); location.hash = "#/tree"; }
          }).catch(function (e) {
            var cur = self.wr;
            cur.busy = false;
            if (e.status === 409 && e.data && Array.isArray(e.data.detail) && e.data.detail.length) {
              // refused because something names the tag: the engine's list, as the group delete shows it
              cur.error = self.clean(e.data.message || "");
              cur.errors = e.data.detail.map(function (x) { var loc = (x.loc || []).join("."); return self.clean(loc ? loc + ": " + (x.msg || "") : (x.msg || "")); });
            } else if (e.status === 422 && e.data && Array.isArray(e.data.detail)) {
              var sp = splitErrors(e, ["name"]);
              cur.fieldError = sp.fields.name || ""; cur.error = self.clean(sp.general.join(" "));
            } else cur.error = self.failText(e);
            if (e.status === 412 || e.status === 428) self.refreshAll();
          });
        },
        toggleChannel: function () {
          var self = this, name = this.sel.id, to = !this.channelEnabled(name);
          if (!this.canEdit() || this.sel.kind !== "channel") return;
          call("PATCH", "/api/v1/channels/" + enc(name), { body: { enabled: to }, rev: this.cfgRevision }).then(function () {
            changed(); self.refreshAll(); self.say(tr(to ? "ws.channel_enabled" : "ws.channel_disabled", { name: name }));
          }).catch(function (e) { self.say(self.failText(e)); if (e.status === 412) self.refreshAll(); });
        },
        // ---- tag groups (D-482 routes): New Tag Group, Rename or move, Properties (the description), Delete. A group is a prefix
        // of dotted tag names; one with a description or with no tag in it is also an object in the device's "groups".
        groupStat: function (dev, path) {
          var c = this.cfg[dev] || {}, pre = path + ".", seen = {}, out = { tags: 0, groups: 0, description: "", enabled: true, scan_ms: 0 };
          function below(p) { while (p.length > path.length) { seen[p] = true; p = p.slice(0, p.lastIndexOf(".")); } }
          (c.tags || []).forEach(function (t) { if (t.name.indexOf(pre) === 0) { out.tags += 1; below(t.name.slice(0, t.name.lastIndexOf("."))); } });
          (c.groups || []).forEach(function (g) {
            if (g.path === path) { out.description = g.description || ""; out.enabled = g.enabled !== false; out.scan_ms = g.scan_ms || 0; }
            else if (String(g.path).indexOf(pre) === 0) below(g.path);
          });
          out.groups = Object.keys(seen).length;
          return out;
        },
        groupObj: function (dev, path) { var r = null; ((this.cfg[dev] || {}).groups || []).forEach(function (g) { if (g.path === path) r = g; }); return r; },
        // What the tag groups above a name do (D-511, D-512), as the engine folds them at load: the nearest group that is off
        // (`off`), and the nearest one above that sets a scan rate (`scan`, from `from`). A group row asks about its own path.
        groupEff: function (dev, name, own) {
          var by = {}, out = { off: "", scan: 0, from: "" }, p = name;
          ((this.cfg[dev] || {}).groups || []).forEach(function (g) { by[g.path] = g; });
          if (!own) { var i0 = name.lastIndexOf("."); p = i0 > 0 ? name.slice(0, i0) : ""; }
          while (p) {
            var g = by[p];
            if (g) {
              if (g.enabled === false && !out.off) out.off = p;
              if (!out.scan && g.scan_ms > 0) { out.scan = g.scan_ms; out.from = p; }
            }
            var i = p.lastIndexOf(".");
            p = i > 0 ? p.slice(0, i) : "";
          }
          return out;
        },
        // the rate a tag is read at and where it comes from: its own, the nearest group's, the device's
        tagRate: function (dev, name, c) {
          var ge = this.groupEff(dev, name, false), cd = this.cfg[dev] || this.cfgDevices[dev];
          if (c && c.scan_ms) return { ms: c.scan_ms, src: "tag", group: "" };
          if (ge.scan) return { ms: ge.scan, src: "group", group: ge.from };
          if (cd && cd.scan_ms) return { ms: cd.scan_ms, src: "device", group: "" };
          return { ms: 0, src: "", group: "" };
        },
        rateSource: function (r) { return r.src ? tr("grp.src_" + r.src, { group: r.group }) : ""; },
        // the group the selected tag lives in ("" at the device level)
        selGroupPath: function () { var t = this.sel.kind === "tag" ? this.sel.tag : "", i = t.lastIndexOf("."); return i > 0 ? t.slice(0, i) : ""; },
        groupItems: function () {
          var c = this.ctx, off = !this.canEdit() || !this.cfg[c.dev], why = this.canEdit() ? "" : this.editBlockedText();
          function it(key, label, shown) { return { key: key, label: label, disabled: off && !shown, title: off && !shown ? why : "", dev: c.dev, group: c.group }; }
          return [it("group_new_tag", tr("ws.new_tag")), it("group_new", tr("grp.new")), { key: "sep1", label: "", sep: true },
                  it("group_rename", tr("grp.rename")), it("group_props", tr("ws.properties"), !!this.cfg[c.dev]), it("group_delete", tr("ws.delete")),
                  { key: "sep2", label: "", sep: true }, { key: "refresh", label: tr("ws.refresh"), shortcut: "F5" }];
        },
        openGd: function (mode, dev, path, more) {
          if (!dev || !this.cfg[dev]) return;
          var st = path ? this.groupStat(dev, path) : { tags: 0, groups: 0, description: "", enabled: true, scan_ms: 0 }, cut = path.lastIndexOf(".");
          this.gd = Object.assign({ open: true, mode: mode, device: dev, path: path, parent: cut < 0 ? "" : path.slice(0, cut), name: cut < 0 ? path : path.slice(cut + 1),
                                    description: st.description, enabled: st.enabled, scan: st.scan_ms ? String(st.scan_ms) : "", recursive: false, tags: st.tags, groups: st.groups, busy: false, error: "", errors: [], done: "", notes: [] }, more || {});
          focusDialog("ws-gdlg");
        },
        openGroupNew: function (dev, parent) { if (this.canEdit()) this.openGd("new", dev, "", { parent: parent || "", name: "" }); },
        openGroupRename: function (dev, path) { if (this.canEdit()) this.openGd("rename", dev, path); },
        openGroupProps: function (dev, path) { this.openGd("props", dev, path); },
        openGroupDelete: function (dev, path) { if (this.canEdit()) this.openGd("delete", dev, path); },
        // Rename of one tag (D-513): the same dialog; what names the tag follows it, or the engine refuses with the list
        openTagRename: function () {
          var dev = this.selDeviceId();
          if (!this.canEdit() || !dev || this.sel.kind !== "tag" || !this.tagConf(dev, this.sel.tag)) return;
          this.openGd("trename", dev, this.sel.tag, { name: this.sel.tag, parent: "" });
        },
        // New Tag from a group's menu: the tag dialog with the group's prefix in the name
        openGroupTag: function (dev, path) {
          if (!this.canEdit() || !dev) return;
          this.tagDlg = { open: true, mode: "new", device: dev, name: "", orig: null, f: this.blankTag(path + "."), bulk: "", errors: {}, error: "", busy: false };
          this.ensureDriverInfo(this.tgDriverName());
          this.focusTg();
        },
        closeGd: function () { this.gd = { open: false, mode: "", device: "", path: "", parent: "", name: "", description: "", enabled: true, scan: "", recursive: false, tags: 0, groups: 0, busy: false, error: "", errors: [], done: "", notes: [] }; },
        gdIs: function (mode) { return this.gd.mode === mode; },
        gdTitle: function () { return this.gd.mode ? tr("grp.title_" + this.gd.mode, { name: this.gd.path }) : ""; },
        gdOk: function () { var m = this.gd.mode; return tr(m === "new" ? "ws.create" : m === "delete" ? "ws.delete" : m === "rename" || m === "trename" ? "grp.rename_ok" : "ws.save"); },
        gdHasOk: function () { return this.gd.mode !== "done" && this.canEdit(); },
        gdNonEmpty: function () { return this.gd.tags + this.gd.groups > 0; },
        gdNewPath: function () { var g = this.gd, p = g.parent.trim(), n = g.name.trim(); return p ? p + "." + n : n; },
        gdDisabled: function () {
          var g = this.gd;
          if (g.busy || !this.canEdit()) return true;
          if (g.mode === "new") return !g.name.trim();
          if (g.mode === "rename") return !g.name.trim() || this.gdNewPath() === g.path;
          if (g.mode === "trename") return !g.name.trim() || g.name.trim() === g.path;
          if (g.mode === "props") return !!this.gdScanError();
          if (g.mode === "delete") return this.gdNonEmpty() && !g.recursive;
          return false;
        },
        gdDeleteInfo: function () {
          var g = this.gd;
          return this.gdNonEmpty() ? tr("grp.delete_full", { name: g.path, device: g.device, tags: g.tags, groups: g.groups }) : tr("grp.delete_empty", { name: g.path, device: g.device });
        },
        gdCounts: function () { return tr("grp.counts", { tags: this.gd.tags, groups: this.gd.groups }); },
        gdScanError: function () { var v = String(this.gd.scan).trim(); return v && !/^[0-9]+$/.test(v) ? tr("ws.field_integer") : ""; },
        gdRenameNote: function () { return tr("grp.rename_note", { n: this.gd.tags }); },
        // the tree opens down to a group that was just made or renamed
        openGroupPath: function (dev, path) {
          var o = Object.assign({}, this.opened), prefix = "";
          o["dev:" + dev] = true;
          String(path).split(".").forEach(function (p) { prefix += p + "."; o["grp:" + dev + "/" + prefix] = true; });
          this.opened = o;
        },
        submitGd: function () {
          var self = this, g = this.gd, base = "/api/v1/devices/" + encId(g.device) + "/groups", one = base + "/" + enc(g.path), rev = this.cfgRevision, req, body;
          if (this.gdDisabled()) return;
          g.busy = true; g.error = ""; g.errors = [];
          if (g.mode === "new") {
            body = { name: g.name.trim(), parent: g.parent.trim() };
            if (g.description.trim()) body.description = g.description.trim();
            req = call("POST", base, { body: body, rev: rev });
          } else if (g.mode === "rename") req = call("PATCH", one, { body: { name: g.name.trim(), parent: g.parent.trim() }, rev: rev });
          else if (g.mode === "trename") req = call("PATCH", "/api/v1/devices/" + encId(g.device) + "/tags/" + enc(g.path), { body: { name: g.name.trim() }, rev: rev });
          else if (g.mode === "props") {
            var sc = String(g.scan).trim();
            req = call("PATCH", one, { body: { description: g.description.trim(), enabled: !!g.enabled, scan_ms: sc ? parseInt(sc, 10) : null }, rev: rev });
          }
          else req = call("DELETE", one + (g.recursive ? "?recursive=true" : ""), { rev: rev });
          req.then(function (r) {
            var mode = g.mode, data = (r && r.data) || {}, now = data.group ? data.group.path : g.path, text, notes = ((r && r.warnings) || []).slice();
            if (mode === "new") text = tr("grp.created", { name: now });
            else if (mode === "rename") text = tr("grp.renamed", { from: g.path, to: now, n: data.tags_renamed || 0 });
            else if (mode === "trename") { now = g.name.trim(); text = tr("grp.trenamed", { from: g.path, to: now }); }
            else if (mode === "props") text = tr("grp.saved", { name: now });
            else text = tr("grp.deleted", { name: g.path, n: data.deleted ? data.deleted.tags : 0 });
            (data.references_updated || (r && r.references_updated) || []).forEach(function (u) { notes.push(tr("grp.ref_line", { kind: u.kind, id: u.id, field: u.field, from: u.from, to: u.to })); });
            // a selected tag of the group has a new name or is gone: the selection goes back to the device
            if ((mode === "rename" || mode === "delete") && self.sel.kind === "tag" && self.sel.id === g.device && self.sel.tag.indexOf(g.path + ".") === 0) location.hash = "#/tree/dev/" + encId(g.device);
            if (mode === "trename") {
              if (self.sel.kind === "tag" && self.sel.id === g.device && self.sel.tag === g.path) location.hash = self.tagHref(g.device, now);
              var cutp = now.lastIndexOf("."); if (cutp > 0) self.openGroupPath(g.device, now.slice(0, cutp));
            }
            if (mode === "new" || mode === "rename") self.openGroupPath(g.device, now);
            changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
            if (notes.length) { var cur = self.gd; cur.busy = false; cur.mode = "done"; cur.done = text; cur.notes = notes.map(function (n) { return self.clean(n); }); }
            else { self.closeGd(); self.say(text); }
          }).catch(function (e) {
            var cur = self.gd;
            cur.busy = false;
            if (e.status !== 412 && e.status !== 428 && e.data && Array.isArray(e.data.detail)) {
              cur.error = self.clean(e.data.message || "");
              cur.errors = e.data.detail.map(function (x) { var loc = (x.loc || []).join("."); return self.clean(loc ? loc + ": " + (x.msg || "") : (x.msg || "")); });
            } else cur.error = self.failText(e);
            if (e.status === 412 || e.status === 428) self.refreshAll();
          });
        },
        // ---- another name or place (D-765): the script of the dialog is fetched when it is first opened, and the dialog stands while `mvKind` is set
        mvKind: "",
        mvOf: function () { return this.sel.kind === "channel" ? "channel" : "device"; },
        mvCan: function (kind) { return kind === "channel" ? this.canEditAll() && this.sel.kind === "channel" : this.canEdit() && !!this.selDeviceId(); },
        mvBlocked: function (kind) {
          if (this.mvCan(kind)) return "";
          return kind === "device" && this.canEdit() ? tr("ws.pick_device") : this.editBlockedText();
        },
        mvItem: function (kind) {
          return { key: "move_" + kind, label: tr("move.menu_" + kind), disabled: !this.mvCan(kind), title: this.mvBlocked(kind) };
        },
        openMove: function (kind) {
          var self = this;
          if (!this.mvCan(kind)) return;
          loadScript("move.js").then(function () { self.mvKind = kind; }).catch(function (e) { self.say(self.failText(e)); });
        },
        // ---- Channel properties: the script of the dialog is fetched when it is first opened, and the dialog stands while `cpName` is set
        cpName: "",
        cpItem: function () {
          return { key: "edit_channel", label: tr("chan.menu"), disabled: !this.canEdit() || this.sel.kind !== "channel", title: this.editBlockedText() };
        },
        openChannel: function () {
          var self = this, name = this.sel.id;
          if (!this.canEdit() || this.sel.kind !== "channel") return;
          loadScript("line.js").then(function () { self.cpName = name; }).catch(function (e) { self.say(self.failText(e)); });
        },
        // ---- device changes (D-160 routes): New, Edit, Test connection. The dialog sends only what the form says.
        devFieldKeys: function () { return ["name", "driver", "host", "port", "scan_ms", "min_scan_ms", "scan_mode", "timeout_ms", "retries", "demote_after", "demote_for_ms", "params", "enabled", "dynamic_tags", "publish"].concat(this.lnKeys()); },
        blankDevice: function () { return this.pbBlank({ name: "", driver: "modbus_tcp", host: "", port: "502", enabled: true, scan_ms: "", min_scan_ms: "", scan_mode: "periodic", timeout_ms: "", retries: "", demote_after: "", demote_for_ms: "", params: "", dynamic: false, dynamic_max: "", dynamic_idle_s: "" }); },
        openNewDevice: function () {
          var ch = this.newDeviceChannel();
          if (!this.canEdit() || !ch) return;
          this.devDlg = { open: true, mode: "new", channel: ch, id: "", orig: null, f: this.blankDevice(), errors: {}, error: "", busy: false, test: "", testClass: "", lastDriver: "modbus_tcp" };
          this.loadDrivers(); this.ensureDriverInfo("modbus_tcp");
          this.focusDv();
        },
        openEditDevice: function () {
          var id = this.selDeviceId(), d = id ? this.cfg[id] : null;
          if (!this.canEdit() || !id) return;
          if (!d) { this.say(tr("writes.meta_pending")); return; }
          var f = { name: d.name, driver: d.driver, host: d.host, port: String(d.port), enabled: d.enabled !== false, params: pretty(d.params) };
          ["scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms"].forEach(function (k) { f[k] = d[k] === undefined || d[k] === null ? "" : String(d[k]); });
          this.dvDynamicFields(f, d);
          this.pbFill(f, d.publish);
          this.lnFill(f, d);
          this.dlg = { open: false, tab: "general", kind: "" };
          this.devDlg = { open: true, mode: "edit", channel: d.channel, id: id, orig: JSON.parse(JSON.stringify(d)), f: f, errors: {}, error: "", busy: false, test: "", testClass: "", lastDriver: d.driver };
          this.loadDrivers(); this.ensureDriverInfo(d.driver);
          this.focusDv();
        },
        // ---- the driver catalogue (GET /api/v1/drivers[/{name}]): the driver list, each driver's settings and address examples
        loadDrivers: function () {
          var self = this;
          if (this.driversLoaded) return;
          this.driversLoaded = true;
          call("GET", "/api/v1/drivers").then(function (r) { self.driverCat = r.drivers || []; }).catch(function () { self.driversLoaded = false; });
        },
        ensureDriverInfo: function (name) {
          var self = this;
          if (!name || this.drvInfo[name] || this.drvLoading[name]) return;
          this.drvLoading[name] = true;
          call("GET", "/api/v1/drivers/" + enc(name)).then(function (d) {
            var m = {}; m[name] = d;
            self.drvInfo = Object.assign({}, self.drvInfo, m);
          }).catch(function () { /* an unknown driver: the dialog keeps the raw JSON box */ }).then(function () { delete self.drvLoading[name]; });
        },
        dvInfo: function () { return this.drvInfo[this.devDlg.f.driver] || null; },
        dvSummary: function (name) { return this.driverCat.filter(function (d) { return d.name === name; })[0] || {}; },
        // a driver with no network endpoint (the simulator: "none (computed values)"): the wizard asks for no host or port
        dvNoEndpoint: function (name) { return /^none\b/.test(this.dvSummary(name || this.devDlg.f.driver).transport || ""); },
        // the port a new device of the driver starts with, as in KEPServerEX's device wizard; "" when the protocol has no usual one
        dvPortOf: function (name) { return this.dvNoEndpoint(name) ? "0" : String(this.dvSummary(name).default_port || ""); },
        dvDriverChanged: function () {
          var f = this.devDlg.f, old = this.devDlg.lastDriver, nu = f.driver;
          this.ensureDriverInfo(nu);
          if (this.devDlg.mode === "new" && old !== nu) {
            // the port and host follow the driver while they are still what the previous driver put there; typed values stay
            var oldPort = String(f.port).trim();
            if (!oldPort || oldPort === this.dvPortOf(old)) f.port = this.dvPortOf(nu);
            if (this.dvNoEndpoint(nu)) f.host = "sim"; else if (this.dvNoEndpoint(old) && String(f.host).trim() === "sim") f.host = "";
          }
          if (this.devDlg.mode === "new" && old !== nu && !this.devDlg.f.paramsTouched) f.params = "";
          this.devDlg.lastDriver = nu;
        },
        // the driver's settings as form rows (booleans, choices, numbers, text, lists of numbers or words typed with commas); objects stay in the JSON box
        pvFields: function () {
          var info = this.dvInfo(), props = info && info.params_schema && info.params_schema.properties, out = [];
          if (!props) return out;
          Object.keys(props).forEach(function (k) {
            var sc = props[k], types = [].concat(sc.type || []), kind = "";
            if (sc.enum) kind = "enum"; else if (types.indexOf("boolean") >= 0) kind = "bool";
            else if (types.indexOf("integer") >= 0 || types.indexOf("number") >= 0) kind = "num";
            else if (types.indexOf("string") >= 0) kind = "text";
            else if (types.indexOf("array") >= 0 && sc.items && ["integer", "number", "string"].indexOf([].concat(sc.items.type || [])[0]) >= 0) kind = "list";
            if (!kind) return;
            out.push({ key: k, kind: kind, def: sc.default === undefined || sc.default === null ? "" : String(sc.default), desc: sc.description || "", sc: sc });
          });
          return out;
        },
        pvParams: function () {
          var t = String(this.devDlg.f.params || "").trim();
          if (!t) return {};
          try { var v = JSON.parse(t); return v && typeof v === "object" && !Array.isArray(v) ? v : null; } catch (e) { return null; }
        },
        pvGet: function (p) { var o = this.pvParams(), v = o ? o[p.key] : undefined; return v === undefined || v === null ? "" : String(v); },
        pvOptions: function (p) {
          var out = [{ v: "", label: tr("ws.drv_default") + (p.def !== "" ? " " + p.def : "") }];
          if (p.kind === "bool") { out.push({ v: "true", label: "true" }); out.push({ v: "false", label: "false" }); }
          else (p.sc.enum || []).forEach(function (e) { out.push({ v: String(e), label: String(e) }); });
          return out;
        },
        pvSelected: function (p, o) { return this.pvGet(p) === o.v; },
        pvSet: function (p, ev) {
          var o = this.pvParams(), raw = String(ev.target.value).trim(), v, d = this.devDlg;
          d.errors = Object.assign({}, d.errors); delete d.errors.params;
          if (o === null) { d.errors.params = tr("ws.drv_json_invalid"); return; }
          if (raw === "") delete o[p.key];
          else if (p.kind === "num") {
            if (!/^-?[0-9]+(\.[0-9]+)?$/.test(raw)) { d.errors.params = tr("ws.drv_bad_number", { key: p.key }); return; }
            o[p.key] = Number(raw);
          } else if (p.kind === "list") {
            var it = p.sc.items, isNum = [].concat(it.type || [])[0] !== "string", bad = false, list = raw.split(/[\s,;]+/).filter(Boolean).map(function (x) {
              if (!isNum) return x;
              var n = Number(x);
              if (!/^-?[0-9]+(\.[0-9]+)?$/.test(x) || (it.type === "integer" && !Number.isInteger(n)) || (it.minimum !== undefined && n < it.minimum) || (it.maximum !== undefined && n > it.maximum)) bad = true;
              return n;
            });
            if (bad) { d.errors.params = tr("ws.drv_bad_list", { key: p.key }); return; }
            o[p.key] = list;
          } else if (p.kind === "bool") o[p.key] = raw === "true";
          else if (p.kind === "enum") { v = (p.sc.enum || []).filter(function (e) { return String(e) === raw; })[0]; o[p.key] = v === undefined ? raw : v; }
          else o[p.key] = raw;
          d.f.params = Object.keys(o).length ? JSON.stringify(o, null, 2) : "";
          d.f.paramsTouched = true;
        },
        // Duplicate: the New Device dialog filled in from this device, with its tags, for the same channel or another
        freeDeviceName: function (channel, base) {
          var taken = {};
          this.channelList().forEach(function (c) { if (c.name === channel) c.devices.forEach(function (d) { taken[d.id] = true; }); });
          var name = base, n = 2;
          while (taken[channel + "/" + name]) { name = base + n; n++; }
          return name;
        },
        openDuplicateDevice: function () {
          var id = this.selDeviceId(), d = id ? this.cfg[id] : null;
          if (!this.canEdit() || !id) return;
          if (!d) { this.say(tr("writes.meta_pending")); return; }
          var f = { name: this.freeDeviceName(d.channel, d.name + tr("ws.copy_suffix")), driver: d.driver, host: d.host, port: String(d.port), enabled: d.enabled !== false, params: pretty(d.params) };
          ["scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms"].forEach(function (k) { f[k] = d[k] === undefined || d[k] === null ? "" : String(d[k]); });
          this.dvDynamicFields(f, d);
          this.pbFill(f, d.publish);
          this.lnFill(f, d);
          this.dlg = { open: false, tab: "general", kind: "" };
          this.devDlg = { open: true, mode: "new", dup: id, channel: d.channel, id: "", orig: null, f: f, errors: {}, error: "", busy: false, test: "", testClass: "", lastDriver: d.driver,
                          copyTags: JSON.parse(JSON.stringify(d.tags || [])) };
          this.loadDrivers(); this.ensureDriverInfo(d.driver);
          this.focusDv();
        },
        dvIsDup: function () { return !!this.devDlg.dup; },
        // the scan mode (left out of the file while it is periodic), and dynamic tags (TAG-13) as the dialog's three fields
        dvDynamicFields: function (f, d) {
          f.scan_mode = d.scan_mode || "periodic";
          var dt = d.dynamic_tags || {};
          f.dynamic = dt.enabled === true;
          f.dynamic_max = dt.max === undefined || dt.max === null ? "" : String(dt.max);
          f.dynamic_idle_s = dt.idle_s === undefined || dt.idle_s === null ? "" : String(dt.idle_s);
        },
        focusDv: function () { focusDialog("ws-ddlg"); },
        closeDv: function () { this.devDlg = { open: false, mode: "", channel: "", id: "", orig: null, f: {}, errors: {}, error: "", busy: false, test: "", testClass: "" }; },
        dvTitle: function () { if (this.devDlg.dup) return tr("ws.duplicate_device_title", { name: this.devDlg.dup, n: (this.devDlg.copyTags || []).length }); return this.devDlg.mode === "edit" ? tr("ws.edit_device_title", { name: this.devDlg.id }) : tr("ws.new_device_title", { channel: this.devDlg.channel }); },
        dvIsNew: function () { return this.devDlg.mode === "new"; },
        dvOk: function () { return tr(this.devDlg.mode === "edit" ? "ws.save" : "ws.create"); },
        dvErr: function (k) { return this.devDlg.errors[k] || ""; },
        dvDefault: function (k) { return DEVICE_DEFAULTS[k] === undefined ? "" : String(DEVICE_DEFAULTS[k]); },
        dvCanSubmit: function () { return !this.devDlg.busy && !!this.devDlg.f.host && !!this.devDlg.f.driver && (this.devDlg.mode === "edit" || !!(this.devDlg.f.name || "").trim()); },
        // the form as values: numbers parsed, empty optional numbers left out, params as an object; errors by field
        dvValues: function (errs) {
          var f = this.devDlg.f, out = {};
          function num(k, required) {
            var t = String(f[k] === undefined ? "" : f[k]).trim();
            if (!t) { if (required) errs[k] = tr("ws.field_required"); return; }
            if (!/^-?[0-9]+$/.test(t)) { errs[k] = tr("ws.field_integer"); return; }
            out[k] = parseInt(t, 10);
          }
          var noEp = this.dvNoEndpoint(String(f.driver).trim());
          out.driver = String(f.driver).trim(); out.host = String(f.host).trim() || (noEp ? "sim" : ""); out.enabled = !!f.enabled;
          num("port", !noEp);
          if (noEp && out.port === undefined) out.port = 0;
          ["scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms"].forEach(function (k) { num(k, false); });
          var perr = {}, params = parseJsonField(f.params, "params", perr);
          if (params === undefined) errs.params = perr.params; else out.params = params || {};
          if (f.scan_mode !== "periodic" || (this.devDlg.orig && this.devDlg.orig.scan_mode)) out.scan_mode = f.scan_mode;
          // dynamic tags: a device that never had them and has them off keeps the block out of its file
          var orig = this.devDlg.orig, had = !!(orig && orig.dynamic_tags);
          if (f.dynamic || had) {
            var dt = { enabled: !!f.dynamic };
            [["dynamic_max", "max", 1, 10000], ["dynamic_idle_s", "idle_s", 5, 3600]].forEach(function (r) {
              var t = String(f[r[0]] === undefined ? "" : f[r[0]]).trim();
              if (!t) return;
              if (!/^[0-9]+$/.test(t) || parseInt(t, 10) < r[2] || parseInt(t, 10) > r[3]) { errs[r[0]] = tr("ws.dyn_range", { lo: r[2], hi: r[3] }); return; }
              dt[r[1]] = parseInt(t, 10);
            });
            out.dynamic_tags = dt;
          }
          // how the device is published (publish.js): only what the fields set
          var pub = this.pbValues(f, errs);
          if (Object.keys(pub).length) out.publish = pub;
          Object.assign(out, this.lnValues(f, errs));      // timing.js
          return out;
        },
        // a merge patch (RFC 7386) against the device as loaded: changed keys only, removed params keys as null
        dvPatch: function (vals) {
          var o = this.devDlg.orig, patch = {}, self = this;
          ["driver", "host", "enabled", "port", "scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms"].forEach(function (k) {
            if (vals[k] !== undefined && vals[k] !== o[k]) patch[k] = vals[k];
          });
          if (vals.scan_mode && vals.scan_mode !== (o.scan_mode || "periodic")) patch.scan_mode = vals.scan_mode;
          var oldP = o.params || {}, newP = vals.params || {}, pp = {}, any = false;
          Object.keys(newP).forEach(function (k) { if (JSON.stringify(newP[k]) !== JSON.stringify(oldP[k])) { pp[k] = newP[k]; any = true; } });
          Object.keys(oldP).forEach(function (k) { if (!(k in newP)) { pp[k] = null; any = true; } });
          if (any) patch.params = pp;
          var pubp = this.pbPatch(vals.publish || {}, o.publish);
          if (Object.keys(pubp).length) patch.publish = pubp;
          Object.assign(patch, this.lnPatch(vals, o));
          // dynamic tags: only the keys that changed (a merge patch merges the block)
          if (vals.dynamic_tags) {
            var od = o.dynamic_tags || {}, dp = {};
            Object.keys(vals.dynamic_tags).forEach(function (k) { if (vals.dynamic_tags[k] !== od[k] && !(k === "enabled" && !vals.dynamic_tags[k] && !od.enabled)) dp[k] = vals.dynamic_tags[k]; });
            if (Object.keys(dp).length) patch.dynamic_tags = dp;
          }
          return patch;
        },
        submitDv: function () {
          var self = this, d = this.devDlg, errs = {};
          if (!this.dvCanSubmit()) return;
          var vals = this.dvValues(errs);
          d.errors = errs; d.error = "";
          if (Object.keys(errs).length) return;
          var req, rev = this.cfgRevision;
          if (d.mode === "new") {
            vals.name = String(d.f.name).trim();
            if (d.copyTags) vals.tags = d.copyTags;
            req = call("POST", "/api/v1/channels/" + enc(d.channel) + "/devices", { body: vals, rev: rev });
          } else {
            var patch = this.dvPatch(vals);
            if (!Object.keys(patch).length) { this.closeDv(); this.say(tr("ws.no_changes")); return; }
            req = call("PATCH", "/api/v1/devices/" + encId(d.id), { body: patch, rev: rev });
          }
          d.busy = true;
          req.then(function () {
            var mode = d.mode, id = d.mode === "new" ? d.channel + "/" + vals.name : d.id;
            self.closeDv(); changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
            self.say(tr(mode === "new" ? "ws.device_created" : "ws.device_saved", { name: id }));
            location.hash = "#/tree/dev/" + encId(id);
          }).catch(function (e) {
            var cur = self.devDlg;
            cur.busy = false;
            if (e.status === 422 && e.data && Array.isArray(e.data.detail)) {
              var sp = splitErrors(e, self.devFieldKeys());
              cur.errors = sp.fields; cur.error = self.clean(sp.general.join(" "));
            } else cur.error = self.failText(e);
            if (e.status === 412 || e.status === 428) self.refreshAll();
          });
        },
        // Test connection: the unsaved device, connect once (POST /devices/test), nothing is saved
        testDv: function () {
          var self = this, d = this.devDlg, errs = {};
          var vals = this.dvValues(errs);
          d.errors = errs; d.test = ""; d.testClass = "";
          if (Object.keys(errs).length) return;
          vals.name = d.mode === "edit" ? d.f.name : String(d.f.name || "").trim() || "test";
          vals.channel = d.channel || (this.wz.open ? this.wz.channelName.trim() : "");
          // the engine reads the device as a whole (POST /devices/test): its id, and the tags it would poll
          vals.id = vals.channel + "/" + vals.name;
          vals.tags = d.mode === "edit" && d.orig && Array.isArray(d.orig.tags) ? d.orig.tags : this.wz.open ? this.wzTags({}) : [];
          d.test = tr("ws.testing"); d.testClass = "muted";
          call("POST", "/api/v1/devices/test", { body: vals }).then(function (r) {
            var cur = self.devDlg;
            if (r && r.ok === false) {
              var why = r.error || r.message || "";
              if (!why && r.values) {            // the device answered but not every tag read: say how many and why
                var by = {}; Object.keys(r.values).forEach(function (k) { var q = String((r.values[k] || {}).quality || ""); by[q] = (by[q] || 0) + 1; });
                why = tr("ws.test_tags_bad", { good: r.good || 0, tags: r.tags || 0, detail: Object.keys(by).filter(function (q) { return q && q !== "good"; }).map(function (q) { return q + " " + by[q]; }).join(", ") });
              }
              cur.test = tr("ws.test_failed", { error: why }); cur.testClass = "error";
            }
            else if (r && r.tags === 0) { cur.test = tr("ws.test_no_tags"); cur.testClass = "muted"; }
            else {
              var ms = r && (r.ms !== undefined ? r.ms : r.latency_ms);
              cur.test = ms !== undefined && ms !== null ? tr("ws.test_ok_ms", { ms: Math.round(ms) }) : tr("ws.test_ok"); cur.testClass = "ok";
            }
          }).catch(function (e) {
            var cur = self.devDlg;
            cur.test = tr("ws.test_failed", { error: self.failText(e) });
            cur.testClass = "error";
          });
        },
        // ---- tag changes (D-164 routes): New, Add in bulk, Edit, Delete. Edit sends a merge patch of the changed keys.
        tagFieldKeys: function () { return ["name", "address", "dtype", "array", "scan_ms", "description", "enabled", "scale"]; },
        blankTag: function (prefix) {
          return { name: prefix || "", address: "", dtype: "float32", array: "", scan_ms: "", description: "", enabled: true,
                   scaled: false, stype: "linear", raw_lo: "0", raw_hi: "1000", eng_lo: "0", eng_hi: "1000", units: "", clamp_lo: false, clamp_hi: false, negate: false, sdtype: "" };
        },
        openNewTag: function (bulk) {
          var dev = this.selDeviceId();
          if (!this.canEdit() || !dev) return;
          var prefix = "";
          if (!bulk && this.sel.kind === "tag" && this.sel.tag.indexOf(".") > 0) prefix = this.sel.tag.slice(0, this.sel.tag.lastIndexOf(".") + 1);
          this.tagDlg = { open: true, mode: bulk ? "bulk" : "new", device: dev, name: "", orig: null, f: this.blankTag(prefix), bulk: "", errors: {}, error: "", busy: false };
          this.ensureDriverInfo(this.tgDriverName());
          this.focusTg();
        },
        openEditTag: function () {
          var dev = this.selDeviceId(), t = dev && this.sel.kind === "tag" ? this.tagConf(dev, this.sel.tag) : null;
          if (!this.canEdit() || !t) return;
          var f = this.blankTag(""), sc = t.scale;
          f.name = t.name; f.address = t.address; f.dtype = t.dtype; f.enabled = t.enabled !== false; f.description = t.description || "";
          f.scan_ms = t.scan_ms === undefined || t.scan_ms === null ? "" : String(t.scan_ms);
          f.array = arrayText(t.array);
          if (sc) {
            f.scaled = true; f.stype = sc.type || "linear";
            ["raw_lo", "raw_hi", "eng_lo", "eng_hi"].forEach(function (k) { if (sc[k] !== undefined && sc[k] !== null) f[k] = String(sc[k]); });
            f.units = sc.units || ""; f.sdtype = sc.dtype || ""; f.clamp_lo = !!sc.clamp_lo; f.clamp_hi = !!sc.clamp_hi; f.negate = !!sc.negate;
          }
          this.dlg = { open: false, tab: "general", kind: "" };
          this.tagDlg = { open: true, mode: "edit", device: dev, name: t.name, orig: JSON.parse(JSON.stringify(t)), f: f, bulk: "", errors: {}, error: "", busy: false };
          this.ensureDriverInfo(this.tgDriverName());
          this.focusTg();
        },
        // the driver of the device the tag dialog is for, with its address examples and data types
        tgDriverName: function () { var c = this.cfg[this.tagDlg.device]; return c && c.driver ? c.driver : ""; },
        tgInfo: function () { return this.drvInfo[this.tgDriverName()] || null; },
        tgExamples: function () { return this.tgForms().map(function (a) { return a.example; }); },
        tgDtypes: function () { var i = this.tgInfo(); return i && i.dtypes && i.dtypes.length ? i.dtypes : DTYPES; },
        // the Array field (D-471) is offered for a driver that reads arrays (the catalogue's `arrays`), and for a tag that has one
        tgArrays: function () { var i = this.tgInfo(); return !!(i && i.arrays) || !!String(this.tagDlg.f.array || "").trim(); },
        // ---- tag CSV: export the selected device's tags; import a file (KEPServerEX column and data type names too) into the bulk box
        exportTagsCsv: function () {
          var id = this.selDeviceId(), c = id ? this.cfg[id] : null, tags = (c && c.tags) || [];
          if (!id || !tags.length) { this.say(tr("ws.csv_none")); return; }
          var lines = [["Tag Name", "Address", "Data Type", "Scan Rate", "Description"].join(",")];
          tags.forEach(function (t) { lines.push([t.name, t.address, t.dtype, t.scan_ms, t.description].map(csvCell).join(",")); });
          var file = id.replace(/[^A-Za-z0-9._-]+/g, "_") + "-tags.csv";
          var blob = new Blob([lines.join("\r\n") + "\r\n"], { type: "text/csv" });
          var a = document.createElement("a");
          a.href = URL.createObjectURL(blob); a.download = file;
          document.body.appendChild(a); a.click();
          setTimeout(function () { URL.revokeObjectURL(a.href); a.remove(); }, 1000);
          this.say(tr("ws.csv_exported", { n: tags.length, file: file }));
        },
        importTagsCsv: function () {
          var self = this, inp = document.createElement("input");
          if (!this.canEdit() || !this.selDeviceId()) return;
          inp.type = "file"; inp.accept = ".csv,.tsv,.txt,text/csv";
          inp.addEventListener("change", function () {
            var f = inp.files && inp.files[0];
            if (!f) return;
            var r = new FileReader();
            r.onload = function () { self.tagsFromCsv(String(r.result || ""), f.name); };
            r.readAsText(f);
          });
          inp.click();
        },
        tagsFromCsv: function (text, file) {
          var rows = parseCsv(text), col = { name: 0, address: 1, dtype: 2 }, head = rows[0] || [], out = [], n;
          var dc = this.cfg[this.selDeviceId()], di = dc && this.drvInfo[dc.driver], offered = di && di.dtypes && di.dtypes.length ? di.dtypes : DTYPES;
          var lower = head.map(function (h) { return String(h).trim().toLowerCase(); });
          if (lower.indexOf("address") >= 0) {
            col = { name: Math.max(lower.indexOf("tag name"), lower.indexOf("name")), address: lower.indexOf("address"),
                    dtype: Math.max(lower.indexOf("data type"), lower.indexOf("datatype"), lower.indexOf("type")) };
            if (lower.indexOf("tag name") < 0 && lower.indexOf("name") < 0) col.name = 0;
            rows = rows.slice(1);
          }
          rows.forEach(function (r) {
            var name = String(r[col.name] || "").trim(), addr = String(r[col.address] || "").trim(), dt = col.dtype >= 0 ? String(r[col.dtype] || "").trim() : "";
            if (!name || !addr) return;
            dt = KEP_DTYPES[dt.toLowerCase()] || dt;
            if (KEP_WIDER[dt] && offered.indexOf(dt) < 0) dt = KEP_WIDER[dt];
            out.push([name, addr, dt].join("\t"));
          });
          n = out.length;
          if (!n) { this.say(tr("ws.csv_empty", { file: file })); return; }
          this.openNewTag(true);
          this.tagDlg.bulk = out.join("\n");
          this.say(tr("ws.csv_loaded", { n: n, file: file }));
        },
        focusTg: function () { focusDialog("ws-tdlg"); },
        closeTg: function () { this.tagDlg = { open: false, mode: "", device: "", name: "", orig: null, f: {}, bulk: "", errors: {}, error: "", busy: false }; },
        tgTitle: function () {
          var d = this.tagDlg;
          return d.mode === "edit" ? tr("ws.edit_tag_title", { name: d.name }) : d.mode === "bulk" ? tr("ws.bulk_title", { device: d.device }) : tr("ws.new_tag_title", { device: d.device });
        },
        tgIsNew: function () { return this.tagDlg.mode === "new"; },
        tgIsBulk: function () { return this.tagDlg.mode === "bulk"; },
        tgIsEdit: function () { return this.tagDlg.mode === "edit"; },
        tgOk: function () { return tr(this.tagDlg.mode === "edit" ? "ws.save" : "ws.create"); },
        tgErr: function (k) { return this.tagDlg.errors[k] || ""; },
        tgScaled: function () { return !!this.tagDlg.f.scaled; },
        tgScaleDtypes: function () { return DTYPES.filter(function (d) { return ["bool", "string", "date"].indexOf(d) < 0; }); },
        tgCanSubmit: function () {
          var d = this.tagDlg;
          if (d.busy) return false;
          if (d.mode === "bulk") return !!(d.bulk || "").trim();
          return !!(d.f.name || "").trim() && !!(d.f.address || "").trim();
        },
        // one line of the bulk box: "name, address[, data type]"; the data type falls back to the one picked above
        tgBulkLines: function (errs) {
          var d = this.tagDlg, out = [], seen = {};
          String(d.bulk || "").split(/\r?\n/).forEach(function (line, i) {
            if (!line.trim()) return;
            var parts = splitTagLine(line);
            var bad = "";
            if (parts.length < 2 || !parts[0] || !parts[1]) bad = tr("ws.bulk_line_short", { n: i + 1 });
            else if (parts.length > 3) bad = tr("ws.bulk_line_long", { n: i + 1 });
            else if (parts[2] && DTYPES.indexOf(parts[2]) < 0) bad = tr("ws.bulk_line_type", { n: i + 1, type: parts[2] });
            else if (seen[parts[0]]) bad = tr("ws.bulk_line_dup", { n: i + 1, name: parts[0] });
            if (bad) { errs.bulk = (errs.bulk ? errs.bulk + " " : "") + bad; return; }
            seen[parts[0]] = true;
            out.push({ name: parts[0], address: parts[1], dtype: parts[2] || d.f.dtype });
          });
          return out;
        },
        // the single-tag form as a body: numbers parsed, empty optional values left out; errors by field
        tgValues: function (errs) {
          var f = this.tagDlg.f, out = { name: String(f.name).trim(), address: String(f.address).trim(), dtype: f.dtype, enabled: !!f.enabled };
          if (!out.name) errs.name = tr("ws.field_required");
          if (!out.address) errs.address = tr("ws.field_required");
          var sc = String(f.scan_ms === undefined ? "" : f.scan_ms).trim();
          if (sc) { if (/^[0-9]+$/.test(sc)) out.scan_ms = parseInt(sc, 10); else errs.scan_ms = tr("ws.field_integer"); }
          if (String(f.description || "").trim()) out.description = String(f.description).trim();
          var ar = String(f.array || "").trim();
          if (ar) { var shape = parseArrayShape(ar); if (shape) out.array = shape; else errs.array = tr("ws.array_bad"); }
          if (f.scaled) {
            var scale = { type: f.stype }, ok = true;
            ["raw_lo", "raw_hi", "eng_lo", "eng_hi"].forEach(function (k) {
              var t = String(f[k] === undefined ? "" : f[k]).trim();
              if (!t || isNaN(Number(t))) { errs["scale." + k] = tr("ws.field_number"); ok = false; } else scale[k] = Number(t);
            });
            if (f.units && String(f.units).trim()) scale.units = String(f.units).trim();
            scale.clamp_lo = !!f.clamp_lo; scale.clamp_hi = !!f.clamp_hi; scale.negate = !!f.negate;
            if (f.sdtype) scale.dtype = f.sdtype;
            if (ok) out.scale = scale;
          }
          return out;
        },
        // a merge patch (RFC 7386) against the tag as loaded: changed keys only, null removes (description, scan_ms, scale)
        tgPatch: function (vals) {
          var o = this.tagDlg.orig, patch = {};
          ["address", "dtype", "enabled"].forEach(function (k) { if (vals[k] !== o[k]) patch[k] = vals[k]; });
          if ((vals.description || "") !== (o.description || "")) patch.description = vals.description || null;
          if (vals.scan_ms !== (o.scan_ms === undefined ? undefined : o.scan_ms)) patch.scan_ms = vals.scan_ms === undefined ? null : vals.scan_ms;
          if (JSON.stringify(vals.scale || null) !== JSON.stringify(o.scale || null)) patch.scale = vals.scale || null;
          if (JSON.stringify(vals.array || null) !== JSON.stringify(o.array || null)) patch.array = vals.array || null;
          return patch;
        },
        submitTg: function () {
          var self = this, d = this.tagDlg, errs = {}, req, rev = this.cfgRevision, base = "/api/v1/devices/" + encId(d.device) + "/tags", done;
          if (!this.tgCanSubmit()) return;
          d.errors = {}; d.error = "";
          if (d.mode === "bulk") {
            var lines = this.tgBulkLines(errs);
            if (Object.keys(errs).length) { d.errors = errs; return; }
            if (!lines.length) return;
            req = call("POST", base, { body: lines, rev: rev });
            done = function () { self.say(tr("ws.tags_created", { n: lines.length })); location.hash = "#/tree/dev/" + encId(d.device); };
          } else {
            var vals = this.tgValues(errs);
            d.errors = errs;
            if (Object.keys(errs).length) return;
            if (d.mode === "new") {
              req = call("POST", base, { body: vals, rev: rev });
              done = function () { self.say(tr("ws.tag_created", { name: vals.name })); location.hash = self.tagHref(d.device, vals.name); };
            } else {
              var patch = this.tgPatch(vals);
              if (!Object.keys(patch).length) { this.closeTg(); this.say(tr("ws.no_changes")); return; }
              req = call("PATCH", base + "/" + enc(d.name), { body: patch, rev: rev });
              done = function () { self.say(tr("ws.tag_saved", { name: d.name })); };
            }
          }
          d.busy = true;
          req.then(function () {
            self.closeTg(); changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll(); done();
          }).catch(function (e) {
            var cur = self.tagDlg;
            cur.busy = false;
            if (e.status === 422 && e.data && Array.isArray(e.data.detail)) {
              var sp = splitErrors(e, self.tagFieldKeys());
              cur.errors = sp.fields; cur.error = self.clean(sp.general.join(" "));
            } else cur.error = e.status === 409 && e.data && typeof e.data.detail === "string" ? e.data.detail : self.failText(e);
            if (e.status === 412 || e.status === 428) self.refreshAll();
          });
        },
        // ---- the write path (RFC 0002 phase 1; only when the node is built with it and has it switched on) ---------------
        // Why the selected tag cannot be changed by this person now, or "" when it can. Every refusal the pipeline has
        // is the engine's to make; this only avoids offering what is certain to be refused, and says why.
        writeBlock: function (id, tagName) {
          var w = Alpine.store("app").writes, role = Alpine.store("app").stations ? "operator" : Alpine.store("app").role;     // access by station writes as an operator
          if (!w || !w.built) return tr("writes.not_built");
          if (!w.enabled) return tr("writes.off");
          if (w.kill_switch) return tr("writes.stopped");
          if (!may("plc.write", this.channelOf(id))) return tr("writes.role_needed");
          var d = this.cfg[id], t = this.tagConf(id, tagName);
          if (!d || !t) return tr("writes.meta_pending");
          if (!d.writes || !d.writes.enabled) return tr("writes.device_off");
          var g = t.write;
          if (!g) return tr("writes.no_grant");
          if (!(g.interfaces || []).some(function (i) { return (w.interfaces || []).indexOf(i) !== -1; })) return tr("writes.no_interface");
          if ((g.roles || []).indexOf(role) === -1) return tr("writes.role_not_in_grant", { role: role });
          return "";
        },
        writeOffered: function () { var w = Alpine.store("app").writes; return !!(w && w.built && w.enabled); },
        writeItem: function () {
          var id = this.selDeviceId(), tag = this.sel.kind === "tag" ? this.sel.tag : "";
          var why = tag ? this.writeBlock(id, tag) : tr("writes.pick_tag");
          return { key: "write_tag", label: tr("writes.menu_write"), disabled: !!why, title: why };
        },
        openWrite: function () {
          var id = this.selDeviceId(), tag = this.sel.kind === "tag" ? this.sel.tag : "";
          var why = tag ? this.writeBlock(id, tag) : tr("writes.pick_tag");
          if (why) { this.say(why); return; }
          this.dlg = { open: false, tab: "general", kind: "" };
          window.opentagWrites.ask({ what: "write", device: id, tag: tag, conf: this.tagConf(id, tag) });
        },
        openWrites: function () { window.opentagWrites.ask({ what: "requests" }); },
        openGrant: function () { if (this.sel.kind === "tag") window.opentagWrites.ask({ what: "grant", device: this.sel.id, tag: this.sel.tag }); },
        grantItem: function () {
          var c = this.sel.kind === "tag" ? this.tagConf(this.sel.id, this.sel.tag) : null;
          return { key: "write_grant", label: tr(c && c.write ? "writes.menu_rules" : "writes.menu_grant"), disabled: !c, title: "" };
        },
        wpAllowed: function () { return maySomewhere("plc.write") || maySomewhere("plc.approve") || mayAll("plc.maintain"); },
        readOnlyNote: function () { return tr(this.writesLive() ? (this.wpAllowed() ? "writes.note_on" : "writes.note_viewer") : this.writesInfo() && this.writesInfo().kill_switch ? "writes.note_stopped" : "tree.read_only"); },
        writesBadge: function () { var w = this.writesInfo(); return w && w.waiting ? tr("writes.badge", { n: w.waiting }) : ""; },
        canEditDlg: function () { return this.dlg.open && this.dlg.tab !== "about" && this.dlg.kind === "device" && this.canEdit(); },
        editFromDlg: function () { this.openEditDevice(); },
        // a short message in the status bar
        say: function (text) {
          var self = this;
          this.hint = text;
          if (this._hintTimer) clearTimeout(this._hintTimer);
          this._hintTimer = setTimeout(function () { self.hint = ""; }, 4000);
        },
        isDark: function () { return this.theme === "dark" || (this.theme === "" && !!(window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches)); },
        toggleTheme: function () { this.theme = this.isDark() ? "light" : "dark"; writePref(THEME_KEY, this.theme); applyTheme(this.theme); },

        // menus: data, not markup, so the labels stay in the string table
        nodeKind: function () { return this.sel.kind; },
        hasProps: function () { var k = this.sel.kind; return k === "root" || k === "channel" || k === "device" || k === "tag"; },
        newDeviceItem: function () {
          return { key: "new_device", label: tr("ws.new_device"), disabled: !this.canEdit() || !this.newDeviceChannel(), title: this.writeBlocked("new_device") };
        },
        duplicateDeviceItem: function () {
          return { key: "duplicate_device", label: tr("ws.duplicate_device"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.writeBlocked("edit_device") };
        },
        tagsEnabledItems: function () {
          var off = !this.canEdit() || !this.selectedTagNames().length, why = off ? this.writeBlocked("edit_tag") : "";
          return [{ key: "enable_tags", label: tr("ws.enable_tags"), disabled: off, title: why }, { key: "disable_tags", label: tr("ws.disable_tags"), disabled: off, title: why }];
        },
        editDeviceItem: function () {
          return { key: "edit_device", label: tr("ws.edit_device"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.writeBlocked("edit_device") };
        },
        newItems: function (kind) {
          var out = [];
          if (kind === "root" || kind === "channel" || kind === "device" || kind === "tag" || kind === "group") {
            if (kind === "root") out.push({ key: "new_channel", label: tr("ws.new_channel"), disabled: !this.canEditAll(), title: this.writeBlocked("new_channel") });
            if (kind === "root") out.push({ key: "new_channel_empty", label: tr("wiz.menu_empty"), disabled: !this.canEditAll(), title: this.writeBlocked("new_channel") });
            if (kind === "channel") out = [this.newDeviceItem()].concat(this.dsItems());
            if (kind === "device" || kind === "tag" || kind === "group") {
              out.push({ key: "new_tag", label: tr("ws.new_tag"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.writeBlocked("new_tag") });
              out.push({ key: "new_tags", label: tr("ws.new_tags_bulk"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.writeBlocked("new_tags") });
              out.push({ key: "new_group", label: tr("grp.new"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.writeBlocked("new_tag") });
              out.push({ key: "import_tags", label: tr("ws.import_tags_csv"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.writeBlocked("import_tags") });
              out.push({ key: "export_tags", label: tr("ws.export_tags_csv"), disabled: !this.selDeviceId() });
              out.push({ key: "browse_tags", label: tr("browse.menu_browse"), disabled: !this.canEdit() || !this.brCanBrowse(), title: this.brBlocked() || this.brGenBlocked() });
              out.push({ key: "auto_generate", label: tr("browse.menu_auto"), disabled: !this.canEdit() || !this.brCanBrowse(), title: this.brBlocked() || this.brGenBlocked() });
              out.push({ key: "gen_tags", label: tr("gen.menu"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.brGenBlocked() });
              out.push({ key: "address_help", label: tr("help.menu"), disabled: !this.selDeviceId() });
            }
          }
          return out;
        },
        editItems: function (kind) {
          if (kind === "group" && this.ctx.dev) return this.groupItems();      // a group row has its own menu (TAG-15)
          var out = this.newItems(kind);
          var node = kind === "root" || kind === "channel" || kind === "device" || kind === "tag";
          if (out.length) out.push({ key: "sep1", label: "", sep: true });
          if (node) {
            if (kind === "device" || kind === "tag") out.push(this.editDeviceItem());
            if (kind === "device" || kind === "tag") out.push(this.duplicateDeviceItem());
            if (kind === "channel") out.push(this.cpItem());
            if (kind === "channel" || kind === "device") out.push(this.mvItem(kind));
            if (kind === "tag" && this.writeOffered()) out.push(this.writeItem());
            if (kind === "tag" && mayAll("writes.grant") && this.writeOffered() && window.opentagWrites.managed()) out.push(this.grantItem());
            if (kind === "tag") this.tagsEnabledItems().forEach(function (it) { out.push(it); });
            if (kind === "tag") out.push({ key: "edit_tag", label: tr("ws.edit_tag"), disabled: !this.canEdit() || !this.tagConf(this.sel.id, this.sel.tag), title: this.writeBlocked("edit_tag") });
            if (kind === "tag") out.push({ key: "rename_tag", label: tr("grp.rename_tag"), disabled: !this.canEdit() || !this.tagConf(this.sel.id, this.sel.tag), title: this.writeBlocked("rename_tag") });
            out.push({ key: "properties", label: tr("ws.properties"), shortcut: "F2" });
            out.push({ key: "delete", label: tr("ws.delete"), disabled: !this.canDeleteHere(), title: this.writeBlocked("delete"), shortcut: "Del" });
            if (kind === "channel") out.push({ key: "toggle_channel", label: tr(this.channelEnabled(this.sel.id) ? "ws.disable_channel" : "ws.enable_channel"), disabled: !this.canEdit(), title: this.writeBlocked("toggle_channel") });
            out.push({ key: "diagnostics", label: tr("ws.diagnostics") });
            if (kind === "device" || kind === "tag") out.push({ key: "field_check", label: tr("fc.menu"), disabled: !this.fcCanRun(), title: this.fcBlocked() });
            out.push({ key: "sep2", label: "", sep: true });
          }
          if (kind === "device" || kind === "tag") out.push({ key: "go", href: this.quickTarget(), label: tr("common.quick_client") });
          if (kind === "tag" && this.trTagHref()) out.push({ key: "go", href: this.trTagHref(), label: tr("trends.tag_button") });
          if (kind === "root" || kind === "channel") out.push({ key: "expand_all", label: tr("ws.expand_all") });
          out.push({ key: "refresh", label: tr("ws.refresh"), shortcut: "F5" });
          return out;
        },
        menus: function () {
          var self = this;
          var all = this.newItems("root").concat(this.newItems("channel"), this.newItems("device"), [this.editDeviceItem(), this.duplicateDeviceItem(), this.mvItem(this.mvOf()), this.cpItem(),
            { key: "edit_tag", label: tr("ws.edit_tag"), disabled: !this.canEdit() || !(this.sel.kind === "tag" && this.tagConf(this.sel.id, this.sel.tag)), title: this.writeBlocked("edit_tag") }].concat(this.tagsEnabledItems()));
          return [
            { id: "file", label: tr("ws.menu_file"), items: [
              { key: "go", href: "#/config", label: tr("ws.project_settings") },
              { key: "go", href: "#/import", label: tr("ws.import_project") },
              { key: "go", href: "#/audit", label: tr("shell.audit") }] },
            { id: "edit", label: tr("ws.menu_edit"), items: all.concat([{ key: "sep", label: "", sep: true }],
              [{ key: "properties", label: tr("ws.properties"), disabled: !this.hasProps(), shortcut: "F2" },
               { key: "delete", label: tr("ws.delete"), disabled: !this.canDeleteHere(), title: this.writeBlocked("delete"), shortcut: "Del" },
               { key: "diagnostics", label: tr("ws.diagnostics"), disabled: !this.hasProps() }]) },
            { id: "view", label: tr("ws.menu_view"), items: [
              { key: "expand_all", label: tr("ws.expand_all") },
              { key: "collapse_all", label: tr("ws.collapse_all") },
              { key: "sep", label: "", sep: true },
              { key: "toggle_log", label: tr(this.logOpen ? "ws.hide_log" : "ws.show_log") },
              { key: "toggle_theme", label: tr(self.isDark() ? "ws.theme_light" : "ws.theme_dark") },
              { key: "refresh", label: tr("ws.refresh"), shortcut: "F5" }] },
            { id: "tools", label: tr("ws.menu_tools"), items: [
              { key: "go", href: "#/quick", label: tr("common.quick_client") },
              { key: "quick_window", label: tr("ws.quick_window") },
              { key: "writes_panel", label: tr("writes.menu_panel") },
              { key: "field_check", label: tr("fc.menu"), disabled: !this.fcCanRun(), title: this.fcBlocked() },
              { key: "go", href: "#/dashboard", label: tr("common.dashboard") },
              { key: "go", href: "#/check", label: tr("ws.check_project") }] },
            { id: "runtime", label: tr("ws.menu_runtime"), items: [
              { key: "refresh", label: tr("ws.refresh") },
              { key: "reload", label: tr("ws.reload_project"), disabled: !this.canReloadNow(), title: tr("ws.reload_hint") }] },
            { id: "help", label: tr("ws.menu_help"), items: [
              { key: "about", label: tr("ws.about") }] },
          ].map(function (m) { return Object.assign(m, { items: m.items.filter(function (i) { return !isNodePage(i.href); }) }); });
        },
        // Quick Client of the selected device (or all devices), as a page or in its own window
        quickTarget: function () { return this.sel.id && (this.sel.kind === "device" || this.sel.kind === "tag") ? href("quick", this.sel.id) : "#/quick"; },
        openQuickWindow: function () {
          var w = window.open(location.pathname + this.quickTarget(), "_blank", "width=1000,height=640");
          if (!w && window.opentagDesktop) return;                     // the desktop app opens the window itself
          if (!w) { location.hash = this.quickTarget(); return; }      // pop-ups are blocked: open it in this window
          try { w.opener = null; } catch (e) { /* cross-origin: nothing to cut */ }
        },
        canReloadNow: function () { var p = Alpine.store("app").pending; return (mayAll("node.operate") || maySomewhere("project.edit")) && !!(p && p.disk_valid !== false && p.pending_reload); },
        toolbarItems: function () {
          var dis = !this.hasProps();
          return [
            { key: "new_channel", icon: "ico-new-channel", label: tr("ws.new_channel"), disabled: !this.canEditAll(), title: this.writeBlocked("new_channel") },
            { key: "new_device", icon: "ico-new-device", label: tr("ws.new_device"), disabled: !this.canEdit() || !this.newDeviceChannel(), title: this.writeBlocked("new_device") },
            { key: "new_tag", icon: "ico-new-tag", label: tr("ws.new_tag"), disabled: !this.canEdit() || !this.selDeviceId(), title: this.writeBlocked("new_tag") },
            { key: "gap", icon: "", label: "", gap: true },
            { key: "properties", icon: "ico-props", label: tr("ws.properties"), disabled: dis, title: tr("ws.properties") },
            { key: "diagnostics", icon: "ico-diag", label: tr("ws.diagnostics"), disabled: dis, title: tr("ws.diagnostics") },
            { key: "delete", icon: "ico-delete", label: tr("ws.delete"), disabled: !this.canDeleteHere(), title: this.writeBlocked("delete") },
            { key: "gap", icon: "", label: "", gap: true },
            { key: "refresh", icon: "ico-refresh", label: tr("ws.refresh"), title: tr("ws.refresh") },
            { key: "go", href: this.quickTarget(), icon: "ico-quick", label: tr("common.quick_client"), title: tr("common.quick_client") },
            { key: "quick_window", icon: "ico-quick-window", label: tr("ws.quick_window"), title: tr("ws.quick_window") },
            { key: "toggle_log", icon: "ico-log", label: tr("ws.event_log"), title: tr("ws.event_log"), pressed: this.logOpen },
            { key: "toggle_theme", icon: "ico-theme", label: tr("ws.theme"), title: tr("ws.theme") },
          ];
        },
        isDisabled: function (it) { return !!it.disabled; },     // always a boolean: Alpine keeps the attribute on undefined
        itemClass: function (it) { return (it.gap ? "tb-gap" : "tb-btn") + (it.pressed ? " on" : ""); },
        pressedAttr: function (it) { return it.pressed === undefined ? null : (it.pressed ? "true" : "false"); },
        iconClass: function (it) { return "ico " + it.icon; },
        toggleMenu: function (m) { this.menu = this.menu === m.id ? "" : m.id; this.ctx = { open: false, kind: "", href: "" }; },
        hoverMenu: function (m) { if (this.menu) this.menu = m.id; },
        closeMenus: function () { this.menu = ""; },
        menuOpen: function (m) { return this.menu === m.id; },
        menuAria: function (m) { return this.menu === m.id ? "true" : "false"; },
        itemRole: function (it) { return it.sep ? "separator" : "menuitem"; },
        runItem: function (it) {
          if (!it || it.disabled || it.sep) return;
          var kind = it.key;
          this.menu = ""; this.ctx = { open: false, kind: "", href: "" };
          if (kind === "go") { location.hash = it.href; }
          else if (kind === "properties") this.openProps("general");
          else if (kind === "diagnostics") this.openProps("diag");
          else if (kind === "about") this.openProps("about");
          else if (kind === "expand_all") this.setAll(true);
          else if (kind === "collapse_all") this.setAll(false);
          else if (kind === "toggle_log") { this.logOpen = !this.logOpen; var self = this; setTimeout(function () { self.fit(); }, 0); }
          else if (kind === "toggle_theme") this.toggleTheme();
          else if (kind === "quick_window") this.openQuickWindow();
          else if (kind === "new_channel") this.openWizard("channel");
          else if (kind === "new_channel_empty") this.openNewChannel();
          else if (kind === "new_device") this.openWizard("device");
          else if (kind === "edit_device") this.openEditDevice();
          else if (kind === "duplicate_device") this.openDuplicateDevice();
          else if (kind === "edit_channel") this.openChannel();
          else if (kind === "move_channel") this.openMove("channel");
          else if (kind === "move_device") this.openMove("device");
          else if (kind === "enable_tags") this.setTagsEnabled(true);
          else if (kind === "disable_tags") this.setTagsEnabled(false);
          else if (kind === "new_tag") this.openNewTag(false);
          else if (kind === "new_tags") this.openNewTag(true);
          else if (kind === "new_group") this.openGroupNew(this.selDeviceId(), this.selGroupPath());
          else if (kind === "group_new") this.openGroupNew(it.dev, it.group);
          else if (kind === "group_new_tag") this.openGroupTag(it.dev, it.group);
          else if (kind === "group_rename") this.openGroupRename(it.dev, it.group);
          else if (kind === "group_props") this.openGroupProps(it.dev, it.group);
          else if (kind === "group_delete") this.openGroupDelete(it.dev, it.group);
          else if (kind === "import_tags") this.importTagsCsv();
          else if (kind === "export_tags") this.exportTagsCsv();
          else if (kind === "edit_tag") this.openEditTag();
          else if (kind === "rename_tag") this.openTagRename();
          else if (kind === "browse_tags") this.openBrowse(false);
          else if (kind === "auto_generate") this.openBrowse(true);
          else if (kind === "field_check") this.openFieldCheck();
          else if (kind === "discover") this.openDiscover();
          else if (kind === "gen_tags") this.openGenerate();
          else if (kind === "address_help") this.openAddressHelp("");
          else if (kind === "write_tag") this.openWrite();
          else if (kind === "write_grant") this.openGrant();
          else if (kind === "writes_panel") this.openWrites();
          else if (kind === "delete") this.openDelete();
          else if (kind === "toggle_channel") this.toggleChannel();
          else if (kind === "refresh") this.refreshAll();
          else if (kind === "reload") { var sh = Alpine.$data(document.body); if (sh && sh.reload) sh.reload(); }
        },
        setAll: function (open) {
          var o = {};
          if (open) {
            o.root = true; o.sys = true;
            this.channelList().forEach(function (c) { o["ch:" + c.name] = true; c.devices.forEach(function (d) { o["dev:" + d.id] = true; }); });
          } else { o.root = true; }
          this.opened = o;
        },
        refreshAll: function () {
          if (ownChange.from && ownChange.from === this.cfgRevision) this.atRevision(ownChange.to);
          this.loadStatus(); this.loadSystem(); this.loadConfig(); this.loadEvents(); this.refreshDevices();
        },
        // context menu (right-click on a tree row or a table row)
        openCtx: function (ev, kind, hrefTo) {
          ev.preventDefault();
          this.menu = "";
          if (hrefTo && location.hash !== hrefTo) location.hash = hrefTo;
          this.ctx = { open: true, kind: kind, href: hrefTo || "" };
          var self = this, x = ev.clientX, y = ev.clientY;
          setTimeout(function () {
            var m = document.getElementById("ws-ctx");
            if (!m) return;
            m.style.left = Math.max(0, Math.min(x, window.innerWidth - m.offsetWidth - 4)) + "px";
            m.style.top = Math.max(0, Math.min(y, window.innerHeight - m.offsetHeight - 4)) + "px";
            var first = m.querySelector("button:not(:disabled)");
            if (first) first.focus();
          }, 0);
        },
        openTreeCtx: function (ev, r) {
          this.openCtx(ev, r.kind === "group" ? "group" : r.kind, r.href);
          if (r.kind === "group") this.ctx = Object.assign({}, this.ctx, { dev: r.dev, group: r.group });
        },
        ctxItems: function () { return this.ctx.open ? this.editItems(this.ctx.kind) : []; },
        closeCtx: function () { this.ctx = { open: false, kind: "", href: "" }; },
        onCtxKey: function (ev) {
          var m = document.getElementById("ws-ctx");
          if (!m) return;
          var items = Array.prototype.slice.call(m.querySelectorAll("button:not(:disabled)"));
          var i = items.indexOf(document.activeElement);
          if (ev.key === "ArrowDown") { ev.preventDefault(); items[(i + 1) % items.length].focus(); }
          else if (ev.key === "ArrowUp") { ev.preventDefault(); items[(i - 1 + items.length) % items.length].focus(); }
        },
        // the properties dialog
        openProps: function (tab) { this.dlg = { open: true, tab: tab || "general", kind: this.sel.kind }; focusDialog("ws-dlg"); },
        closeDlg: function () { this.dlg = { open: false, tab: "general", kind: "" }; },
        dlgTitle: function () { return this.dlg.tab === "about" ? tr("ws.about") : tr("ws.properties_of", { kind: this.kindText(), name: this.title() }); },
        dlgTabs: function () {
          if (this.dlg.tab === "about") return [];
          var k = this.dlg.kind, keys;
          if (k === "channel") keys = ["general", "write_opt", "advanced"];
          else if (k === "device") keys = ["general", "scan_mode", "timing", "demotion", "tag_gen", "redundancy"];
          else if (k === "tag") keys = ["general", "scaling"];
          else keys = ["general"];
          var out = keys.map(function (key) { return { key: key, label: tr("ws.tab_" + key) }; });
          out.push({ key: "diag", label: tr("ws.diagnostics") });
          return out;
        },
        // the read-only tabs after General: settings of the selected node, from the configuration read routes
        isRowsTab: function () { var t = this.dlg.tab; return this.dlg.open && t !== "general" && t !== "diag" && t !== "about"; },
        tabRows: function () {
          var s = this.sel, t = this.dlg.tab, self = this, rows = [];
          function add(label, value) { rows.push({ label: label, value: value === null || value === undefined || value === "" ? "—" : String(value), cls: "" }); }
          var cd = s.id ? (this.cfg[s.id] || this.cfgDevices[s.id]) : null, cc = s.kind === "channel" ? this.cfgChannels[s.id] : null;
          if (t === "advanced" && cc) { add(tr("common.enabled"), this.yesNo(cc.enabled)); if (cc.inter_device_delay_ms) add(tr("line.device_delay"), this.ms(cc.inter_device_delay_ms)); if (cc.serialization_group) { add(tr("line.group"), cc.serialization_group); add(tr("line.per_turn"), cc.transactions_per_turn || 1); } }
          else if (t === "scan_mode" && cd) {
            add(tr("tree.scan_mode"), tr("scanmode." + (cd.scan_mode || "periodic")));
            add(tr("tree.scan"), cd.scan_ms ? this.ms(cd.scan_ms) : null); add(tr("tree.min_scan"), cd.min_scan_ms ? this.ms(cd.min_scan_ms) : null);
            var own = ((this.cfg[s.id] && this.cfg[s.id].tags) || []).filter(function (x) { return x.scan_ms; }).length;
            add(tr("ws.tag_scan_overrides"), own);
          } else if (t === "timing" && cd) { add(tr("tree.timeout"), cd.timeout_ms ? this.ms(cd.timeout_ms) : null); add(tr("tree.retries"), cd.retries); if (cd.connect_timeout_ms) add(tr("line.connect_timeout"), this.ms(cd.connect_timeout_ms)); if (cd.inter_request_delay_ms) add(tr("line.request_delay"), this.ms(cd.inter_request_delay_ms)); }
          else if (t === "demotion" && cd) { add(tr("ws.demote_after"), cd.demote_after); add(tr("ws.demote_for"), cd.demote_for_ms ? this.ms(cd.demote_for_ms) : null); }
          else if (t === "tag_gen" && cd) { add(tr("common.tags"), cd.tags && cd.tags.length !== undefined ? cd.tags.length : cd.tags); }
          else if (t === "redundancy" && cd) { add(tr("common.subdeviceid"), cd.sub_device_id || tr("common.none")); add(tr("tree.topic"), cd.topic); }
          else if (t === "scaling" && s.kind === "tag") {
            var tc = this.tagConf(s.id, s.tag);
            if (tc && tc.scale) Object.keys(tc.scale).forEach(function (k) { add(k, typeof tc.scale[k] === "object" ? self.short(tc.scale[k], 100) : tc.scale[k]); });
            else if (tc) add(tr("tree.scaling"), tr("common.none"));
          }
          return rows;
        },
        tabNote: function () {
          var t = this.dlg.tab;
          if (t === "write_opt") return tr("ws.note_write_opt");
          if (t === "tag_gen") return tr("ws.note_tag_gen");
          if (t === "redundancy") return tr("ws.note_redundancy");
          if (this.tabRows().length === 0) return tr("writes.meta_pending");
          return "";
        },
        tabAria: function (t) { return this.dlg.tab === t.key ? "true" : "false"; },
        tabClass: function (t) { return this.dlg.tab === t.key ? "tab on" : "tab"; },
        setTab: function (t) { this.dlg = { open: true, tab: t.key, kind: this.dlg.kind }; },
        showTab: function (name) { return this.dlg.open && this.dlg.tab === name; },
        aboutRows: function () {
          var h = (this.data && this.data.health) || {}, rows = [];
          rows.push({ label: tr("tree.instance"), value: h.instance || "—", cls: "" });
          rows.push({ label: tr("tree.version"), value: h.version || "—", cls: "" });
          return rows;
        },
        // event log
        // #294: items[] newest first {timestamp, severity, source, event, device, reason}
        loadEvents: function () {
          var self = this;
          return call("GET", "/api/v1/events?limit=200").then(function (r) {
            var list = Array.isArray(r) ? r : (r.events || r.items || []);
            self.events = list.map(function (e) {
              var lv = String(e.severity || e.level || e.min_level || "info").toLowerCase();
              return { ts: String(e.ts || e.time || e.timestamp || "").replace("T", " ").replace(/(\.\d{3})\d*/, "$1").replace(/Z$/, ""),
                       source: (e.source || e.component || "") + (e.device ? " " + e.device : ""),
                       message: (e.message || e.event || e.msg || "") + (e.old !== undefined && e.new !== undefined ? ": " + e.old + " → " + e.new : "") + (e.reason ? " (" + e.reason + ")" : ""),
                       sev: lv === "error" || lv === "critical" || lv === "fatal" ? "error" : (lv === "warn" || lv === "warning" ? "warning" : "info") };
            });
            self.eventsState = "ok";
          }).catch(function (e) { self.events = []; self.eventsState = e.status === 404 ? "missing" : "error"; });
        },
        // the Trace tab (#137): its script is fetched when the tab is first opened, and the tab is shown when it is there
        showEvents: function () { this.evTab = "events"; },
        showTrace: function () {
          var self = this;
          this.evTab = "trace";
          loadScript("trace.js").then(function () { self.traceReady = true; });
        },
        evTabClass: function (name) { return this.evTab === name ? "tab on" : "tab"; },
        evTabAria: function (name) { return this.evTab === name ? "true" : "false"; },
        isEvents: function () { return this.isPane("events") && this.evTab === "events"; },
        isTrace: function () { return this.isPane("events") && this.evTab === "trace" && this.traceReady && mayAll("node.settings"); },
        // the rows the panes show: at or above the chosen severity
        shownEvents: function () {
          var rank = { info: 0, warning: 1, error: 2 }, min = rank[this.evMin] || 0;
          return this.events.filter(function (e) { return rank[e.sev] >= min; });
        },
        sevChoices: function () { return [{ key: "info", label: tr("ws.sev_all") }, { key: "warning", label: tr("ws.sev_warning_up") }, { key: "error", label: tr("ws.sev_error") }]; },
        eventNote: function () {
          if (this.eventsState === "missing") return tr("ws.events_missing");
          if (this.eventsState === "error") return tr("ws.events_error");
          if (this.eventsState === "ok" && !this.events.length) return tr("ws.events_none");
          if (this.eventsState === "ok" && !this.shownEvents().length) return tr("ws.events_filtered");
          return "";
        },
        sevClass: function (e) { return "sev sev-" + e.sev; },
        sevText: function (e) { return tr("ws.sev_" + e.sev); },
        // status bar
        statusEngine: function () { var h = (this.data && this.data.health) || {}; return tr("ws.status_engine", { name: h.instance || "—", version: h.version || "—" }); },
        statusDevices: function () {
          var dv = (((this.data && this.data.health) || {}).devices) || {};
          return tr("ws.status_devices", { n: this.deviceList().length, ok: dv.ok || 0, offline: dv.offline || 0, demoted: dv.demoted || 0 });
        },
        statusCounts: function () {
          var tags = 0, known = false, self = this;
          Object.keys(this.cfgDevices).forEach(function (id) { known = true; tags += self.cfgDevices[id].tags || 0; });
          return tr("ws.status_counts", { channels: this.channelList().length, tags: known ? tags : "—" });
        },
        connClass: function () { return "conn " + (this.error ? "bad" : (this.data ? "ok" : "wait")); },
        connText: function () { return this.error ? tr("ws.conn_lost") : (this.data ? tr("ws.conn_ok") : tr("ws.conn_wait")); },
        // right pane tables
        paneKind: function () {
          var k = this.sel.kind;
          if (k === "root") return "channels";
          if (k === "channel") return "devices";
          if (k === "device" || k === "tag") return "tags";
          if (k === "sys" || k === "systag") return "sys";
          return k;                // aliases, advanced, events
        },
        isPane: function (name) { return this.paneKind() === name; },
        // a hidden table builds no rows (D-660): with 2,000 devices the hidden ones were most of the page's work
        channelItems: function () {
          var f = this.paneFilter.trim().toLowerCase();
          return this.isPane("channels") ? this.channelList().filter(function (c) { return !f || c.name.toLowerCase().indexOf(f) !== -1; }) : [];
        },
        channelRows: function (part) {
          var self = this;
          return part.map(function (c) {
            var drivers = {}, n = 0, bad = 0;
            c.devices.forEach(function (d) { drivers[d.driver] = true; n += (self.cfgDevices[d.id] ? self.cfgDevices[d.id].tags : 0); if (d.state && d.state !== "ok" && d.state !== "disabled" && d.state !== "not_polled") bad += 1; });
            var cc = self.cfgChannels[c.name];
            return { name: c.name, href: "#/tree/ch/" + encId(c.name), drivers: Object.keys(drivers).sort().join(", ") || "—", devices: c.devices.length, tags: n,
                     enabled: cc ? self.yesNo(cc.enabled) : "—", description: (cc && cc.description) || "", dim: !!(cc && cc.enabled === false), icon: "ico-q " + (bad ? "ico-q-bad" : "ico-q-good") };
          });
        },
        deviceItems: function () {
          var f = this.paneFilter.trim().toLowerCase();
          return this.isPane("devices") ? this.channelDevices().filter(function (d) { return !f || d.id.toLowerCase().indexOf(f) !== -1; }) : [];
        },
        deviceRows: function (part) {
          var self = this;
          return part.map(function (d) {
            var cd = self.cfgDevices[d.id] || {};
            return { name: self.deviceLabel(d), href: self.devTreeHref(d), driver: d.driver || cd.driver || "—", host: cd.host || "—", scan: cd.scan_ms ? self.ms(cd.scan_ms) : "—",
                     tags: cd.tags === undefined ? "—" : cd.tags, description: cd.description || "", state: d.state || "offline", dim: d.state === "disabled" || d.state === "not_polled" };
          });
        },
        sysPane: function () { if (this.isPane("sys")) return this.sysItems("pane", this.paneFilter); delete inView.sys.pane; return []; },
        sysRows: function (part) {
          var self = this;
          return !part.length ? [] : this.sysPart("pane", this.paneFilter, part).map(function (t, k) {
            if (!t) return { key: part[k].key, path: "…", href: "", dtype: "", value: "", quality: "none", selected: false };
            return { key: part[k].key, path: t.path, href: "#/tree/sys/" + encId(t.path), dtype: t.dtype || "", value: self.fmt(t.value), quality: t.quality || "", selected: self.sel.kind === "systag" && self.sel.path === t.path };
          });
        },
        sysPaneAt: function () { return this.sel.kind === "systag" ? this.sysAt[this.sysFilter(this.paneFilter)] : ""; },
        paneTitle: function () { return this.title(); },
        paneCount: function () {
          var k = this.paneKind();
          if (k === "channels") return this.channelItems().length;
          if (k === "devices") return this.deviceItems().length;
          if (k === "tags") return this.tagNames().length;
          if (k === "sys") return this.sysPane().length;
          if (k === "events") return this.shownEvents().length;
          return 0;
        },
        paneCountText: function () { var k = this.paneKind(); return k === "aliases" ? "" : k === "advanced" ? tr("ws.items_n", { n: this.drvRows().length }) : tr("ws.items_n", { n: this.paneCount() }); },
        paneNote: function () {
          var k = this.paneKind();
          if (k === "aliases") return tr("ws.aliases_empty");
          if (k === "advanced") return this.drvEmptyText();
          if (k === "channels" && !this.channelItems().length && this.data) return this.paneFilter.trim() ? tr("ws.no_match") : tr("tree.empty");
          if (k === "devices" && this.data && !this.deviceItems().length) return this.paneFilter.trim() ? tr("ws.no_match") : tr("ws.no_devices");
          if (k === "tags" && this.data && !this.tagNames().length) {
            var e = this.devs[this.sel.id];
            if (this.paneFilter.trim()) return tr("ws.no_match");
            if (e && e.loaded && this.cfg[this.sel.id] !== undefined && !this.tagList(this.sel.id).length && !e.error) return tr("ws.no_tags");
          }
          if (k === "sys" && this.sysN[this.sysFilter(this.paneFilter)] === 0) return this.paneFilter.trim() ? tr("ws.no_match") : tr("ws.no_system");
          return "";
        },
        rowPick: function (hrefTo) { if (hrefTo && location.hash !== hrefTo) location.hash = hrefTo; },
        rowOpen: function (hrefTo) { this.rowPick(hrefTo); this.openProps("general"); },
        onRowKey: function (ev, hrefTo) {
          if (ev.key === "Enter") { ev.preventDefault(); this.rowOpen(hrefTo); }
          else if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
            var row = ev.target.closest("tr"), list = row.parentNode.longList, step = ev.key === "ArrowDown" ? 1 : -1;
            ev.preventDefault();
            list.go(list.at(row) + step, true, step);
          }
        },
        tagKey: function (ev, t) {
          if ((ev.ctrlKey || ev.metaKey) && (ev.key === "a" || ev.key === "A")) {
            ev.preventDefault();
            this.marks = this.tagNames().slice(); this.marksDev = this.sel.id;
            return;
          }
          if (ev.shiftKey && (ev.key === "ArrowDown" || ev.key === "ArrowUp")) {
            var rows = this.tagNames(), j = rows.indexOf(t.name) + (ev.key === "ArrowDown" ? 1 : -1);
            ev.preventDefault();
            if (j < 0 || j >= rows.length) return;
            if (!this.anchor) this.anchor = t.name;
            var a = rows.indexOf(this.anchor);
            this.marks = rows.slice(Math.min(a, j), Math.max(a, j) + 1); this.marksDev = this.sel.id;
            ev.target.closest("tbody").longList.go(j, true);
            return;
          }
          this.onRowKey(ev, t.href);
        },
        chKey: function (ev, c) { this.onRowKey(ev, c.href); },
        devKey: function (ev, d) { this.onRowKey(ev, d.href); },
        sysKey: function (ev, t) { this.onRowKey(ev, t.href); },
        // ---- several tags at once: ctrl/cmd-click adds or removes one, shift-click takes a range, ctrl+A all of them,
        // Esc lets go. Delete, Enable and Disable then act on all of them, and so does an edit of a data type or scan rate.
        marked: function () { return this.marksDev === this.sel.id ? this.marks : []; },
        markedCount: function () { return this.marked().length; },
        isMarked: function (n) {
          var all = Alpine.raw(this.marked());
          if (!markSet.has(all)) markSet.set(all, new Set(all));
          return markSet.get(all).has(n);
        },
        selectedTagNames: function () { var m = this.marked(); return m.length ? m.slice() : (this.sel.kind === "tag" ? [this.sel.tag] : []); },
        tagPick: function (t, ev) {
          var id = this.sel.id, cur;
          if (ev && (ev.ctrlKey || ev.metaKey)) {
            cur = this.marked().slice();
            if (!cur.length && this.sel.kind === "tag") cur = [this.sel.tag];
            var i = cur.indexOf(t.name);
            if (i === -1) cur.push(t.name); else cur.splice(i, 1);
            this.marks = cur; this.marksDev = id; this.anchor = t.name;
            return;
          }
          if (ev && ev.shiftKey) {
            var rows = this.tagNames();
            var to = rows.indexOf(t.name), from = rows.indexOf(this.anchor || (this.sel.kind === "tag" ? this.sel.tag : t.name));
            if (from < 0) from = to;
            this.marks = rows.slice(Math.min(from, to), Math.max(from, to) + 1); this.marksDev = id;
            return;
          }
          this.marks = []; this.marksDev = ""; this.anchor = t.name;
          this.rowPick(t.href);
        },
        setTagsEnabled: function (on) {
          var self = this, id = this.selDeviceId(), names = this.selectedTagNames();
          if (!this.canEdit() || !id || !names.length) return;
          var patches = names.map(function (n) { return { name: n, enabled: on }; });
          call("PATCH", "/api/v1/devices/" + encId(id) + "/tags", { body: patches, rev: this.cfgRevision }).then(function () {
            changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
            self.say(tr(on ? "ws.tags_enabled" : "ws.tags_disabled", { n: names.length }));
          }).catch(function (e) { self.say(self.failText(e)); if (e.status === 412 || e.status === 428) self.refreshAll(); });
        },
        // ---- editing a cell in place: double-click Address, Data Type, Scan Rate or Description; Enter saves, Esc cancels
        tagDbl: function (t, ev) {
          var td = ev && ev.target && ev.target.closest ? ev.target.closest("td") : null, col = td ? td.getAttribute("data-col") : "";
          if (col && this.canEdit() && this.tagConf(this.sel.id, t.name)) { this.startEdit(t, col); return; }
          this.tagOpen(t);
        },
        startEdit: function (t, col) {
          var c = this.tagConf(this.sel.id, t.name) || {};
          var text = col === "address" ? c.address : col === "dtype" ? c.dtype : col === "scan_ms" ? (c.scan_ms === undefined || c.scan_ms === null ? "" : String(c.scan_ms)) : (c.description || "");
          this.ensureDriverInfo((this.cfg[this.sel.id] || {}).driver);
          this.edit = { open: true, dev: this.sel.id, name: t.name, col: col, text: text === undefined ? "" : String(text), busy: false };
          setTimeout(function () { var el = document.getElementById("ws-cell-edit"); if (el) { el.focus(); if (el.select) el.select(); } }, 0);
        },
        isEditing: function (t, col) { return this.edit.open && this.edit.name === t.name && this.edit.col === col; },
        cellDtypes: function () { var c = this.cfg[this.sel.id], i = c && this.drvInfo[c.driver]; return i && i.dtypes && i.dtypes.length ? i.dtypes : DTYPES; },
        cancelEdit: function () { this.edit = { open: false, dev: "", name: "", col: "", text: "", busy: false }; },
        noop: function () { /* a key pressed in a cell editor stays there */ },
        commitEdit: function () {
          var e = this.edit, self = this;
          if (!e.open || e.busy) return;
          var id = e.dev, c = this.tagConf(id, e.name) || {}, val = String(e.text).trim(), old, patch = {};
          if (e.col === "scan_ms") {
            old = c.scan_ms === undefined ? null : c.scan_ms;
            if (val === "") val = null;
            else if (!/^[0-9]+$/.test(val)) { this.cancelEdit(); this.say(tr("ws.field_integer")); return; }
            else val = parseInt(val, 10);
          } else if (e.col === "address") {
            old = c.address;
            if (!val) { this.cancelEdit(); this.say(tr("ws.field_required")); return; }
          } else if (e.col === "description") { old = c.description || null; if (val === "") val = null; }
          else old = c.dtype;
          if (val === old) { this.cancelEdit(); return; }
          patch[e.col] = val;
          // an address is one tag's; a data type, scan rate or description goes to every tag picked together
          var names = e.col !== "address" && this.isMarked(e.name) && this.markedCount() > 1 ? this.marked().slice() : [e.name], req;
          e.busy = true;
          if (names.length > 1) req = call("PATCH", "/api/v1/devices/" + encId(id) + "/tags", { body: names.map(function (n) { return Object.assign({ name: n }, patch); }), rev: this.cfgRevision });
          else req = call("PATCH", "/api/v1/devices/" + encId(id) + "/tags/" + enc(e.name), { body: patch, rev: this.cfgRevision });
          req.then(function () {
            self.cancelEdit(); changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
            self.say(names.length > 1 ? tr("ws.tags_saved", { n: names.length }) : tr("ws.tag_saved", { name: e.name }));
          }).catch(function (err) {
            self.cancelEdit(); self.say(self.failText(err));
            if (err.status === 412 || err.status === 428) self.refreshAll();
          });
        },
        chPick: function (c) { this.rowPick(c.href); },
        devPick: function (d) { this.rowPick(d.href); },
        sysPick: function (t) { this.rowPick(t.href); },
        tagOpen: function (t) { this.rowOpen(t.href); },
        chOpen: function (c) { this.rowOpen(c.href); },
        devOpen: function (d) { this.rowOpen(d.href); },
        sysOpen: function (t) { this.rowPick(t.href); },
        tagCtx: function (ev, t) { this.openCtx(ev, "tag", t.href); },
        chCtx: function (ev, c) { this.openCtx(ev, "channel", c.href); },
        devCtx: function (ev, d) { this.openCtx(ev, "device", d.href); },
        treeCtx: function (ev, r) { this.openTreeCtx(ev, r); },
        trSel: function (r) { return r.selected ? "true" : null; },
        trClass: function (r) { return (r.selected ? "sel" : "") + (r.dim ? " dim" : ""); },
        iconCls: function (r) { return "ico " + this.iconOf(r); },
        iconOf: function (r) { return "ico-" + r.kind; },

        // ---- properties panel
        current: function () {
          var s = this.sel, e = s.id ? this.devs[s.id] : null;
          return e || null;
        },
        title: function () {
          var s = this.sel;
          if (s.kind === "channel" || s.kind === "device") return s.id;
          if (s.kind === "tag") return s.id + " · " + s.tag;
          if (s.kind === "sys") return "_System";
          if (s.kind === "systag") return s.path;
          if (s.kind === "aliases") return tr("ws.aliases");
          if (s.kind === "advanced") return tr("ws.advanced");
          if (s.kind === "events") return tr("ws.event_log");
          return tr("ws.connectivity");
        },
        kindText: function () { return ["root", "aliases", "advanced", "events"].indexOf(this.sel.kind) !== -1 ? "" : tr("tree.kind_" + this.sel.kind); },       // those panes are titled by what they are
        props: function () {
          var s = this.sel, self = this, rows = [];
          function add(label, value, cls) { rows.push({ label: label, value: value === null || value === undefined || value === "" ? "—" : String(value), cls: cls || "" }); }
          if (s.kind === "root") {
            var h = (this.data && this.data.health) || { devices: {} }, dv = h.devices || {};
            add(tr("tree.instance"), h.instance); add(tr("tree.version"), h.version);
            add(tr("common.channels"), this.channelList().length); add(tr("common.devices"), this.deviceList().length);
            add(tr("tree.states"), tr("tree.states_text", { ok: dv.ok || 0, offline: dv.offline || 0, demoted: dv.demoted || 0 }));
            add(tr("dashboard.mqtt_link"), tr(h.mqtt_connected ? "dashboard.mqtt_up" : "dashboard.mqtt_down"), h.mqtt_connected ? "ok" : "bad");
            add(tr("dashboard.outbox"), h.saf_queue);
            if (h.initial_scan_ms !== undefined && h.initial_scan_ms !== null) add(tr("tree.initial_scan"), tr("unit.ms", { n: Math.round(h.initial_scan_ms) }));
          } else if (s.kind === "channel") {
            var ch = this.channelList().filter(function (c) { return c.name === s.id; })[0];
            if (ch) {
              var counts = {}, drivers = {}, errs = 0, last = "";
              ch.devices.forEach(function (d) {
                counts[d.state || "offline"] = (counts[d.state || "offline"] || 0) + 1; drivers[d.driver] = true; errs += d.errors || 0;
                if (d.last_good && d.last_good > last) last = d.last_good;
              });
              add(tr("common.name"), ch.name); add(tr("common.devices"), ch.devices.length);
              add(tr("tree.drivers"), Object.keys(drivers).sort().join(", "));
              add(tr("tree.states"), tr("tree.states_text", { ok: counts.ok || 0, offline: counts.offline || 0, demoted: counts.demoted || 0 }));
              add(tr("common.errors"), errs); add(tr("common.last_good"), last ? this.ago(last) : tr("time.never"));
              var cc = this.cfgChannels[ch.name];
              if (cc) {
                var tagsN = 0, enabledDevs = 0;
                ch.devices.forEach(function (d) { var cd = self.cfgDevices[d.id]; if (cd) { tagsN += cd.tags; if (cd.enabled) enabledDevs += 1; } });
                add(tr("common.enabled"), this.yesNo(cc.enabled)); add(tr("common.tags"), tagsN);
                add(tr("tree.description"), cc.description);
                add(tr("tree.devices_enabled"), enabledDevs + " / " + ch.devices.length);
              }
            }
          } else if (s.kind === "device") {
            var e = this.current(), d = e && e.detail, cd = this.cfg[s.id], cs = this.cfgDevices[s.id];
            if (!d && cs) {
              add(tr("common.channel"), cs.channel); add(tr("common.driver"), cs.driver); add(tr("common.host"), cs.host); add(tr("common.port"), cs.port);
              add(tr("common.enabled"), this.yesNo(cs.enabled)); add(tr("common.state"), this.stateText(cs.enabled ? "not_polled" : "disabled"), "state-" + (cs.enabled ? "not_polled" : "disabled"));
              add(tr("common.tags"), cs.tags); add(tr("common.subdeviceid"), cs.sub_device_id || tr("common.none"));
            }
            if (d) {
              add(tr("common.channel"), d.channel); add(tr("common.driver"), d.driver); add(tr("common.host"), d.host); add(tr("common.port"), d.port);
              var st = d.enabled === false ? "disabled" : devState(d);
              add(tr("common.enabled"), this.yesNo(d.enabled)); add(tr("common.state"), this.stateText(st), "state-" + (st || "offline"));
              add(tr("tree.connection"), tr(d.connected ? "device.connected" : "device.not_connected"));
              add(tr("common.tags"), d.tags); add(tr("tree.blocks"), d.blocks);
              add(tr("common.last_good"), this.ago(d.last_good)); add(tr("common.errors"), d.errors); add(tr("common.cycle"), this.ms(d.cycle_ms));
              add(tr("tree.topic"), d.topic); add(tr("common.subdeviceid"), d.sub_device_id || tr("common.none"));
              if (d.last_error) add(tr("tree.last_error"), d.last_error, "bad");
              if (d.last_reason) add(tr("tree.last_reason"), d.last_reason);
              if (d.plan_error) add(tr("tree.plan_error"), d.plan_error, "bad");
              if (d.bad_config && d.bad_config.length) add(tr("common.bad_config_tags"), d.bad_config.join(", "), "warn");
            }
            if (cd || cs) add(tr("tree.description"), (cd || cs).description);
            if (cd) {
              if (cd.scan_mode) add(tr("tree.scan_mode"), tr("scanmode." + cd.scan_mode));
              add(tr("tree.scan"), this.ms(cd.scan_ms)); add(tr("tree.min_scan"), this.ms(cd.min_scan_ms));
              add(tr("tree.timeout"), this.ms(cd.timeout_ms)); add(tr("tree.retries"), cd.retries);
              if (cd.hosts && cd.hosts.length) add(tr("line.active_path"), (d && d.active_path) || null);
              add(tr("tree.demotion"), tr("tree.demotion_text", { n: cd.demote_after, time: this.ms(cd.demote_for_ms) }));
              if (cd.publish) add(tr("tree.publish"), tr("tree.publish_text", { mode: cd.publish.mode, ms: this.ms(cd.publish.interval_ms), format: cd.publish.format }));
              if (cd.params && Object.keys(cd.params).length) add(tr("tree.params"), this.short(cd.params, 300));
            }
          } else if (s.kind === "tag") {
            var te = this.current(), v = te && te.values ? te.values[s.tag] : null, tc = this.tagConf(s.id, s.tag);
            if (v || tc) {
              add(tr("common.tag"), s.tag); add(tr("common.device"), s.id);
              if (tc) {
                add(tr("common.address"), tc.address); add(tr("tree.dtype"), tc.dtype); if (tc.array && tc.array.length) add(tr("ws.tag_array"), arrayText(tc.array)); add(tr("common.enabled"), this.yesNo(tc.enabled !== false && !this.groupEff(s.id, s.tag, false).off));
                if (this.groupEff(s.id, s.tag, false).off) add(tr("grp.off_detail"), this.groupEff(s.id, s.tag, false).off);
                if (tc.scan_ms) add(tr("tree.tag_scan"), this.ms(tc.scan_ms));
                var eff = this.tagRate(s.id, s.tag, tc);
                if (eff.ms) add(tr("grp.rate_effective"), this.ms(eff.ms) + " (" + this.rateSource(eff) + ")");
                if (tc.scale) add(tr("tree.scaling"), this.scaleSummary(tc.scale));
                if (tc.description) add(tr("tree.description"), tc.description);
              }
              if (v) {
                add(tr("common.value"), this.fmt(v.value));
                add(tr("common.quality"), v.quality, "q-" + v.quality); add(tr("common.source_time"), v.source_ts); add(tr("tree.age"), this.ago(v.source_ts));
              }
            }
          } else if (s.kind === "sys") {
            add(tr("common.tags"), this.sysN[""]);
          } else if (s.kind === "systag") {
            var t = this.sysTag;
            if (t) { add(tr("tree.path"), t.path); add(tr("tree.dtype"), t.dtype); add(tr("common.value"), this.fmt(t.value)); add(tr("common.quality"), t.quality, "q-" + t.quality); add(tr("common.source_time"), t.source_ts); }
          }
          return rows;
        },
        valueClass: function (p) {
          if (p.cls.indexOf("q-") === 0 || p.cls.indexOf("state-") === 0) return "badge " + p.cls;
          return p.cls === "ok" || p.cls === "bad" || p.cls === "warn" ? p.cls : "";
        },
        expandedAttr: function (r) { return r.expandable ? (r.open ? "true" : "false") : null; },
        devTreeHref: function (d) { return "#/tree/dev/" + encId(d.id); },
        missing: function () {
          var s = this.sel;
          if (!this.data) return false;
          if (s.kind === "channel") return !this.channelList().some(function (c) { return c.name === s.id; });
          if (s.kind === "device") return !this.deviceList().some(function (d) { return d.id === s.id; });
          if (s.kind === "tag") {
            var e = this.current();
            if (this.cfgTags[s.id] && this.cfgTags[s.id][s.tag]) return false;
            return !!e && e.loaded && !e.values[s.tag] && !e.error && this.cfg[s.id] !== undefined;
          }
          if (s.kind === "systag") return this.sysTag === null;
          return false;
        },
        hasDevice: function () { return this.sel.kind === "device" || this.sel.kind === "tag"; },
        // the engine does not serve the tag configuration: say what is missing instead of leaving gaps
        showMeta: function () { return this.sel.kind === "tag" && this.cfg[this.sel.id] === false; },
        deviceNote: function () {
          var s = this.sel, e = this.current();
          if (s.kind !== "device" || !e || !e.error || !this.cfgDevices[s.id]) return "";
          return this.cfgDevices[s.id].enabled === false ? tr("tree.disabled_note") : tr("tree.not_polled_note");
        },
        tableMeta: function () { return !!this.cfg[this.sel.id]; },
        // the tag table of the selected device: the configuration joined with the live values
        tagNames: function () {
          var s = this.sel, f = this.paneFilter.trim().toLowerCase(), names;
          if (s.kind !== "device" && s.kind !== "tag") return [];
          names = this.tagList(s.id);
          return f ? names.filter(function (n) { return n.toLowerCase().indexOf(f) !== -1; }) : names;
        },
        tagRows: function (part) {
          var self = this, s = this.sel, id = s.id;
          inView.pane = {};
          return part.map(function (n) {
            var c = self.tagConf(id, n) || {}, v = self.valueInView("pane", id, n);
            var rate = self.tagRate(id, n, c), scan = rate.ms || null, off = self.groupEff(id, n, false).off;
            return { name: n, href: self.tagHref(id, n), address: c.address || "", dtype: (c.dtype || "") + arraySuffix(c.array), on: c.enabled !== false && !off,
                     scan: scan ? self.ms(scan) : "—", scanSrc: self.rateSource(rate), scanFrom: rate.src === "group" ? tr("grp.src_group_short", { group: rate.group }) : "", scaling: c.scale ? self.scaleSummary(c.scale) : "—", description: c.description || "",
                     value: v ? self.fmt(v.value) : "—", quality: v ? v.quality : "", dim: c.enabled === false || !!off,
                     selected: self.markedCount() ? self.isMarked(n) : (s.kind === "tag" && s.tag === n), icon: "ico-q ico-q-" + (v ? v.quality : "none") };
          });
        },
        showEdit: function () { return this.hasDevice() && this.canEdit(); },
        deviceError: function () {
          var s = this.sel, e = this.current();
          if (!e || !e.error) return "";
          return s.kind === "device" && this.cfgDevices[s.id] ? "" : e.error;     // a configured device that is not polled is a note, not an error
        },
        channelDevices: function () {
          var s = this.sel;
          if (s.kind !== "channel") return [];
          var ch = this.channelList().filter(function (c) { return c.name === s.id; })[0];
          return ch ? ch.devices : [];
        },
        deviceLabel: function (d) { return this.deviceName(d, this.sel.id); },
        // the trend of the tag selected in the project tree ("" when no tag is selected)
        trTagHref: function () {
          var s = this.sel;
          if (s.kind === "tag" && s.id && s.tag) return this.trendHref(s.id, s.tag);
          var d = s.kind === "advanced" && s.derived ? this.drv.list.filter(function (x) { return x.id === s.derived; })[0] : null;
          return d ? "#/trends?tag=" + enc(d.path) : "";
        },
      }, mixin("browse", { parseArrayShape: parseArrayShape }), mixin("fieldcheck"), mixin("timing"), mixin("discover"), mixin("publish"), mixin("wizard"), mixin("derived", { shellFlash: shellFlash }), mixin("alarmsTree"));
    });

    // ------------------------------------------------------------ the dialog of a connection (connections.js)
    Alpine.data("connectionDialog", function () {
      return Object.assign({}, helpers, mixin("connectionDialog", { routed: routed, unrouted: unrouted, shellFlash: shellFlash }));
    });

    // ------------------------------------------------------------ alarms and events (alarms.js)
    Alpine.data("alarmsView", function () {
      return Object.assign({}, helpers, mixin("alarms", { routed: routed, unrouted: unrouted, shellFlash: shellFlash }));
    });

    // ------------------------------------------------------------ data logger (datalogger.js)
    Alpine.data("loggerView", function () {
      return Object.assign({}, helpers, mixin("logger", { routed: routed, unrouted: unrouted, shellFlash: shellFlash }));
    });

    // ------------------------------------------------------------ trends (trends.js)
    Alpine.data("trendsView", function () {
      return Object.assign({}, helpers, mixin("trends", { routed: routed, unrouted: unrouted, openLive: openLive, closeLive: closeLive, signingIn: signingIn, route: function () { return Alpine.store("app").route; },
                                                          language: function () { return strings().lang; } }));
    });

    // ------------------------------------------------------------ OPC UA server (opcuaserver.js)
    Alpine.data("opcuaView", function () {
      return Object.assign({}, helpers, mixin("opcua", { routed: routed, unrouted: unrouted, shellFlash: shellFlash }));
    });

    // ------------------------------------------------------------ north servers (northservers.js)
    Alpine.data("northView", function () {
      return Object.assign({}, helpers, mixin("north", { routed: routed, unrouted: unrouted }));
    });

    // ------------------------------------------------------------ config overview
    Alpine.data("configView", function () {
      return Object.assign({}, helpers, {
        summary: null, channels: [], rev: "",
        newChannel: "", errors: {}, general: [], loadError: "",
        init: function () { this.load(); },
        load: function () {
          var self = this;
          return Promise.all([call("GET", "/api/v1/project/status"), call("GET", "/api/v1/channels").catch(function () { return { channels: [] }; })]).then(function (r) {
            self.summary = r[0]; self.rev = r[0].revision; self.channels = r[1].channels;
          }).catch(function (e) { self.loadError = e.message; });
        },
        counts: function () { return (this.summary && this.summary.counts) || {}; },
        warnings: function () { return (this.summary && this.summary.warnings) || []; },
        diskErrors: function () { return ((this.summary && this.summary.errors) || []).slice(0, 20).map(function (e) { return (e.loc || []).join(".") + ": " + e.msg; }); },
        addChannel: function () {
          var self = this;
          this.errors = {}; this.general = [];
          call("POST", "/api/v1/channels", { body: { name: this.newChannel }, rev: this.rev }).then(function () {
            changed();
            location.hash = "#/channel/" + enc(self.newChannel);
          }).catch(function (e) { var s = splitErrors(e, ["name"]); self.errors = s.fields; self.general = s.general; });
        },
        exportConfig: function () {
          call("GET", "/api/v1/project").then(function (data) {
            var blob = new Blob([JSON.stringify(data, null, 1)], { type: "application/json" });
            var a = document.createElement("a");
            a.href = URL.createObjectURL(blob);
            a.download = "opentag-config-" + data.revision + ".json";
            document.body.appendChild(a);
            a.click();
            setTimeout(function () { URL.revokeObjectURL(a.href); a.remove(); }, 1000);
          }).catch(function (e) { shellFlash(tr("config.export_failed", { error: e.message }), "error"); });
        },
      });
    });

    // what is typed in a number field: a number, null when empty; anything else goes to the engine as it is, which says what is wrong
    function typedNumber(text) {
      var t = String(text === undefined || text === null ? "" : text).trim();
      return t === "" ? null : isFinite(Number(t)) ? Number(t) : t;
    }
    function savedNote(r) {
      if (!r.files || !r.files.length) return tr("saved.no_change");
      var note = tr("saved.files", { files: r.files.join(", ") });
      var target = String(r.target || "").split("#")[0];
      var mine = (r.warnings || []).filter(function (w) { return w.indexOf(target + ":") === 0; });
      if (r.comments_lost) note += " " + tr("saved.comments_lost", { files: r.comments_lost.join(", ") });
      return mine.length ? note + " " + tr("saved.warning", { warnings: mine.join(" ") }) : note;
    }

    // ------------------------------------------------------------ channel page
    Alpine.data("channelView", function () {
      return Object.assign({}, helpers, {
        name: "", channel: null, rev: "", form: { name: "", enabled: true, description: "" }, errors: {}, general: [], note: "",
        drivers: [], dev: { name: "", driver: "modbus_tcp", host: "", port: "502", params: "" }, devErrors: {}, devGeneral: [], loadError: "",
        init: function () { routed(this, this.load); this.load(); },
        destroy: function () { unrouted(this); },
        load: function () {
          var r = Alpine.store("app").route, self = this;
          if (r.name !== "channel") return;
          this.name = r.arg; this.loadError = ""; this.note = ""; this.errors = {}; this.general = [];
          return Promise.all([call("GET", "/api/v1/channels/" + enc(this.name)), call("GET", "/api/v1/project/status")]).then(function (res) {
            var c = res[0];
            self.channel = c; self.rev = c.revision; self.drivers = res[1].drivers;
            self.form = { name: c.name, enabled: c.enabled, description: c.description || "" };
          }).catch(function (e) { self.loadError = e.message; });
        },
        save: function () {
          var self = this;
          this.errors = {}; this.general = []; this.note = "";
          call("PATCH", "/api/v1/channels/" + enc(this.name), { body: { enabled: this.form.enabled, description: this.form.description.trim() || null }, rev: this.rev }).then(function (r) {
            self.rev = r.revision;
            return r;
          }).then(function (r) {
            changed();
            self.note = savedNote(r);
            self.load().then(function () { self.note = savedNote(r); });
          }).catch(function (e) { var s = splitErrors(e, ["name", "enabled", "description"]); self.errors = s.fields; self.general = s.general; });
        },
        remove: function () {
          var self = this, n = (this.channel && this.channel.devices.length) || 0;
          if (!window.confirm(tr("channel.confirm_delete", { name: this.name, n: n }))) return;
          call("DELETE", "/api/v1/channels/" + enc(this.name), { rev: this.rev }).then(function () { changed(); go("config"); })
            .catch(function (e) { shellFlash(splitErrors(e, []).general.join(" "), "error"); });
        },
        addDevice: function () {
          var self = this, errs = {};
          this.devErrors = {}; this.devGeneral = [];
          var params = parseJsonField(this.dev.params, "params", errs);
          if (params === undefined) { this.devErrors = errs; return; }
          var body = { name: this.dev.name, driver: this.dev.driver, host: this.dev.host.trim() };
          var port = typedNumber(this.dev.port);
          if (port !== null) body.port = port;
          if (params) body.params = params;
          call("POST", "/api/v1/channels/" + enc(this.name) + "/devices", { body: body, rev: this.rev }).then(function (r) {
            changed(); go("edit", r.target);
          }).catch(function (e) {
            var s = splitErrors(e, ["name", "driver", "host", "port", "params"]); self.devErrors = s.fields; self.devGeneral = s.general;
          });
        },
        devices: function () { return (this.channel && this.channel.devices) || []; },
        // its drivers and how many tags are configured below it (D-778)
        sizeText: function () {
          var c = this.channel;
          return c ? tr("channel.size", { drivers: (c.drivers || []).join(", ") || "—", tags: c.tags, on: c.tags_enabled }) : "";
        },
      });
    });

    // ------------------------------------------------------------ device editor
    var DEVICE_FIELDS = ["name", "channel", "driver", "host", "enabled", "description", "params", "publish"].concat(DEVICE_INTS);
    var TAG_FIELDS = ["name", "address", "dtype", "scan_ms", "enabled", "description", "scale"];

    function tagForm(t) {
      return { name: t.name || "", address: t.address || "", dtype: t.dtype || "float32",
               scan_ms: t.scan_ms === undefined || t.scan_ms === null ? "" : String(t.scan_ms),
               enabled: t.enabled !== false, description: t.description || "", scale: compact(t.scale) };
    }
    function tagBody(f, errs) {
      var body = { name: f.name.trim(), address: f.address.trim(), dtype: f.dtype, enabled: !!f.enabled };
      var scan = typedNumber(f.scan_ms);
      if (scan !== null) body.scan_ms = scan;
      if (f.description.trim()) body.description = f.description;
      var scale = parseJsonField(f.scale, "scale", errs);
      if (scale === undefined) return undefined;
      if (scale) body.scale = scale;
      return body;
    }

    // the JSON merge patch (RFC 7386) that turns `a` into `b`: changed keys, null for a removed key, objects merged
    function mergeDiff(a, b) {
      var out = {};
      Object.keys(a || {}).forEach(function (k) { if (!Object.prototype.hasOwnProperty.call(b || {}, k)) out[k] = null; });
      Object.keys(b || {}).forEach(function (k) {
        var x = a ? a[k] : undefined, y = b[k];
        if (JSON.stringify(x) === JSON.stringify(y)) return;
        if (x && y && typeof x === "object" && typeof y === "object" && !Array.isArray(x) && !Array.isArray(y)) out[k] = mergeDiff(x, y);
        else out[k] = y;
      });
      return out;
    }

    Alpine.data("editorView", function () {
      return Object.assign({}, helpers, {
        id: "", dev: null, rev: "", form: {}, errors: {}, general: [], note: "", loadError: "",
        drivers: [], channels: [], dtypes: DTYPES,
        tags: [], editing: "", tagEdit: {}, tagErrors: {}, tagGeneral: [], savedTag: "",
        newTag: tagForm({}), newTagErrors: {}, newTagGeneral: [],
        pub: { sub_device_id: "", topic: "", env: "", mode: "interval" },
        init: function () { routed(this, this.load); this.load(); },
        destroy: function () { unrouted(this); },
        load: function () {
          var r = Alpine.store("app").route, self = this;
          if (r.name !== "edit") return Promise.resolve();
          this.id = r.arg; this.loadError = "";
          return Promise.all([call("GET", "/api/v1/devices/" + encId(this.id)), call("GET", "/api/v1/project/status"),
                              call("GET", "/api/v1/channels")]).then(function (res) {
            self.apply(res[0]);
            self.drivers = res[1].drivers;
            self.channels = res[2].channels.map(function (c) { return c.name; });
          }).catch(function (e) { self.loadError = e.message; });
        },
        apply: function (data) {
          var d = data.device;
          this.dev = d; this.rev = data.revision;
          var f = {};
          ["name", "channel", "driver", "host"].forEach(function (k) { f[k] = d[k]; });
          DEVICE_INTS.forEach(function (k) { f[k] = d[k] === undefined ? "" : String(d[k]); });
          f.enabled = d.enabled !== false;
          f.params = pretty(d.params);
          f.description = d.description || "";
          this.form = f;
          this.tags = d.tags;
          // how the device is published: SubDeviceId, topic, env and mode are fields of the device (its `publish` block)
          var p = d.publish || {};
          this.pub = { sub_device_id: p.sub_device_id || "", topic: p.topic || "", env: p.env || "", mode: p.mode || "interval" };
        },
        reloadDevice: function () {
          var self = this;
          return call("GET", "/api/v1/devices/" + encId(this.id)).then(function (d) { self.apply(d); });
        },
        sourceText: function () { return this.dev && this.dev.source && Object.keys(this.dev.source).length ? tr("edit.source", { source: JSON.stringify(this.dev.source) }) : ""; },
        // PATCH, not PUT: a PUT replaces the whole device (its tags too, and a grant read back from the API is not the one stored)
        saveDevice: function () {
          var self = this, errs = {};
          this.errors = {}; this.general = []; this.note = "";
          var params = parseJsonField(this.form.params, "params", errs);
          if (params === undefined) { this.errors = errs; return; }
          var body = {};
          ["driver", "host"].forEach(function (k) { body[k] = String(self.form[k]).trim(); });
          DEVICE_INTS.forEach(function (k) { body[k] = typedNumber(self.form[k]); });
          body.enabled = !!this.form.enabled;
          body.description = this.form.description.trim() || null;
          var dp = mergeDiff(this.dev.params || {}, params || {});
          if (Object.keys(dp).length) body.params = dp;
          // how the device is published: SubDeviceId, topic, env and mode; the rest of the block (interval, heartbeat, deadband, format) stays
          var oldPub = this.dev.publish || {}, pub = Object.assign({}, oldPub);
          if (this.pub.sub_device_id.trim()) pub.sub_device_id = this.pub.sub_device_id.trim(); else delete pub.sub_device_id;
          if (this.pub.topic.trim()) pub.topic = this.pub.topic.trim(); else delete pub.topic;
          if (this.pub.env.trim()) pub.env = this.pub.env.trim(); else delete pub.env;
          pub.mode = this.pub.mode;
          var pd = mergeDiff(oldPub, pub);
          if (Object.keys(pd).length) body.publish = pd;
          call("PATCH", "/api/v1/devices/" + encId(this.id), { body: body, rev: this.rev }).then(function (r) {
            changed();
            return self.reloadDevice().then(function () { self.note = savedNote(r); });
          }).catch(function (e) { var s = splitErrors(e, DEVICE_FIELDS); self.errors = s.fields; self.general = s.general; });
        },
        removeDevice: function () {
          var self = this, channel = this.dev.channel;
          if (!window.confirm(tr("edit.confirm_delete_device", { id: this.id, n: this.tags.length }))) return;
          call("DELETE", "/api/v1/devices/" + encId(this.id), { rev: this.rev }).then(function () {
            changed(); location.hash = "#/channel/" + enc(channel);
          }).catch(function (e) { self.general = splitErrors(e, []).general; });
        },
        // tags
        isEditing: function (t) { return this.editing === t.name; },
        scanText: function (t) { return t.scan_ms === undefined || t.scan_ms === null ? "" : String(t.scan_ms); },
        enabledText: function (t) { return this.yesNo(t.enabled !== false); },
        scaleText: function (t) { return t.scale ? this.scaleSummary(t.scale) : ""; },
        rowClass: function (t) { return t.enabled === false ? "disabled" : ""; },
        startEdit: function (t) { this.editing = t.name; this.tagEdit = tagForm(t); this.tagErrors = {}; this.tagGeneral = []; },
        cancelEdit: function () { this.editing = ""; },
        tagErr: function (f) { return this.tagErrors[f] || ""; },
        saveTag: function () {
          var self = this, errs = {}, name = this.editing;
          this.tagErrors = {}; this.tagGeneral = [];
          var body = tagBody(this.tagEdit, errs);
          if (body === undefined) { this.tagErrors = errs; return; }
          // only what changed: a PUT would drop what this form does not show (the size of an array)
          var old = this.tags.filter(function (t) { return t.name === name; })[0] || {}, shown = { enabled: true };
          TAG_FIELDS.forEach(function (k) { if (old[k] !== undefined && old[k] !== null) shown[k] = old[k]; });
          call("PATCH", "/api/v1/devices/" + encId(this.id) + "/tags/" + enc(name), { body: mergeDiff(shown, body), rev: this.rev }).then(function (r) {
            self.editing = ""; self.savedTag = r.data.name; changed();
            return self.reloadDevice();
          }).catch(function (e) { var s = splitErrors(e, TAG_FIELDS); self.tagErrors = s.fields; self.tagGeneral = s.general; });
        },
        deleteTag: function (t) {
          var self = this;
          if (!window.confirm(tr("edit.confirm_delete_tag", { name: t.name }))) return;
          call("DELETE", "/api/v1/devices/" + encId(this.id) + "/tags/" + enc(t.name), { rev: this.rev }).then(function () {
            changed(); return self.reloadDevice();
          }).catch(function (e) { self.tagGeneral = splitErrors(e, []).general; });
        },
        newTagErr: function (f) { return this.newTagErrors[f] || ""; },
        addTag: function () {
          var self = this, errs = {};
          this.newTagErrors = {}; this.newTagGeneral = [];
          var body = tagBody(this.newTag, errs);
          if (body === undefined) { this.newTagErrors = errs; return; }
          call("POST", "/api/v1/devices/" + encId(this.id) + "/tags", { body: body, rev: this.rev }).then(function (r) {
            self.savedTag = r.data.name;
            self.newTag = tagForm({ dtype: self.newTag.dtype });
            changed();
            return self.reloadDevice();
          }).catch(function (e) { var s = splitErrors(e, TAG_FIELDS); self.newTagErrors = s.fields; self.newTagGeneral = s.general; });
        },
      });
    });

    // ---- the script editor (D-200): the page around the editor document. A scratch page: nothing is stored here. The script of a
    // stream is edited on the stream's own page.
    Alpine.data("scriptView", function () {
      return Object.assign({}, helpers, {
        ready: false, problems: [], source: SCRIPT_TEMPLATE, status: "", _onMessage: null,
        init: function () {
          var self = this;
          this._onMessage = function (ev) {
            var d = fromEditor(ev);
            if (!d) return;
            if (d.type === "ready") { self.ready = true; toEditor({ type: "open", source: self.source, dark: darkNow() }); }
            else if (d.type === "change") self.source = d.source;
            else if (d.type === "save") { self.source = d.source; self.status = tr("script.saved_note"); }
            else if (d.type === "problems") self.problems = d.list || [];
          };
          window.addEventListener("message", this._onMessage);
          setTimeout(function () { makeEditorFrame("script-host"); }, 0);
        },
        destroy: function () { if (this._onMessage) window.removeEventListener("message", this._onMessage); },
        format: function () { this.status = ""; toEditor({ type: "format" }); },
        reset: function () { this.status = ""; this.source = SCRIPT_TEMPLATE; toEditor({ type: "open", source: SCRIPT_TEMPLATE, dark: darkNow() }); },
        problemsTitle: function () { return this.problems.length ? tr("script.problems_n", { n: this.problems.length }) : tr("script.problems_none"); },
        problemText: function (p) { return tr("script.problem_line", { line: p.line, column: p.column, message: p.message }); }
      });
    });

    // ---- the Streams page (RFC 0006): the list, and one form per stream. The write permission is the admin role, as
    // `streams_writable` of /api/v1/whoami says.
    Alpine.data("streamsView", function () {
      return Object.assign({}, helpers, mixin("connections", { shellFlash: shellFlash, href: href, openConnection: openConnection }), {
        list: [], revision: "", loaded: false, error: "", listError: "", askDelete: "", busy: false,
        run: null, runById: {}, builtin: [], _stopPoll: null, _onVisible: null,
        init: function () {
          var self = this;
          this.load();
          // what the streams are doing, every few seconds while the page is open and visible; at once when it becomes visible again
          this.loadStatus(); this.cnLoad();
          // the lists too: a change made elsewhere (another admin, the files) shows without a reload of the page
          this._stopPoll = poll(function () { return Promise.all([self.loadStatus(), self.load(), self.cnLoad()]); }, 4000);
          this._onVisible = function () { if (!document.hidden) { self.loadStatus(); self.load(); self.cnLoad(); } };
          document.addEventListener("visibilitychange", this._onVisible);
        },
        destroy: function () {
          if (this._stopPoll) this._stopPoll();
          if (this._onVisible) document.removeEventListener("visibilitychange", this._onVisible);
        },
        // GET /api/v1/streams/_status (every role): the loaded configuration's streams and their numbers since the last reload
        loadStatus: function () {
          var self = this;
          call("GET", "/api/v1/streams/_status").then(function (r) {
            var by = {};
            (r.streams || []).forEach(function (s) { by[s.id] = s; });
            self.run = r; self.runById = by; self.builtin = r.builtin || [];
          }).catch(function () { self.run = null; self.runById = {}; self.builtin = []; });   // an engine without the route: no status column content
        },
        mayEdit: function () { return !!Alpine.store("app").streamsWritable; },
        // ---- the built-in outputs (RFC 0006 section 8): reported, read-only
        builtinName: function (b) { return tr(b.id === "_sparkplug" ? "streams.builtin_sparkplug" : "streams.builtin_default"); },
        builtinState: function (b) { return b.state === "running" ? tr("streams.run_running") : tr("streams.builtin_waiting"); },
        builtinClass: function (b) { return b.state === "running" ? "ok" : "muted"; },
        builtinCounters: function (b) { return tr("streams.builtin_counters", { messages: b.messages || 0, queued: b.queued || 0 }); },
        builtinShape: function (b) { return tr("streams.builtin_preset_" + b.preset); },
        builtinMix: function (b) {
          var p = b.presets || {};
          return b.id === "_default" && (p.iotgw_json || 0) > 0 ? tr("streams.builtin_mix", { subdevice: p.subdevice_json || 0, iotgw: p.iotgw_json || 0 }) : "";
        },
        // a copy as an ordinary stream: the script of the dialog is fetched when it is first opened, which stands while `copying` is set
        copying: "",
        customise: function (b) {
          var self = this;
          this.error = "";
          loadScript("streamcopy.js").then(function () { self.copying = b.id; }).catch(function () { self.error = tr("shell.not_loaded"); });
        },
        // ---- the status of one stream: its state, its counters and what its sink did not deliver
        runOf: function (s) { return this.runById[s.id] || null; },
        runState: function (s) { var r = this.runOf(s); return r ? tr("streams.run_" + r.state) : tr("streams.run_unknown"); },
        runClass: function (s) { var r = this.runOf(s); return !r ? "muted" : r.state === "running" ? "ok" : r.state === "error" ? "error" : "muted"; },
        runCounters: function (s) {
          var r = this.runOf(s);
          if (!r || r.state === "disabled" || r.state === "error") return "";
          return tr("streams.run_counters", { frames: r.frames || 0, messages: r.messages || 0, queued: r.queued || 0, skipped: r.skipped || 0, filtered: r.filtered || 0, errors: r.errors || 0, tags: r.selected_tags || 0 });
        },
        // what the sink did not send: only shown when there is something to say
        runDelivery: function (s) {
          var r = this.runOf(s);
          if (!r || r.state === "disabled" || r.state === "error") return "";
          var drop = (r.rate_limited || 0) + (r.refused || 0) + (r.paused_dropped || 0) + (r.ring_dropped || 0), dead = r.dead_letters || r.rejected || 0;
          if (!drop && !dead) return "";
          return tr("streams.run_delivery", { dropped: drop, dead: dead });
        },
        runPaused: function (s) { var r = this.runOf(s); return !!r && r.state === "paused"; },
        // pause, resume and test message: `node.operate`, and only for a stream the engine is running
        mayAct: function (s) { var r = this.runOf(s); return may("node.operate") && !!r && (r.state === "running" || r.state === "idle" || r.state === "paused"); },
        pauseText: function (s) { return tr(this.runPaused(s) ? "streams.resume" : "streams.pause"); },
        pauseToggle: function (s) {
          var self = this, op = this.runPaused(s) ? "resume" : "pause";
          this.busy = true; this.error = "";
          call("POST", "/api/v1/streams/" + enc(s.id) + "/" + op).then(function () {
            self.busy = false; shellFlash(tr(op === "pause" ? "streams.paused" : "streams.resumed", { id: s.id }), "ok"); self.loadStatus();
          }).catch(function (e) { self.busy = false; self.error = e.message || String(e); });
        },
        testPublish: function (s) {
          var self = this;
          this.busy = true; this.error = "";
          call("POST", "/api/v1/streams/" + enc(s.id) + "/test-publish", { body: {} }).then(function (r) {
            self.busy = false; shellFlash(tr("streams.test_sent", { id: s.id, topic: r.topic || "" }), "ok"); self.loadStatus();
          }).catch(function (e) { self.busy = false; self.error = e.message || String(e); });
        },
        runReason: function (s) { var r = this.runOf(s); return r && r.reason ? r.reason : ""; },
        runLastError: function (s) {
          var r = this.runOf(s), e = r && r.last_error;
          return e && e.message ? tr("streams.run_last_error", { at: e.at || "", message: e.message }) : "";
        },
        nodeLine: function () {
          var r = this.run;
          if (!r || r.running !== false) return "";
          return r.reason ? tr("streams.run_node_off_reason", { reason: r.reason }) : tr("streams.run_node_off");
        },
        // `error` is of what somebody did, and stays until the next thing they do; `listError` goes with the next answer
        load: function () {
          var self = this;
          call("GET", "/api/v1/streams").then(function (r) { self.list = r.streams || []; self.revision = r.revision || ""; self.loaded = true; self.listError = ""; })
            .catch(function (e) { self.loaded = true; self.listError = e.status === 404 ? tr("streams.not_available") : e.message; });
        },
        rows: function () { return this.list.slice().sort(function (x, y) { return x.id < y.id ? -1 : 1; }); },
        none: function () { return this.loaded && !this.listError && !this.list.length; },
        errorText: function () { return this.error || this.listError; },
        title: function (s) { return s.name || s.id; },
        stateText: function (s) { return tr(s.enabled === false ? "streams.state_disabled" : "streams.state_enabled"); },
        triggerText: function (s) { return triggerSummary(s.trigger); },
        shapeText: function (s) { return shapeSummary(s.shape); },
        sinkText: function (s) { return sinkSummary(s.sink); },
        editHref: function (s) { return href("stream", s.id); },
        toggleText: function (s) { return tr(s.enabled === false ? "streams.enable" : "streams.disable"); },
        toggle: function (s) {
          var self = this, body = JSON.parse(JSON.stringify(s));
          body.enabled = s.enabled === false;
          this.busy = true; this.error = "";
          call("PUT", "/api/v1/streams/" + enc(s.id), { body: body, rev: this.revision }).then(function (r) { self.busy = false; changed(); warnOfStream(r, s.id); self.load(); })
            .catch(function (e) { self.busy = false; self.error = e.status === 412 || e.status === 428 ? tr("streams.stale") : streamErrors(e).general.join(" "); if (e.status === 412 || e.status === 428) self.load(); });
        },
        ask: function (s) { this.askDelete = s.id; },
        cancelAsk: function () { this.askDelete = ""; },
        askText: function () { return tr("streams.confirm_delete", { id: this.askDelete }); },
        remove: function () {
          var self = this, id = this.askDelete;
          this.busy = true; this.error = "";
          call("DELETE", "/api/v1/streams/" + enc(id), { rev: this.revision }).then(function () {
            self.busy = false; self.askDelete = ""; changed(); shellFlash(tr("streams.deleted", { id: id }), "ok"); self.load();
          }).catch(function (e) {
            self.busy = false; self.askDelete = "";
            self.error = e.status === 412 || e.status === 428 ? tr("streams.stale") : streamErrors(e).general.join(" ");
            if (e.status === 412 || e.status === 428) self.load();
          });
        }
      });
    });

    Alpine.data("streamEditView", function () {
      return Object.assign({}, helpers, {
        isNew: false, id: "", form: blankStream(), keep: {}, connections: null, revision: "", asItWas: "", loaded: false, loadError: "",
        tab: "template", origKind: "", errors: {}, general: [], busy: false, problems: [], frameReady: false, _onMessage: null,
        pv: { busy: false, data: null, note: "", off: false, frameText: "" }, _pvTimer: 0, _pvToken: 0, tagPaths: [], tagTypes: {}, tagNote: "", otherFields: null,
        init: function () {
          var self = this;
          this._onMessage = function (ev) {
            var d = fromEditor(ev);
            if (!d) return;
            if (d.type === "ready") { self.frameReady = true; toEditor({ type: "open", source: self.form.source, dark: darkNow() }); }
            else if (d.type === "change" || d.type === "save") self.form.source = d.source;
            else if (d.type === "problems") self.problems = d.list || [];
          };
          // new stream and edit stream share one page element, so a move between them (back, forward, a link) comes here
          this._onHash = function () { var n = Alpine.store("app").route.name; if (n === "stream" || n === "streamnew") self.load(); };
          window.addEventListener("message", this._onMessage);
          window.addEventListener("hashchange", this._onHash);
          // the live preview follows the form (debounced); the form is replaced on a load, so this sees that too
          this.$watch("form", function () { self.schedulePreview(); });
          this.$watch("pv.frameText", function () { self.schedulePreview(); });
          this.loadConnections();
          this.load();
        },
        loadConnections: function () {
          var self = this;
          return call("GET", "/api/v1/connections").then(function (c) { self.connections = c.connections || []; }).catch(function () { self.connections = null; });
        },
        load: function () {
          var self = this, r = Alpine.store("app").route;
          this.isNew = r.name === "streamnew";
          this.id = this.isNew ? "" : r.arg;
          this.loaded = false; this.loadError = ""; this.errors = {}; this.general = []; this.problems = []; this.keep = {};
          this._pvToken += 1; this.pv.data = null; this.pv.note = ""; this.pv.busy = false;    // not the preview of the last stream
          this.form = blankStream(); this.tab = "fields"; this.origKind = ""; this.tagPaths = []; this.tagTypes = {}; this.tagNote = ""; this.otherFields = null;
          call("GET", "/api/v1/streams").then(function (res) {
            self.revision = res.revision || "";
            if (!self.isNew) {
              var found = (res.streams || []).filter(function (s) { return s.id === self.id; })[0];
              if (!found) { self.loadError = tr("streams.not_found", { id: self.id }); self.loaded = true; return; }
              self.form = streamToForm(found); self.asItWas = JSON.stringify(found);
              if (found.trigger && found.trigger.kind === "any_of") self.keep.trigger = found.trigger;
              if (found.shape && (found.shape.kind === "preset" || found.shape.file)) self.keep.shape = found.shape;
              self.tab = found.shape && (found.shape.kind === "jq" || found.shape.kind === "fields") ? found.shape.kind : found.shape && found.shape.kind === "script" && !found.shape.file ? "script" : "template";
              // the tab the stream was opened with; empty for a template
              self.origKind = self.tab === "template" ? "" : self.tab;
            }
            self.loaded = true;
            if (self.tab === "fields") self.loadTags();
            if (self.tab === "script") {
              if (self.frameReady) toEditor({ type: "open", source: self.form.source, dark: darkNow() });
              self.showFrame();
            }
          }).catch(function (e) { self.loaded = true; self.loadError = e.status === 404 ? tr("streams.not_available") : e.message; });
        },
        destroy: function () {
          if (this._onMessage) window.removeEventListener("message", this._onMessage);
          if (this._onHash) window.removeEventListener("hashchange", this._onHash);
          clearTimeout(this._pvTimer);
        },
        // ---- the live preview: POST /api/v1/streams/_preview {stream}, always 200 with the findings in the body
        schedulePreview: function () {
          var self = this;
          clearTimeout(this._pvTimer);
          if (!this.loaded || this.loadError || this.pv.off) return;
          this._pvTimer = setTimeout(function () { self.runPreview(); }, 700);
        },
        runPreview: function () {
          var self = this, errs = {}, body = formToStream(this.form, this.keep, errs), my = ++this._pvToken;
          if (!body) { this.pv.data = null; this.pv.busy = false; this.pv.note = tr("streams.preview_incomplete"); toEditor({ type: "markers", list: [] }); return; }
          var req = { stream: body }, ft = String(this.pv.frameText || "").trim();
          if (ft) {
            // a frame of your own to shape instead of the live values: a JSON object with a samples array
            var fr = null;
            try { fr = JSON.parse(ft); } catch (e) { fr = null; }
            if (!fr || typeof fr !== "object" || !Array.isArray(fr.samples)) { this.pv.data = null; this.pv.busy = false; this.pv.note = tr("streams.preview_bad_frame"); return; }
            req.frame = fr;
          }
          this.pv.busy = true; this.pv.note = "";
          call("POST", "/api/v1/streams/_preview", { body: req }).then(function (r) {
            if (my !== self._pvToken) return;
            self.pv.busy = false; self.pv.data = r;
            if (!ft) self.takeTags(r);
            // errors of the shape stage with a position are marked in the editor; the rest are listed
            toEditor({ type: "markers", list: self.pvShapeMarks() });
          }).catch(function (e) {
            if (my !== self._pvToken) return;
            self.pv.busy = false; self.pv.data = null;
            if (e.status === 404 || e.status === 405) { self.pv.off = true; self.pv.note = tr("streams.preview_unavailable"); }
            else if (e.status === 403) self.pv.note = tr("streams.preview_forbidden");
            else self.pv.note = e.message;
          });
        },
        pvHas: function () { return !!this.pv.data; },
        pvNote: function () { return this.pv.busy && !this.pv.data ? tr("streams.preview_busy") : this.pv.note; },
        pvIsNotice: function (x) { return /not available in this build/i.test(x.message || ""); },
        pvNotices: function () { var self = this; return ((this.pv.data && this.pv.data.errors) || []).filter(function (x) { return self.pvIsNotice(x); }).map(function (x) { return x.message; }); },
        pvErrors: function () {
          var self = this;
          return ((this.pv.data && this.pv.data.errors) || []).filter(function (x) { return !self.pvIsNotice(x); }).map(function (x) {
            var at = x.line ? tr("streams.preview_at", { line: x.line, col: x.col || 1 }) + " " : "";
            // `streams[0] (id).shape.fields[1].tag: ...` is the second line of the table on this page
            var msg = String(x.message).replace(/^streams\[\d+\] \([^)]*\)\./, "").replace(/^shape\.fields\[(\d+)\]\.\w+: /, function (_, n) { return tr("streams.field_n", { n: Number(n) + 1 }) + ": "; });
            return tr("streams.stage_" + x.stage) + ": " + at + msg + (x.where ? " (" + x.where + ")" : "");
          });
        },
        pvShapeMarks: function () {
          return ((this.pv.data && this.pv.data.errors) || []).filter(function (x) { return x.stage === "shape" && x.line; })
            .map(function (x) { return { line: x.line, column: x.col || 1, message: x.message }; });
        },
        pvMatched: function () {
          var s = this.pv.data && this.pv.data.select;
          return s ? tr("streams.preview_matched", { n: s.matched, events: (s.events || []).length }) : "";
        },
        pvPaths: function () { var s = this.pv.data && this.pv.data.select; return s && s.paths ? s.paths : []; },
        pvTruncated: function () { var s = this.pv.data && this.pv.data.select; return !!(s && s.truncated); },
        pvFrameSource: function () { var d = this.pv.data; return d && d.frame_source ? tr("streams.preview_source_" + d.frame_source) : ""; },
        pvFrame: function () { var d = this.pv.data; return d && d.frame ? JSON.stringify(d.frame, null, 2) : ""; },
        pvMessages: function () {
          var d = this.pv.data;
          return ((d && d.messages) || []).map(function (m, i) {
            var p = m.payload;
            return { id: i, topic: m.topic, key: m.key ? tr("streams.preview_key", { key: m.key }) : "", type: m.content_type, size: tr("streams.preview_bytes", { n: m.bytes }),
              payload: typeof p === "string" ? p : JSON.stringify(p, null, 2),
              note: (m.payload_encoding === "lossy" ? tr("streams.preview_lossy") + " " : "") + (m.truncated ? tr("streams.preview_truncated") : "") };
          });
        },
        // a database sink: the statement, and what it is given for each message as one line of a table
        pvStatement: function () { var d = this.pv.data; return (d && d.statement) || ""; },
        pvRows: function () { var d = this.pv.data; return ((d && d.messages) || []).filter(function (m) { return Array.isArray(m.row); }).map(function (m) { return m.row; }); },
        pvColumns: function () {
          var rows = this.pvRows(), key = this.isTable() ? this.form.key_column.trim() : "";
          return rows.length ? rows[0].map(function (c) { return c.name === "_uid" && key ? key : c.name; }) : [];
        },
        pvCell: function (c) { return c.value === null ? "NULL" : c.value; },
        pvCellClass: function (c) { return c.value === null ? "muted" : ""; },
        // the messages themselves: not beside the rows they became, only when one did not become a row
        pvShowMessages: function () { return this.pvRows().length === 0 || this.pvRows().length < this.pvMessages().length; },
        pvSkipped: function () { var d = this.pv.data; return d && d.skipped ? tr("streams.preview_skipped") : ""; },
        pvWarnings: function () { var d = this.pv.data; return (d && d.warnings) || []; },
        mayEdit: function () { return !!Alpine.store("app").streamsWritable; },
        // tags, or whole channels, devices and groups, as lines of the selection
        pickFor: function (key) {
          var f = this.form;
          pickTags({ title: tr(key === "include" ? "pick.open" : "streams.pick_not"), multi: true, branches: true, done: function (l) { f[key] = addPatterns(f[key], l); } });
        },
        err: function (k) { return this.errors[k] || ""; },
        has: function (l) { return l.length > 0; },
        heading: function () { return this.isNew ? tr("streams.new_title") : tr("streams.edit_title", { id: this.id }); },
        showFrame: function () { setTimeout(function () { makeEditorFrame("stream-script-host"); }, 0); },
        // templates, jq and JavaScript all run
        tabDisabled: function () { return false; },
        tabTitle: function () { return ""; },
        // the sink: its type decides the fields, and the connections offered are those of that type
        isSink: function (t) { return this.form.stype === t; },
        // the Fields tab
        // a column has a type: the one its tag's value has now, or a number
        columnTypes: function () {
          var self = this;
          if (!this.isTable()) return;
          this.form.fields.forEach(function (r) { if (r.source === "value" && !r.type) r.type = self.valueType(self.isSnapshot() ? [r.tag] : self.tagPaths); });
        },
        valueType: function (paths) {
          var self = this, seen = {};
          paths.forEach(function (p) { if (self.tagTypes[p]) seen[self.tagTypes[p]] = true; });
          var l = Object.keys(seen);
          return l.length === 1 ? l[0] : "number";
        },
        isTable: function () { return this.isSink("sql") && this.isTab("fields") && this.form.smode === "table"; },
        isStatement: function () { return this.isSink("sql") && !this.isTable(); },
        isSnapshot: function () { return this.form.rows === "snapshot"; },
        fieldRowsChanged: function () {
          // the two kinds of row have different fields: each keeps its own while the page is open
          var other = this.otherFields || firstFields(this.form.rows);
          this.otherFields = this.form.fields; this.form.fields = other;
          this.columnTypes();
          if (this.isSnapshot()) this.loadTags();
        },
        addField: function () { this.form.fields.push(newField("", this.isSnapshot() ? "value" : "fixed")); this.columnTypes(); },
        removeField: function (i) { this.form.fields.splice(i, 1); this.clearFieldErrors(); },
        moveField: function (i, by) {
          var l = this.form.fields, j = i + by;
          if (j < 0 || j >= l.length) return;
          l.splice(j, 0, l.splice(i, 1)[0]); this.clearFieldErrors();
        },
        // an error belongs to a line, and the lines moved
        clearFieldErrors: function () { var e = {}, k; for (k in this.errors) if (k.indexOf("shape.fields") !== 0) e[k] = this.errors[k]; this.errors = e; },
        fieldErr: function (i) { return this.err("shape.fields." + i); },
        fieldTakesTag: function (r) { return this.isSnapshot() && ROW_SOURCES.indexOf(r.source) === -1; },
        fieldTypeOk: function (r, type) { return fieldTypes(r.source).indexOf(type) !== -1 && !(type === "" && this.isTable()); },
        fieldSourceChanged: function (r) { if (!this.fieldTypeOk(r, r.type)) r.type = fieldTypes(r.source)[0]; this.columnTypes(); },
        fieldIsNumber: function (r) { return r.source === "value" && r.type === "number"; },
        fieldUnits: function () { return FIELD_UNITS.reduce(function (a, g) { return a.concat(g); }, []); },
        fieldUnitsTo: function (r) { return FIELD_UNITS.filter(function (g) { return g.indexOf(r.from) !== -1; })[0] || []; },
        fieldFromChanged: function (r) { if (this.fieldUnitsTo(r).indexOf(r.to) === -1) r.to = ""; },
        fieldHeader: function () { return this.isTab("fields") && this.form.ftype === "csv" ? this.form.fields.map(function (r) { return r.name; }).join(",") : ""; },
        // the tags the patterns above select, for the tag boxes and the button that adds them all
        loadTags: function () {
          var self = this, f = this.form, sel = { include: lines(f.include), exclude: lines(f.exclude), system: !!f.system };
          this.tagNote = "";
          if (!sel.include.length) { this.tagPaths = []; return Promise.resolve(); }
          var probe = { id: "tags", select: sel, trigger: { kind: "interval", every_ms: 1000 }, shape: { kind: "template", template: "x" }, sink: { type: "mqtt", connection: "x", topic: "x" } };
          return call("POST", "/api/v1/streams/_preview", { body: { stream: probe } }).then(function (r) {
            self.takeTags(r);
            if (r.select && r.select.truncated) self.tagNote = tr("streams.preview_paths_truncated");
          }).catch(function (e) { self.tagPaths = []; self.tagNote = e.message; });
        },
        // what a preview says of the tags: which are selected, and what kind of value they have now
        takeTags: function (r) {
          var self = this;
          this.tagPaths = (r.select && r.select.paths) || [];
          ((r.frame && r.frame.samples) || []).forEach(function (s) {
            var k = { number: "number", boolean: "boolean", string: "text" }[typeof s.value];
            if (k) self.tagTypes[s.path] = k;
          });
        },
        addTagFields: function () {
          var self = this;
          this.loadTags().then(function () {
            var f = self.form, have = f.fields.map(function (r) { return r.tag; }), taken = f.fields.map(function (r) { return r.name; }), added = 0;
            self.tagPaths.forEach(function (p) {
              if (have.indexOf(p) !== -1 || f.fields.length >= 200) return;
              var r = newField(columnName(p, taken), "value");
              r.tag = p; taken.push(r.name); f.fields.push(r); added += 1;
            });
            self.columnTypes();
            if (!self.tagNote || !added) self.tagNote = added ? tr("streams.tags_added", { n: added }) : tr(lines(f.include).length ? "streams.tags_none" : "streams.tags_no_select");
          });
        },
        pickSink: function (t) { this.form.stype = t; if (this.form.connection && this.connectionList().indexOf(this.form.connection) === -1) this.form.connection = ""; this.columnTypes(); },
        connectionTypes: function () { var t = this.form.stype; return t === "sql" ? ["postgres", "mysql", "sqlserver"] : [t]; },
        connectionList: function () { var types = this.connectionTypes(); return (this.connections || []).filter(function (c) { return types.indexOf(c.type) !== -1; }).map(function (c) { return c.name; }); },
        // the dialog opens over this page, so nothing that was typed here is lost, and the connection it made is chosen, unless the
        // person closed the dialog before it was made: then another stream may be here, or another choice
        newConnection: function () {
          var self = this;
          openConnection({ types: this.connectionTypes(), done: function (saved) {
            // the page stays up to date when the connection is all that changed since it was loaded
            if (self.revision === saved.over) self.revision = saved.revision;
            self.loadConnections().then(function () { self.$nextTick(function () { if (saved.open) self.form.connection = saved.name; }); });
          } });
        },
        targetLabel: function () { var t = this.form.stype; return tr(t === "mqtt" || t === "kafka" ? "streams.topic" : t === "nats" ? "streams.subject" : "streams.path"); },
        pickTab: function (name) {
          if (this.keep.shape || this.tabDisabled(name)) return;
          this.tab = name; this.form.skind = name;
          if (name === "fields") this.loadTags();
          if (name === "script") this.showFrame();
        },
        tabClass: function (name) { return this.tab === name ? "tab on" : "tab"; },
        tabSelected: function (name) { return this.tab === name ? "true" : "false"; },
        isTab: function (name) { return this.tab === name && !this.keep.shape; },
        trig: function (kind) { return this.form.tkind === kind && !this.keep.trigger; },
        keptTrigger: function () { return !!this.keep.trigger; },
        keptShape: function () { return !!this.keep.shape; },
        keptTriggerText: function () { return tr("streams.kept_trigger", { text: triggerSummary(this.keep.trigger) }); },
        keptShapeText: function () { return tr("streams.kept_shape", { text: shapeSummary(this.keep.shape) }); },
        deadbandOn: function () { return this.form.db_kind !== "none"; },
        windowFlush: function () { return this.form.flush === "window"; },
        countFlush: function () { return this.form.flush === "count"; },
        hasConnections: function () { return this.connections !== null; },
        noConnections: function () { return this.connections !== null && !this.connectionList().length; },
        problemsTitle: function () { return this.problems.length ? tr("script.problems_n", { n: this.problems.length }) : tr("script.problems_none"); },
        problemText: function (p) { return tr("script.problem_line", { line: p.line, column: p.column, message: p.message }); },
        save: function () {
          var self = this, errs = {};
          if (!this.mayEdit() || this.busy) return;
          this.general = []; this.errors = {};
          var body = formToStream(this.form, this.keep, errs);
          if (!body) { this.errors = errs; this.general = [tr("streams.fix_fields")]; return; }
          this.busy = true;
          var send = function () {
            return self.isNew ? call("POST", "/api/v1/streams", { body: body, rev: self.revision })
                              : call("PUT", "/api/v1/streams/" + enc(self.id), { body: body, rev: self.revision });
          };
          send().catch(function (e) {
            if (e.status !== 412) throw e;
            // The revision is that of all the files. Only a change of this stream is one that a save would undo (D-748).
            return call("GET", "/api/v1/streams").then(function (r) {
              var now = (r.streams || []).filter(function (s) { return s.id === self.id; })[0];
              if (!self.isNew && JSON.stringify(now) !== self.asItWas) throw e;
              self.revision = r.revision;
              return send();
            });
          }).then(function (r) {
            self.busy = false; changed();
            if (!warnOfStream(r, body.id)) shellFlash(tr(self.isNew ? "streams.created" : "streams.saved", { id: body.id }), "ok");
            go("streams");
          }).catch(function (e) {
            self.busy = false;
            if (e.status === 412 || e.status === 428) { self.general = [tr("streams.stale")]; return; }
            if (e.status === 403) { self.general = [tr("streams.forbidden")]; return; }
            var sp = streamErrors(e);
            self.errors = sp.fields; self.general = sp.general.length || Object.keys(sp.fields).length ? sp.general : [e.message];
          });
        }
      });
    });

    Alpine.data("checkView", function () {
      return Object.assign({}, helpers, {
        site: "", report: null, error: "", advice: false,
        init: function () { var self = this; this.load(); loadScript("check.js").then(function () { self.advice = true; }, function () {}); },
        load: function () {
          var self = this;
          this.error = "";
          call("GET", "/api/v1/project/validate" + (this.site.trim() ? "?site=" + enc(this.site.trim()) : "")).then(function (r) { self.report = r; })
            .catch(function (e) { self.error = e.message; });
        },
        rows: function () { return channelsAndDevices(this.report && this.report.channels); },
        ok: function () { return !!this.report && this.report.error === undefined; },
        failed: function () { return !!this.report && this.report.error !== undefined; },
        totals: function () { return (this.report && this.report.totals) || {}; },
        channelNote: function (ch) {    // " (disabled) · total 3 req, 120 ms, 40%" after the channel name
          var parts = [];
          if (!ch.enabled) parts.push(tr("check.channel_disabled"));
          if (ch.devices.length > 1) parts.push(tr("check.channel_total", { req: ch.wire_requests, ms: Math.round(ch.est_cycle_ms), pct: Math.round(ch.load * 100) }));
          return parts.length ? " " + parts.join(" ") : "";
        },
        rates: function (d) { var self = this; return (d.rates_ms || []).map(function (r) { return self.rateText(r); }).join(","); },
      });
    });
    // what the page advises, a part of it: its script is loaded when the page is opened
    Alpine.data("checkAdvice", function () { return mixin("check"); });

    // ------------------------------------------------------------ import wizard (upload -> review -> apply, #33)
    Alpine.data("importView", function () {
      return Object.assign({}, helpers, {
        file: null, fileName: "", report: null, result: null, errors: [], busy: false, step: 1,
        stubsOk: false, reloadAfter: true, discarded: false, prefer: "yours",
        // a staged import survives leaving the page: its id is kept in this tab and reopened here
        init: function () {
          var self = this, id = readStaged();
          if (!id) return;
          call("GET", "/api/v1/project/import/" + enc(id)).then(function (r) {
            self.report = r; self.fileName = r.import_summary ? r.import_summary.source.file : "";
            self.step = 2; self.stubsOk = !self.stubs().length;
          }).catch(function () { writeStaged(""); });
        },
        pick: function (ev) {
          this.file = ev.target.files[0] || null; this.fileName = this.file ? this.file.name : "";
          this.errors = []; this.discarded = false;
        },
        upload: function () {
          var self = this;
          if (!this.file) { this.errors = [tr("import.choose_file")]; return; }
          this.busy = true; this.errors = []; this.discarded = false;
          call("POST", "/api/v1/project/import?stage=true&prefer=" + enc(this.prefer) + "&filename=" + enc(this.fileName), { raw: this.file }).then(function (r) {
            self.report = r; self.result = null; self.step = 2; self.stubsOk = !self.stubs().length;
            writeStaged(r.import_id);
          }).catch(function (e) { self.errors = splitErrors(e, []).general; }).then(function () { self.busy = false; });
        },
        apply: function () {
          var self = this;
          if (!this.canApply()) return;
          this.busy = true; this.errors = [];
          var url = "/api/v1/project/import/" + enc(this.report.import_id) + "/apply" + (this.reloadAfter ? "?apply=true" : "");
          call("POST", url, { rev: this.report.revision }).then(function (r) {
            self.result = r; self.step = 3; writeStaged(""); changed();
          }).catch(function (e) {
            if (e.status === 412) self.errors = [tr("import.err_changed")];
            else if (e.status === 404) self.errors = [tr("import.err_expired")];
            else self.errors = splitErrors(e, []).general;
          }).then(function () { self.busy = false; });
        },
        discard: function () {
          var self = this, id = this.report && this.report.import_id;
          this.busy = true;
          call("DELETE", "/api/v1/project/import/" + enc(id)).catch(function () { /* expired already */ }).then(function () {
            self.reset(); self.discarded = true; self.busy = false;
          });
        },
        again: function () { this.reset(); },
        reset: function () {
          writeStaged("");
          this.report = null; this.result = null; this.errors = []; this.step = 1; this.stubsOk = false;
          this.file = null; this.fileName = "";
          var input = document.querySelector("#import-form input[type=file]");
          if (input) input.value = "";
        },
        stepClass: function (n) { return this.step > n ? "done" : ""; },
        kindText: function () { return tr(this.isMerge() ? "import.kind_merge" : (this.report && this.report.kind === "kepserver" ? "import.kind_kepserver" : "import.kind_export")); },
        // the import is a three-way merge (D-412): the report has a `merge` section
        isMerge: function () { return !!(this.report && this.report.format === "project_v2" && this.report.merge); },
        merge: function () { return (this.report && this.report.merge) || {}; },
        mergeSummary: function () { return this.merge().summary || {}; },
        devCount: function (key) { var v = this.mergeSummary()[key]; return v ? v.length : 0; },
        tagsText: function (key) { return tr("import.merge_tags_n", { n: this.mergeSummary()[key] || 0 }); },
        baseText: function () {
          var m = this.merge(), prefer = tr(m.prefer === "import" ? "import.prefer_import_short" : "import.prefer_yours_short");
          if (m.base === "recorded") return tr("import.base_recorded", { time: m.base_imported_at ? String(m.base_imported_at).slice(0, 19).replace("T", " ") : "", prefer: prefer });
          return tr(m.base === "unreadable" ? "import.base_unreadable" : "import.base_missing", { prefer: prefer });
        },
        conflicts: function () { return this.merge().conflicts || []; },
        conflictTotal: function () { return this.merge().conflicts_total || 0; },
        moreConflicts: function () { return Math.max(0, this.conflictTotal() - this.conflicts().length); },
        conflictClass: function () { return this.conflictTotal() ? "value small warn" : "value small ok"; },
        conflictKinds: function () {
          var k = this.merge().conflicts_by_kind || {};
          return tr("import.conflict_kinds", { field: k.field || 0, dropped: k.removed_by_import || 0, removed: k.removed_by_you || 0 });
        },
        conflictKind: function (c) { return tr("import.conflict_" + c.kind); },
        conflictResult: function (c) { return tr(c.kept === "import" ? "import.result_import" : "import.result_yours"); },
        shortValue: function (v) { return v === null || v === undefined ? tr("import.value_none") : this.short(v, 80); },
        renames: function () { return this.merge().renames || []; },
        mergeErrors: function () { return this.merge().errors || []; },
        mergeNotes: function () { return this.merge().notes || []; },
        excludedCount: function () { return this.merge().excluded || 0; },
        excludedChange: function () { var s = this.mergeSummary(); return tr("import.excluded_change", { added: (s.excluded_added || []).length, removed: (s.excluded_removed || []).length }); },
        expiresText: function () { var t = this.report && this.report.expires_at; return t ? new Date(t).toLocaleTimeString() : ""; },
        // importer summary (KEPServerEX)
        summary: function () { return (this.report && this.report.import_summary) || null; },
        countText: function (part) { var s = this.summary()[part]; return tr("import.devices_tags", { devices: s.devices, tags: s.tags }); },
        saText: function () { var s = this.summary().same_address; return s.alias_groups + " / " + s.suspect_groups; },
        driverRows: function () {
          var by = this.summary().included.by_driver || {};
          return Object.keys(by).sort().map(function (k) { return { name: k, devices: by[k].devices, tags: by[k].tags }; });
        },
        excludedRows: function () { return (this.report && this.report.excluded_devices) || []; },
        sameAddress: function () { return (this.report && this.report.same_address) || []; },
        kindOf: function (r) { return r.classification + (r.included ? "" : tr("import.not_imported_suffix")); },
        // changes to the configuration
        dj: function () { return (this.report && this.report.devices_json) || null; },
        sum: function (part, key) { var d = this.dj(); return d ? d.summary[part][key] : 0; },
        changeCounts: function (part) { return "+" + this.sum(part, "added") + " −" + this.sum(part, "removed") + " ~" + this.sum(part, "changed"); },
        files: function () { var r = this.result || this.report; return (r && r.files) || []; },
        filesText: function () { var f = this.files(); return f.length ? f.join(", ") : tr("import.no_change"); },
        fieldChanges: function (d) { var self = this; return d.fields.map(function (c) { return c.path + ": " + self.short(c.old, 60) + " → " + self.short(c.new, 60); }); },
        tagChanges: function (d) {
          var self = this;
          return d.tags_changed.slice(0, 20).map(function (t) {
            return t.name + ": " + t.changes.map(function (c) { return c.path + " " + self.short(c.old, 30) + " → " + self.short(c.new, 30); }).join("; ");
          });
        },
        firstNames: function (list) { return list.slice(0, 20).join(", ") + (list.length > 20 ? " … (+" + (list.length - 20) + ")" : ""); },
        stubs: function () { return (this.report && this.report.devices_map && this.report.devices_map.stubs_added) || []; },
        textDiffs: function () { var t = (this.report && this.report.text) || {}; return Object.keys(t).map(function (k) { return { name: k, d: t[k] }; }); },
        textState: function (x) { return tr(x.d.unchanged ? "import.file_unchanged" : (x.d.created ? "import.file_new" : "import.file_changed")); },
        problems: function () { return (this.report && this.report.problems) || []; },
        // credentials are never copied: the importer names the environment variables to set (D-010)
        envNotes: function () { return this.problems().filter(function (p) { return /set [A-Z0-9_]+( and [A-Z0-9_]+)? in the environment/.test(p); }); },
        warnings: function () { var r = this.result || this.report; return (r && r.warnings) || []; },
        // apply
        canApply: function () { return !!this.report && this.step === 2 && !this.busy && this.canImport() && !!this.files().length && this.stubsOk && !this.mergeErrors().length; },
        applyHint: function () {
          if (this.mergeErrors().length) return tr("import.hint_errors");
          if (!this.files().length) return tr("import.hint_nothing");
          if (!this.stubsOk) return tr("import.hint_stubs");
          return tr(this.isMerge() ? "import.writes_merge" : "import.writes", { files: this.filesText() });
        },
        resultText: function () {
          var r = this.result, vars = { file: this.fileName, files: this.filesText(), error: r && r.reload_error };
          if (!r) return "";
          return tr(r.reload ? "import.imported_reloaded" : (r.reload_error ? "import.imported_reload_error" : "import.imported"), vars);
        },
      });
    });

    // ------------------------------------------------------------ audit
    Alpine.data("auditView", function () {
      return Object.assign({}, helpers, {
        action: "", who: "", target: "", entries: [], offset: 0, more: false, error: "", per: 100,
        init: function () { this.load(); },
        load: function () {
          var self = this, q = "?limit=" + (this.per + 1) + "&offset=" + this.offset;
          ["action", "who", "target"].forEach(function (k) { if (self[k].trim()) q += "&" + k + "=" + enc(self[k].trim()); });
          call("GET", "/api/v1/audit" + q).then(function (r) {
            self.more = r.entries.length > self.per; self.entries = r.entries.slice(0, self.per); self.error = "";
          }).catch(function (e) { self.error = e.message; });
        },
        filter: function () { this.offset = 0; this.load(); },
        newer: function () { this.offset = Math.max(0, this.offset - this.per); this.load(); },
        older: function () { this.offset += this.per; this.load(); },
        when: function (e) { return String(e.ts || "").slice(0, 19).replace("T", " "); },
        changeRows: function (e) { var self = this; return (e.changes || []).map(function (c) { return (c.path || tr("audit.whole_object")) + ": " + self.short(c.old) + " → " + self.short(c.new); }); },
        detailText: function (e) { return e.detail ? this.short(JSON.stringify(e.detail), 300) : ""; },
        filesText: function (e) { return (e.files || []).join(", "); },
      });
    });
  });
})();
