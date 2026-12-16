// Data Logger (docs/spec/data-logger.md), the page in the manner of the KEPServerEX DataLogger plug-in: the log groups
// (what is logged, when, into which table), the table mapping (the columns a group's table gets), and the status of the
// destinations with the backlog waiting in their outboxes. This file is a mixin: app.js calls
// `window.opencapMixins.logger(ui)` for the page. `ui` is the little of app.js it needs.
//
// The logger reads the tag store only; nothing here sends anything to a device. Where data may go (the destinations) is a
// node setting: the page shows them and cannot change them.
(function () {
  "use strict";
  var ID = /^[a-z0-9][a-z0-9-]{0,39}$/;
  var TABLE = /^[A-Za-z_][A-Za-z0-9_]{0,62}(\.[A-Za-z_][A-Za-z0-9_]{0,62})?$/;
  var IDENT = /^[A-Za-z_][A-Za-z0-9_]{0,62}$/;
  var QUALITIES = ["any", "good", "not_bad"];
  var KINDS = ["interval", "on_change", "condition"];
  var MODES = ["rising", "while_true"];
  var OPS = ["==", "!=", "<", "<=", ">", ">="];
  var JOINS = ["", "and", "or"];
  // a condition is a comparison of a tag, or two of them joined (spec section 4a); the form has three: the trigger's, and the
  // start and the stop of the run window (section 4b)
  var CONDS = ["when", "start", "stop"];
  var TAG_PATH = /^[^/*?\[]+\/[^/*?\[]+\/[^*?\[]+$/;
  var LAYOUTS = ["narrow", "wide"];
  var NARROW = ["tag", "value", "text", "quality"];
  var REFRESH_MS = 2000;
  var BACKLOG_ROWS = 50;
  // the column type of a wide table by data type (docs/spec/data-logger.md section 3)
  var WIDE_TYPES = { bool: "bool", int16: "int", uint16: "int", int32: "int", uint32: "int", int64: "int", uint64: "numeric", float32: "float", float64: "float", string: "text",
                     int8: "int", uint8: "int", bcd16: "int", bcd32: "int", date: "time" };

  function pad(n) { return n < 10 ? "0" + n : String(n); }
  function localTime(iso) {
    if (!iso) return "—";
    var d = new Date(iso);
    if (isNaN(d.getTime())) return iso;
    return d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate()) + " " + pad(d.getHours()) + ":" + pad(d.getMinutes()) + ":" + pad(d.getSeconds());
  }
  // "Channel/Device/Tag" -> ["Channel/Device", "Tag"]
  function splitTag(path) {
    var parts = String(path || "").split("/");
    return parts.length < 3 ? ["", path || ""] : [parts[0] + "/" + parts[1], parts.slice(2).join("/")];
  }
  function lines(text) { return String(text || "").split("\n").map(function (l) { return l.trim(); }).filter(Boolean); }
  function isPattern(s) { return /[*?\[]/.test(s); }
  // the default column of a tag in a wide table (the same rule as the engine's `default_column`)
  function defaultColumn(path) {
    var out = splitTag(path)[1].replace(/[^A-Za-z0-9]/g, "_").toLowerCase();
    if (!out || /^[0-9]/.test(out)) out = "t_" + out;
    return out.slice(0, 63);
  }
  function period(ms) { return ms % 1000 === 0 ? (ms / 1000) + " s" : ms + " ms"; }
  function age(s) {
    if (s === null || s === undefined) return "—";
    if (s < 90) return Math.round(s) + " s";
    if (s < 5400) return Math.round(s / 60) + " min";
    return Math.round(s / 3600) + " h";
  }
  function bytes(n, tr) {
    if (n === null || n === undefined) return "—";
    if (n < 1024) return tr("logger.size_b", { n: n });
    if (n < 1048576) return tr("logger.size_kib", { n: (n / 1024).toFixed(1) });
    if (n < 1073741824) return tr("logger.size_mib", { n: (n / 1048576).toFixed(1) });
    return tr("logger.size_gib", { n: (n / 1073741824).toFixed(1) });
  }

  function blankCond(key) { return { key: key, tag: "", op: "==", value: "", join: "", tag2: "", op2: "==", value2: "" }; }
  // a value as the form shows it: a text that would read as a number or a bool is in quotes
  function valueText(v) {
    if (typeof v === "string") return /^(true|false|[-+]?[0-9.]+([eE][-+]?[0-9]+)?|".*")$/.test(v) ? JSON.stringify(v) : v;
    return String(v);
  }
  // the other way: true and false are bools, a number is a number, "..." is a text, anything else is a text
  function parseValue(text) {
    var t = String(text).trim();
    if (t === "true") return true;
    if (t === "false") return false;
    if (t !== "" && isFinite(Number(t))) return Number(t);
    if (t.length >= 2 && t.charAt(0) === '"' && t.charAt(t.length - 1) === '"') return t.slice(1, -1);
    return t === "" ? undefined : t;
  }
  function condToForm(key, c) {
    var f = blankCond(key);
    if (!c) return f;
    var terms = c.and || c.or || [c];
    f.join = c.and ? "and" : c.or ? "or" : "";
    f.tag = terms[0].tag; f.op = terms[0].op; f.value = valueText(terms[0].value);
    if (terms[1]) { f.tag2 = terms[1].tag; f.op2 = terms[1].op; f.value2 = valueText(terms[1].value); }
    return f;
  }
  function blank() {
    return { id: "", name: "", description: "", enabled: true, include: "", exclude: "", quality: "any", system: false,
             kind: "interval", every: "1000", deadband: "", heartbeat: "", mode: "rising", useRun: false, useStop: false,
             conds: CONDS.map(blankCond),
             destination: "", table: "", create: true, layout: "narrow", timeColumn: "", retain: "",
             narrow: { tag: "", value: "", text: "", quality: "" }, wide: [] };
  }

  function toForm(g) {
    var f = blank(), text = function (v) { return v === null || v === undefined ? "" : String(v); };
    var sel = g.select || {}, trg = g.trigger || {}, cols = g.columns || {};
    f.id = g.id; f.name = g.name || ""; f.description = g.description || ""; f.enabled = g.enabled !== false;
    f.include = (sel.include || []).join("\n"); f.exclude = (sel.exclude || []).join("\n"); f.quality = sel.quality || "any"; f.system = !!sel.system;
    f.kind = trg.kind || "interval"; f.every = text(trg.every_ms || 1000); f.mode = trg.mode || "rising";
    f.conds = [condToForm("when", trg.when), condToForm("start", (g.run || {}).start), condToForm("stop", (g.run || {}).stop)];
    f.useRun = !!g.run; f.useStop = !!(g.run && g.run.stop); f.deadband = trg.deadband ? String(trg.deadband) : ""; f.heartbeat = text(trg.heartbeat_ms);
    f.destination = g.destination || ""; f.table = g.table || ""; f.create = g.create_table !== false; f.layout = g.layout || "narrow"; f.timeColumn = g.time_column || ""; f.retain = g.retain_days ? String(g.retain_days) : "";
    NARROW.forEach(function (k) { f.narrow[k] = f.layout === "narrow" && cols[k] ? cols[k] : ""; });
    f.wide = (sel.include || []).filter(function (p) { return !isPattern(p); }).map(function (p) { return { path: p, name: f.layout === "wide" && cols[p] ? cols[p] : "" }; });
    return f;
  }

  window.opencapMixins = window.opencapMixins || {};

  window.opencapMixins.logger = function (ui) {
    var tr = ui.tr, call = ui.call, enc = ui.enc, encId = ui.encId;

    // a condition in words: `Plant A/PLC1/LEVEL > 80 and Plant A/PLC1/RUN == true`
    function condText(c) {
      if (!c) return "";
      var term = function (t) { return t.tag + " " + t.op + " " + valueText(t.value); };
      if (c.and || c.or) return term((c.and || c.or)[0]) + " " + (c.and ? tr("logger.cond_and") : tr("logger.cond_or")) + " " + term((c.and || c.or)[1]);
      return term(c);
    }

    // a number field: undefined when empty; an error under `key` when it is not what `ok` asks
    function number(text, key, errs, ok, message) {
      var s = String(text).trim();
      if (!s) return undefined;
      var n = Number(s);
      if (!isFinite(n) || (ok && !ok(n))) { errs[key] = message; return undefined; }
      return n;
    }
    function whole(lo, hi) { return function (n) { return Math.floor(n) === n && n >= lo && n <= hi; }; }

    // one term of a condition from its three fields; an error under `key` when it is not what the engine takes
    function toTerm(tag, op, value, key, errs) {
      var t = tag.trim(), v = parseValue(value);
      if (!TAG_PATH.test(t)) { if (!errs[key]) errs[key] = tr("logger.bad_cond_tag"); return null; }
      if (v === undefined) { if (!errs[key]) errs[key] = tr("logger.bad_cond_value"); return null; }
      if (typeof v !== "number" && op !== "==" && op !== "!=") { if (!errs[key]) errs[key] = tr("logger.bad_cond_op"); return null; }
      return { tag: t, op: op, value: v };
    }
    function toCondition(c, key, errs) {
      var a = toTerm(c.tag, c.op, c.value, key, errs);
      if (!c.join) return a;
      var b = toTerm(c.tag2, c.op2, c.value2, key, errs);
      var out = {};
      out[c.join] = [a, b];
      return out;
    }

    // the form as a group, or null with the errors by field
    function toSpec(f, errs) {
      var s = { id: f.id.trim() };
      if (!ID.test(s.id)) errs.id = tr("logger.bad_id");
      if (f.name.trim()) s.name = f.name.trim();
      if (f.description.trim()) s.description = f.description.trim();
      if (!f.enabled) s.enabled = false;
      var include = lines(f.include), exclude = lines(f.exclude);
      if (!include.length) errs.include = tr("logger.need_items");
      s.select = { include: include };
      if (exclude.length) s.select.exclude = exclude;
      if (f.quality !== "any") s.select.quality = f.quality;
      if (f.system) s.select.system = true;
      if (f.kind === "interval") {
        var every = number(f.every, "trigger", errs, whole(100, 86400000), tr("logger.bad_every"));
        if (every === undefined && !errs.trigger) errs.trigger = tr("logger.bad_every");
        s.trigger = { kind: "interval", every_ms: every };
      } else if (f.kind === "condition") {
        s.trigger = { kind: "condition", when: toCondition(f.conds[0], "trigger", errs) };
        if (f.mode === "while_true") {
          s.trigger.mode = "while_true";
          var period = number(f.every, "trigger", errs, whole(100, 86400000), tr("logger.bad_every"));
          if (period === undefined && !errs.trigger) errs.trigger = tr("logger.bad_every");
          s.trigger.every_ms = period;
        }
      } else {
        s.trigger = { kind: "on_change" };
        var band = number(f.deadband, "trigger", errs, function (n) { return n >= 0; }, tr("logger.bad_deadband"));
        if (band !== undefined) s.trigger.deadband = band;
        var beat = number(f.heartbeat, "trigger", errs, whole(1000, 86400000), tr("logger.bad_heartbeat"));
        if (beat !== undefined) s.trigger.heartbeat_ms = beat;
      }
      if (f.useRun) {
        s.run = { start: toCondition(f.conds[1], "run", errs) };
        if (f.useStop) s.run.stop = toCondition(f.conds[2], "run", errs);
      }
      if (!f.destination) errs.destination = tr("logger.need_destination"); else s.destination = f.destination;
      if (!TABLE.test(f.table.trim())) errs.table = tr("logger.bad_table"); else s.table = f.table.trim();
      if (!f.create) s.create_table = false;
      if (String(f.retain).trim() !== "") {
        var days = number(f.retain, "retain", errs, whole(1, 36500), tr("logger.bad_retain"));
        if (days !== undefined) s.retain_days = days;
      }
      if (f.layout === "wide") {
        s.layout = "wide";
        if (include.some(isPattern)) errs.include = tr("logger.wide_exact");
      }
      var time = f.timeColumn.trim();
      if (time) { if (!IDENT.test(time)) errs.timeColumn = tr("logger.bad_column"); else s.time_column = time; }
      var columns = {};
      if (f.layout === "wide") {
        f.wide.forEach(function (r) {
          var n = r.name.trim();
          if (!n || include.indexOf(r.path) === -1) return;
          if (!IDENT.test(n)) errs.columns = tr("logger.bad_column"); else columns[r.path] = n;
        });
      } else {
        NARROW.forEach(function (k) {
          var n = f.narrow[k].trim();
          if (!n) return;
          if (!IDENT.test(n)) errs.columns = tr("logger.bad_column"); else columns[k] = n;
        });
      }
      if (Object.keys(columns).length) s.columns = columns;
      return Object.keys(errs).length ? null : s;
    }

    // {loc: ["log_groups", id, field...], msg} -> by field, the rest as general text
    var FIELDS = { id: "id", select: "include", trigger: "trigger", run: "run", destination: "destination", table: "table", columns: "columns", time_column: "timeColumn", layout: "include" };
    function serverErrors(e) {
      var fields = {}, general = [];
      if (e && e.data && Array.isArray(e.data.detail)) {
        e.data.detail.forEach(function (x) {
          var loc = (x.loc || []).map(String);
          if (loc[0] === "body") loc.shift(); else if (loc[0] === "log_groups") loc = loc.slice(2);
          var key = FIELDS[loc[0]] || "";
          if (loc[0] === "select" && (loc[1] === "quality" || loc[1] === "system")) key = "";
          var msg = (x.msg || "").replace(/^log_groups\[\d+\] \([^)]*\)\.[^:]*: /, "").replace(/^log_groups\[\d+\]\.[^:]*: /, "");
          if (key && !fields[key]) fields[key] = msg; else general.push(msg);
        });
      } else general.push(e && e.message ? e.message : String(e));
      return { fields: fields, general: general };
    }

    var inflight = false;
    var outboxAsked = 0, outboxShown = 0;   // the order of the reads of /api/v1/outboxes (see dlOutboxes)

    return {
      tab: "groups",
      lg: { loaded: false, list: [], revision: "", error: "", q: "" },
      dt: { loaded: false, list: [], error: "" },
      st: { loaded: false, running: false, reason: "", destinations: [], groups: [], error: "" },
      mp: { id: "", types: {}, note: "" },
      bk: { open: false, name: "", busy: false, status: null, items: [], rejected: [], error: "" },
      ob: { loaded: false, items: [], error: "", ask: "", busy: false },
      ed: { open: false, mode: "new", orig: "", f: blank(), errors: {}, general: [], busy: false, ask: false, device: "", name: "", devices: [], tags: [] },
      dlQualities: QUALITIES, dlKinds: KINDS, dlLayouts: LAYOUTS, dlNarrow: NARROW, dlModes: MODES, dlOps: OPS, dlJoins: JOINS,

      init: function () {
        var self = this;
        ui.routed(this, this.dlRoute);
        this._stop = ui.poll(function () { self.dlRefresh(); }, REFRESH_MS);
        this.dlRoute();
      },
      destroy: function () { ui.unrouted(this); },

      // ---- the route: #/logger, #/logger/mapping[/<group>], #/logger/status[/<destination>]
      dlRoute: function () {
        var r = Alpine.store("app").route;
        if (r.name !== "logger") return;
        var arg = r.arg || "", parts = arg.split("/"), what = parts[0], rest = parts.slice(1).join("/");
        this.tab = what === "mapping" || what === "status" ? what : "groups";
        this.dlLoadAll();
        if (this.tab === "mapping" && rest) { this.mp.id = rest; this.dlMapTypes(); }
        if (this.tab === "status" && rest) this.dlBacklog(rest); else if (this.tab !== "status") this.bk.open = false;
      },
      dlTabGroups: function () { return this.tab === "groups"; },
      dlTabMapping: function () { return this.tab === "mapping"; },
      dlTabStatus: function () { return this.tab === "status"; },
      dlSelected: function (name) { return this.tab === name ? "page" : null; },

      // ---- who may do what
      dlMayEdit: function () { return !!Alpine.store("app").streamsWritable; },
      dlMayAdd: function () { return this.dlMayEdit() && this.dt.list.length > 0; },

      // ---- loading
      dlLoadAll: function () {
        var self = this;
        return Promise.all([this.dlGroups(), this.dlDestinations(), this.dlRefresh()]).then(function () { if (self.tab === "mapping" && !self.mp.id && self.lg.list.length) self.mp.id = self.lg.list[0].id; });
      },
      dlGroups: function () {
        var self = this;
        return call("GET", "/api/v1/logger/groups").then(function (r) {
          self.lg.list = r.groups || []; self.lg.revision = r.revision || ""; self.lg.error = ""; self.lg.loaded = true;
        }).catch(function (e) { self.lg.loaded = true; self.lg.error = e.message; });
      },
      dlDestinations: function () {
        var self = this;
        return call("GET", "/api/v1/logger/destinations").then(function (r) { self.dt.list = r.destinations || []; self.dt.error = ""; self.dt.loaded = true; })
          .catch(function (e) { self.dt.loaded = true; self.dt.error = e.message; });
      },
      dlRefresh: function () {
        var self = this;
        if (inflight) return Promise.resolve();
        inflight = true;
        return call("GET", "/api/v1/logger/status").then(function (r) {
          self.st.running = !!r.running; self.st.reason = r.reason || ""; self.st.destinations = r.destinations || []; self.st.groups = r.groups || []; self.st.error = ""; self.st.loaded = true;
        }).catch(function (e) { self.st.loaded = true; self.st.error = e.status === 404 ? tr("logger.not_available") : e.message; })
          .then(function () { inflight = false; if (self.bk.open) self.dlBacklog(self.bk.name, true); return self.dlOutboxes(); });
      },
      dlNote: function () {
        if (!this.st.loaded || this.st.error) return "";
        return tr(this.st.running ? "logger.running" : "logger.stopped", { reason: this.st.reason, groups: this.st.groups.length, destinations: this.st.destinations.length });
      },
      dlNoteClass: function () { return this.st.running ? "ok" : "muted"; },
      // the running state of one group, from the status of the last reload
      dlLive: function (id) { return this.st.groups.filter(function (g) { return g.id === id; })[0] || null; },
      dlDestination: function (name) { return this.dt.list.filter(function (d) { return d.name === name; })[0] || null; },

      // ---- the log groups
      dlSummary: function (t, run) {
        if (!t) return "";
        var s;
        if (t.kind === "interval") s = tr("logger.sum_interval", { every: period(t.every_ms) });
        else if (t.kind === "condition") s = t.mode === "while_true" ? tr("logger.sum_while", { every: period(t.every_ms), cond: condText(t.when) }) : tr("logger.sum_rising", { cond: condText(t.when) });
        else {
          s = tr("logger.sum_change", { band: t.deadband || 0 });
          if (t.heartbeat_ms) s += " · " + tr("logger.sum_heartbeat", { every: period(t.heartbeat_ms) });
        }
        if (run && run.start) s += " · " + (run.stop ? tr("logger.sum_run_stop", { start: condText(run.start), stop: condText(run.stop) }) : tr("logger.sum_run", { cond: condText(run.start) }));
        return s;
      },
      dlGroupState: function (g) {
        var live = this.dlLive(g.id);
        if (g.enabled === false) return { key: "disabled", text: tr("logger.state_disabled"), error: "" };
        if (!this.st.running) return { key: "stopped", text: tr("logger.state_stopped"), error: "" };
        if (!live) return { key: "pending", text: tr("logger.state_pending"), error: "" };
        if (live.error) return { key: "error", text: tr("logger.state_error"), error: live.error };
        var d = this.st.destinations.filter(function (x) { return x.name === g.destination; })[0];
        if (d && d.connected === false) return { key: "waiting", text: tr("logger.state_waiting"), error: "" };
        if (live.active === false) return { key: "idle", text: tr("logger.state_idle"), error: "" };
        return { key: "running", text: tr("logger.state_running"), error: "" };
      },
      dlRows: function () {
        var self = this, f = this.lg.q.trim().toLowerCase();
        return this.lg.list.filter(function (g) { return !f || g.id.indexOf(f) !== -1 || (g.name || "").toLowerCase().indexOf(f) !== -1 || (g.table || "").toLowerCase().indexOf(f) !== -1; })
          .map(function (g) {
            var live = self.dlLive(g.id), state = self.dlGroupState(g);
            return { id: g.id, name: g.name || g.id, destination: g.destination, table: g.table, layout: tr("logger.layout_" + (g.layout || "narrow")), trigger: self.dlSummary(g.trigger, g.run),
                     tags: live ? String(live.tags) : "—", rows: live ? String(live.rows) : "—", last: live ? localTime(live.last_row) : "—",
                     state: state.text, stateKey: state.key, error: state.error, mapping: "#/logger/mapping/" + encId(g.id) };
          });
      },
      dlRowClass: function (r) { return "dl-row dl-" + r.stateKey; },
      dlEmptyText: function () {
        if (!this.lg.loaded || this.lg.error) return "";
        if (this.lg.list.length) return this.dlRows().length ? "" : tr("logger.none_match");
        return tr("logger.none");
      },
      dlNoDestination: function () { return this.dt.loaded && !this.dt.list.length && !this.dt.error; },

      // ---- the table mapping: the columns a group's table has
      dlMapGroup: function () { var id = this.mp.id; return this.lg.list.filter(function (g) { return g.id === id; })[0] || null; },
      dlMapSelect: function () { location.hash = "#/logger/mapping" + (this.mp.id ? "/" + encId(this.mp.id) : ""); },
      dlMapHeading: function () {
        var g = this.dlMapGroup();
        if (!g) return "";
        var d = this.dlDestination(g.destination);
        return tr("logger.map_heading", { table: g.table, destination: g.destination, type: d ? tr("logger.type_" + d.type) : "—" });
      },
      dlMapNote: function () {
        var g = this.dlMapGroup();
        if (!g) return "";
        return tr(g.create_table === false ? "logger.map_existing" : "logger.map_created");
      },
      dlMapTypes: function () {
        // the data type of each tag of a wide table, from the device's tag list (a derived tag has none: shown as a dash)
        var self = this, g = this.dlMapGroup();
        if (!g || g.layout !== "wide") return;
        var devices = {};
        ((g.select && g.select.include) || []).forEach(function (p) { var d = splitTag(p)[0]; if (d) devices[d] = true; });
        Object.keys(devices).forEach(function (id) {
          call("GET", "/api/v1/devices/" + encId(id) + "/tags").then(function (r) {
            var types = Object.assign({}, self.mp.types);
            (r.tags || []).forEach(function (t) { types[id + "/" + t.name] = t.dtype; });
            self.mp.types = types;
          }).catch(function () { /* the type stays a dash */ });
        });
      },
      dlMapRows: function () {
        var g = this.dlMapGroup();
        if (!g) return [];
        var self = this, cols = g.columns || {}, time = g.time_column || "time";
        var row = function (name, kind, from, type, custom) { return { name: name, type: tr("logger.coltype_" + type), kind: kind, from: from, custom: custom ? tr("logger.renamed") : "" }; };
        var out = [row(time, "time", tr("logger.from_time"), "time", !!g.time_column)];
        if (g.layout === "wide") {
          ((g.select && g.select.include) || []).forEach(function (p) {
            var dtype = self.mp.types[p], t = WIDE_TYPES[dtype];
            out.push({ name: cols[p] || defaultColumn(p), type: t ? tr("logger.coltype_" + t) : "—", kind: "tag", from: p, custom: cols[p] ? tr("logger.renamed") : "" });
          });
        } else {
          [["tag", "text"], ["value", "float"], ["text", "text"], ["quality", "text"]].forEach(function (c) {
            out.push(row(cols[c[0]] || c[0], c[0], tr("logger.from_" + c[0]), c[1], !!cols[c[0]]));
          });
        }
        return out;
      },
      dlMapEmpty: function () { return this.lg.loaded && !this.dlMapGroup() ? tr(this.lg.list.length ? "logger.map_pick" : "logger.none") : ""; },
      dlMapSelection: function () {
        var g = this.dlMapGroup();
        if (!g) return "";
        var s = g.select || {}, out = (s.include || []).join(", ");
        if ((s.exclude || []).length) out += " — " + tr("logger.except", { list: s.exclude.join(", ") });
        return out;
      },
      dlMapEdit: function () { var g = this.dlMapGroup(); if (g) this.dlOpen(g); },

      // ---- the status: destinations, their backlog
      dlStatusRows: function () {
        var self = this;
        return this.st.destinations.map(function (d) {
          var cfg = self.dlDestination(d.name) || {};
          var connected = d.connected === true ? "yes" : (d.connected === false ? "no" : "unknown");
          return { name: d.name, type: tr("logger.type_" + (d.type || cfg.type || "csv")), target: d.target || cfg.target || "", connected: tr("logger.conn_" + connected), connKey: connected,
                   queued: d.queued === undefined ? "—" : String(d.queued), size: bytes(d.queued_bytes, tr), oldest: age(d.oldest_age_s), written: d.written_rows === undefined ? "—" : String(d.written_rows),
                   rejected: d.rejected === undefined ? "—" : String(d.rejected), dropped: d.dropped === undefined ? "—" : String(d.dropped), last: localTime(d.last_write),
                   error: d.last_error ? d.last_error.message : "", errorTime: d.last_error ? localTime(d.last_error.time) : "", backlog: "#/logger/status/" + encId(d.name),
                   used: (cfg.used_by || []).join(", ") };
        });
      },
      dlStatusEmpty: function () {
        if (!this.st.loaded || this.st.error) return "";
        return this.st.destinations.length ? "" : tr("logger.no_destinations");
      },
      dlCount: function (name) {
        var ds = this.st.destinations;
        if (name === "destinations") return ds.length;
        if (name === "connected") return ds.filter(function (d) { return d.connected === true; }).length;
        if (name === "queued") return ds.reduce(function (n, d) { return n + (d.queued || 0); }, 0);
        if (name === "rejected") return ds.reduce(function (n, d) { return n + (d.rejected || 0); }, 0);
        if (name === "dropped") return ds.reduce(function (n, d) { return n + (d.dropped || 0); }, 0);
        return 0;
      },
      dlBacklog: function (name, quiet) {
        var self = this, bk = this.bk;
        if (!quiet) { bk.open = true; bk.name = name; bk.busy = true; bk.items = []; bk.rejected = []; bk.status = null; bk.error = ""; }
        return call("GET", "/api/v1/logger/destinations/" + encId(name) + "/backlog?limit=" + BACKLOG_ROWS).then(function (r) {
          if (bk.name !== name) return;
          bk.items = r.items || []; bk.rejected = r.rejected_recent || []; bk.status = r.status || null; bk.error = "";
        }).catch(function (e) { if (bk.name === name) bk.error = e.status === 404 ? tr("logger.backlog_gone", { name: name }) : e.message; })
          .then(function () { if (bk.name === name) bk.busy = false; });
      },
      dlBacklogClose: function () { this.bk.open = false; location.hash = "#/logger/status"; },
      dlBacklogTitle: function () { return tr("logger.backlog_title", { name: this.bk.name }); },
      dlBacklogRows: function () {
        return this.bk.items.map(function (i) { return { id: i.id, group: i.group || "—", table: i.table || "—", rows: i.rows, time: localTime(i.time), error: i.error || "" }; });
      },
      dlRejectedRows: function () {
        return this.bk.rejected.map(function (r, n) { return { key: n + ":" + r.outbox_id, time: localTime(r.time), group: r.group || "—", table: r.table || "—", error: r.error || "" }; });
      },
      dlBacklogNote: function () {
        var s = this.bk.status;
        if (!s || this.bk.error) return "";
        var more = (s.queued || 0) - this.bk.items.length;
        if (!(s.queued || 0)) return tr("logger.backlog_empty");
        return more > 0 ? tr("logger.backlog_more", { shown: this.bk.items.length, n: s.queued }) : tr("logger.backlog_all", { n: s.queued });
      },

      // ---- store and forward: the outbox of every agent that sends data north (docs/northbound, plan 11)
      // Two readers run at once (the page's poll and the read after a pause, resume or purge). An answer that was asked for
      // before one already shown is dropped: applied late it would put the old state back (Running and Pause after Paused
      // and Resume had been shown) until the next poll.
      dlOutboxes: function () {
        var self = this, mine = (outboxAsked += 1);
        return call("GET", "/api/v1/outboxes").then(function (r) {
          if (mine < outboxShown) return;
          outboxShown = mine;
          self.ob.items = r.items || []; self.ob.loaded = true;
        }).catch(function (e) { self.ob.loaded = true; if (e.status !== 404) self.ob.error = e.message; });
      },
      dlMayControl: function () { return Alpine.store("app").role === "admin"; },
      dlOutboxRows: function () {
        return this.ob.items.map(function (o) {
          var dot = { ok: "yes", paused: "unknown", disk_low: "warn", degraded: "no" }[o.state] || "unknown";
          var problem = o.state === "degraded" ? (o.last_error || "") : (o.state === "disk_low" ? tr("logger.ob_disk_low") : "");
          return { agent: o.agent, kind: o.kind, path: o.path || "", state: o.state, dot: dot, stateText: tr("logger.ob_state_" + o.state), problem: problem,
                   memory: o.memory_messages ? tr("logger.ob_memory", { n: o.memory_messages }) : "", paused: !!o.paused, count: o.messages || 0,
                   messages: String(o.messages || 0), bytes: bytes(o.bytes, tr), oldest: age(o.oldest_age_s), capacity: bytes(o.capacity_bytes, tr),
                   disk: o.disk_usable_bytes === null || o.disk_usable_bytes === undefined ? "—" : bytes(o.disk_usable_bytes, tr),
                   reserve: o.min_free_bytes ? tr("logger.ob_reserve", { size: bytes(o.min_free_bytes, tr), policy: tr("logger.ob_policy_" + o.disk_policy) }) : "",
                   dropped: String(o.dropped || 0), askText: tr("logger.ob_purge_ask", { n: o.messages || 0 }) };
        });
      },
      dlOutboxAct: function (o, action) {
        var self = this, ob = this.ob;
        ob.busy = true; ob.error = "";
        return call("POST", "/api/v1/north/" + encId(o.agent) + "/outbox/" + action).then(function () {
          ui.shellFlash(tr(action === "pause" ? "logger.ob_paused_done" : "logger.ob_resumed_done", { agent: o.agent }));
          return self.dlOutboxes();
        }).catch(function (e) { ob.error = e.message; }).then(function () { ob.busy = false; });
      },
      dlOutboxAsk: function (o) { this.ob.ask = o.agent; this.ob.error = ""; },
      dlOutboxCancel: function () { this.ob.ask = ""; },
      // the count the operator saw goes with the purge: a queue that has grown since is not deleted unseen
      dlOutboxPurge: function (o) {
        var self = this, ob = this.ob;
        ob.busy = true; ob.error = "";
        return call("POST", "/api/v1/north/" + encId(o.agent) + "/outbox/purge", { headers: { "If-Match": String(o.count) } }).then(function () {
          ui.shellFlash(tr("logger.ob_purged_done", { agent: o.agent, n: o.count }));
          ob.ask = "";
          return self.dlOutboxes();
        }).catch(function (e) {
          if (e.status === 412) { ob.ask = ""; ob.error = tr("logger.ob_changed", { n: (e.data && e.data.messages) === undefined ? "?" : e.data.messages }); return self.dlOutboxes(); }
          ob.error = e.message;
        }).then(function () { ob.busy = false; });
      },

      // ---- the log group editor
      dlNew: function () { this.dlOpen(null); },
      dlEdit: function (id) { var g = this.lg.list.filter(function (x) { return x.id === id; })[0]; if (g) this.dlOpen(g); },
      dlOpen: function (group) {
        var ed = this.ed;
        ed.errors = {}; ed.general = []; ed.ask = false; ed.busy = false; ed.device = ""; ed.name = ""; ed.tags = [];
        if (group) { ed.mode = "edit"; ed.orig = group.id; ed.f = toForm(group); }
        else {
          ed.mode = "new"; ed.orig = ""; ed.f = blank();
          if (this.dt.list.length) ed.f.destination = this.dt.list[0].name;
        }
        ed.open = true;
        this.dlLoadDevices();
        setTimeout(function () { var d = document.getElementById("dl-dlg"); if (d) d.focus(); }, 0);
      },
      dlClose: function () { this.ed.open = false; },
      dlTitle: function () { return this.ed.mode === "edit" ? tr("logger.dlg_edit", { id: this.ed.orig }) : tr("logger.dlg_new"); },
      dlIsEdit: function () { return this.ed.mode === "edit"; },
      dlIsInterval: function () { return this.ed.f.kind === "interval"; },
      dlIsOnChange: function () { return this.ed.f.kind === "on_change"; },
      dlIsCondition: function () { return this.ed.f.kind === "condition"; },
      // the period: an interval group's, and a condition group's while it holds
      dlShowEvery: function () { var f = this.ed.f; return f.kind === "interval" || (f.kind === "condition" && f.mode === "while_true"); },
      // the conditions of the form: the trigger's, then the start and the stop of the run window
      dlWhenConds: function () { return [this.ed.f.conds[0]]; },
      dlRunConds: function () { var f = this.ed.f; return f.useRun ? (f.useStop ? [f.conds[1], f.conds[2]] : [f.conds[1]]) : []; },
      dlUsesRun: function () { return this.ed.f.useRun; },
      dlCondJoined: function (c) { return !!c.join; },
      dlCondName: function (c) { return "dl-" + c.key; },
      dlCondTitle: function (c) { return tr("logger.cond_" + c.key); },
      dlIsWide: function () { return this.ed.f.layout === "wide"; },
      dlErr: function (k) { return this.ed.errors[k] || ""; },
      dlCanSave: function () { return !this.ed.busy && this.dlMayEdit(); },
      dlSaveText: function () { return tr(this.ed.busy ? "logger.saving" : "logger.save"); },
      dlDestinationText: function (d) { return d.name + " — " + tr("logger.type_" + d.type) + " " + d.target; },
      dlDestinationHint: function () {
        var d = this.dlDestination(this.ed.f.destination);
        return d ? tr("logger.dest_hint_" + d.type) : "";
      },
      // the tags that may be added to the selection
      dlLoadDevices: function () {
        var self = this;
        call("GET", "/api/v1/status").then(function (r) {
          var ids = [];
          (r.channels || []).forEach(function (c) { c.devices.forEach(function (d) { ids.push(d.id); }); });
          self.ed.devices = ids.sort();
        }).catch(function (e) { self.ed.general = [e.message]; });
      },
      dlPickDevice: function () {
        var self = this, ed = this.ed, id = ed.device;
        ed.name = ""; ed.tags = [];
        if (!id) return;
        call("GET", "/api/v1/devices/" + encId(id) + "/values").then(function (v) { if (ed.device === id) ed.tags = Object.keys(v || {}); })
          .catch(function (e) { self.ed.general = [e.message]; });
      },
      dlAddTag: function () {
        var ed = this.ed;
        if (!ed.device) return;
        var path = ed.name ? ed.device + "/" + ed.name : ed.device + "/*";
        var have = lines(ed.f.include);
        if (have.indexOf(path) === -1) have.push(path);
        ed.f.include = have.join("\n");
        this.dlSyncWide();
      },
      dlAddDisabled: function () { return !this.ed.device; },
      // the wide table's column names follow the exact paths in the selection; what was typed is kept
      dlSyncWide: function () {
        var f = this.ed.f, kept = {};
        f.wide.forEach(function (r) { kept[r.path] = r.name; });
        f.wide = lines(f.include).filter(function (p) { return !isPattern(p); }).map(function (p) { return { path: p, name: kept[p] || "" }; });
      },
      dlDefaultColumn: function (path) { return defaultColumn(path); },
      // the engine's own column name, shown as the placeholder of a column that is not renamed
      dlDefault: function (name) { return name; },
      dlLayoutChanged: function () { this.dlSyncWide(); },
      dlSave: function () {
        var self = this, ed = this.ed, errs = {};
        var spec = toSpec(ed.f, errs);
        ed.errors = errs; ed.general = [];
        if (!spec) return;
        ed.busy = true;
        var edit = ed.mode === "edit";
        call(edit ? "PUT" : "POST", "/api/v1/logger/groups" + (edit ? "/" + enc(ed.orig) : ""), { body: spec, rev: this.lg.revision }).then(function () {
          ed.open = false;
          ui.shellFlash(tr("logger.saved", { id: spec.id }));
          ui.changed();
          return self.dlGroups();
        }).catch(function (e) { return self.dlWriteFailed(e); }).then(function () { ed.busy = false; });
      },
      dlAsk: function () { this.ed.ask = true; },
      dlKeep: function () { this.ed.ask = false; },
      dlAskText: function () { return tr("logger.delete_ask", { id: this.ed.orig }); },
      dlDelete: function () {
        var self = this, ed = this.ed;
        ed.busy = true;
        call("DELETE", "/api/v1/logger/groups/" + enc(ed.orig), { rev: this.lg.revision }).then(function () {
          ed.open = false;
          ui.shellFlash(tr("logger.deleted", { id: ed.orig }));
          ui.changed();
          return self.dlGroups();
        }).catch(function (e) { return self.dlWriteFailed(e); }).then(function () { ed.busy = false; ed.ask = false; });
      },
      dlWriteFailed: function (e) {
        var ed = this.ed;
        if (e.status === 412 || e.status === 428) { ed.general = [tr("logger.changed_meanwhile")]; return this.dlGroups(); }
        var s = serverErrors(e);
        ed.errors = s.fields;
        ed.general = s.general;
        return Promise.resolve();
      },
    };
  };
})();
