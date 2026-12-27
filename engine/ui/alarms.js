// Alarms & Events (docs/spec/alarms.md), the page in the manner of the KEPServerEX plug-in: the current alarms with
// their acknowledge buttons, the event history, the definitions, and the alarm editor of one tag. This file is a mixin:
// app.js calls `window.opentagMixins.alarms(ui)` for the page and `window.opentagMixins.alarmsTree(ui)` for the one
// button the project tree offers for a selected tag. `ui` is the little of app.js they need.
//
// An acknowledgement is kept by opentag only; nothing here sends anything to a device.
(function () {
  "use strict";
  var LIMITS = ["hihi", "hi", "lo", "lolo"];
  var TYPES = ["limit", "digital", "rate_of_change"];
  var PERS = ["second", "minute", "hour"];
  var DIRECTIONS = ["both", "rise", "fall"];
  var EVENTS = ["activated", "cleared", "acknowledged", "removed", "disabled"];
  var ID = /^[a-z0-9-]{1,40}$/;
  var REFRESH_MS = 2000;
  var ROWS = 500;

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
  function slug(s) { return String(s).toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, ""); }

  function blank() {
    var limits = {};
    LIMITS.forEach(function (n) { limits[n] = { on: false, value: "", severity: "", message: "" }; });
    return { id: "", type: "limit", enabled: true, message: "", description: "", severity: "", limits: limits, deadband: "",
             stateKind: "true", stateText: "", rate: "", per: "second", direction: "both", window: "1000", onDelay: "", offDelay: "", bad: "hold", badSeverity: "" };
  }

  function toForm(s) {
    var f = blank(), text = function (v) { return v === null || v === undefined ? "" : String(v); };
    f.id = s.id; f.type = s.type; f.enabled = s.enabled !== false; f.message = s.message || ""; f.description = s.description || ""; f.severity = text(s.severity);
    LIMITS.forEach(function (n) {
      var l = s.limits && s.limits[n];
      if (l) f.limits[n] = { on: true, value: text(l.value), severity: text(l.severity), message: l.message || "" };
    });
    f.deadband = s.deadband ? String(s.deadband) : "";
    if (typeof s.state === "boolean") f.stateKind = String(s.state);
    else if (typeof s.state === "number") { f.stateKind = "number"; f.stateText = String(s.state); }
    else if (typeof s.state === "string") { f.stateKind = "text"; f.stateText = s.state; }
    f.rate = text(s.rate); f.per = s.per || "second"; f.direction = s.direction || "both"; f.window = text(s.window_ms || 1000);
    f.onDelay = s.on_delay_ms ? String(s.on_delay_ms) : ""; f.offDelay = s.off_delay_ms ? String(s.off_delay_ms) : "";
    f.bad = s.on_bad_quality || "hold"; f.badSeverity = text(s.bad_severity);
    return f;
  }

  window.opentagMixins = window.opentagMixins || {};

  window.opentagMixins.alarmsTree = function (ui) {
    return {
      // the editor of the tag selected in the project tree ("" when no tag is selected)
      alTagHref: function () {
        var s = this.sel;
        if (s.kind !== "tag" || !s.id || !s.tag) return "";
        return "#/alarms/tag/" + ui.encId(s.id) + "/" + s.tag.split("/").map(encodeURIComponent).join("/");
      },
    };
  };

  window.opentagMixins.alarms = function (ui) {
    var tr = ui.tr, call = ui.call, enc = ui.enc, encId = ui.encId;

    // a number field: undefined when empty; an error under `key` when it is not what `ok` asks
    function number(text, key, errs, ok, message) {
      var s = String(text).trim();
      if (!s) return undefined;
      var n = Number(s);
      if (!isFinite(n) || (ok && !ok(n))) { errs[key] = message; return undefined; }
      return n;
    }
    function whole(lo, hi) { return function (n) { return Math.floor(n) === n && n >= lo && n <= hi; }; }

    // the form as a definition, or null with the errors by field
    function toSpec(f, tag, errs) {
      var s = { id: f.id.trim(), tag: tag, type: f.type };
      if (!ID.test(s.id)) errs.id = tr("alarms.bad_id");
      if (!tag) errs.tag = tr("alarms.need_tag");
      if (!f.enabled) s.enabled = false;
      if (f.message.trim()) s.message = f.message.trim();
      if (f.description.trim()) s.description = f.description.trim();
      var put = function (k, v) { if (v !== undefined) s[k] = v; };
      put("severity", number(f.severity, "severity", errs, whole(1, 1000), tr("alarms.bad_severity")));
      if (f.type === "limit") {
        s.limits = {};
        LIMITS.forEach(function (n) {
          var row = f.limits[n];
          if (!row.on) return;
          var value = number(row.value, "limits." + n, errs, null, tr("alarms.bad_number"));
          if (value === undefined) { if (!errs["limits." + n]) errs["limits." + n] = tr("alarms.bad_number"); return; }
          var l = { value: value };
          var sev = number(row.severity, "limits." + n, errs, whole(1, 1000), tr("alarms.bad_severity"));
          if (sev !== undefined) l.severity = sev;
          if (row.message.trim()) l.message = row.message.trim();
          s.limits[n] = l;
        });
        if (!LIMITS.some(function (n) { return f.limits[n].on; })) errs.limits = tr("alarms.need_limit");
      } else if (f.type === "digital") {
        if (f.stateKind === "true" || f.stateKind === "false") s.state = f.stateKind === "true";
        else if (f.stateKind === "number") {
          var v = number(f.stateText, "state", errs, null, tr("alarms.bad_number"));
          if (v === undefined) errs.state = tr("alarms.bad_number"); else s.state = v;
        } else if (!f.stateText) errs.state = tr("alarms.need_text"); else s.state = f.stateText;
      } else {
        var rate = number(f.rate, "rate", errs, function (n) { return n > 0; }, tr("alarms.bad_rate"));
        if (rate === undefined) { if (!errs.rate) errs.rate = tr("alarms.bad_rate"); } else s.rate = rate;
        s.per = f.per; s.direction = f.direction;
        put("window_ms", number(f.window, "window_ms", errs, whole(100, 3600000), tr("alarms.bad_window")));
      }
      if (f.type !== "digital") put("deadband", number(f.deadband, "deadband", errs, function (n) { return n >= 0; }, tr("alarms.bad_deadband")));
      put("on_delay_ms", number(f.onDelay, "on_delay_ms", errs, whole(0, 86400000), tr("alarms.bad_delay")));
      put("off_delay_ms", number(f.offDelay, "off_delay_ms", errs, whole(0, 86400000), tr("alarms.bad_delay")));
      if (f.bad === "raise") {
        s.on_bad_quality = "raise";
        put("bad_severity", number(f.badSeverity, "bad_severity", errs, whole(1, 1000), tr("alarms.bad_severity")));
      }
      return Object.keys(errs).length ? null : s;
    }

    // {loc: ["alarms", id, field...], msg} -> by field, the rest as general text
    function serverErrors(e) {
      var fields = {}, general = [];
      if (e && e.data && Array.isArray(e.data.detail)) {
        e.data.detail.forEach(function (x) {
          var loc = (x.loc || []).map(String);
          if (loc[0] === "body") loc.shift(); else if (loc[0] === "alarms") loc = loc.slice(2);
          var key = loc[0] === "limits" && loc[1] ? "limits." + loc[1] : (loc[0] || "");
          var msg = (x.msg || "").replace(/^alarms\[\d+\] \([^)]*\)\.[^:]*: /, "");
          if (key && !fields[key]) fields[key] = msg; else general.push(msg);
        });
      } else general.push(e && e.message ? e.message : String(e));
      return { fields: fields, general: general };
    }

    var inflight = false;

    return {
      tab: "current",
      al: { loaded: false, items: [], total: 0, summary: null, error: "", q: "", min: "", comment: "", busy: false },
      hs: { loaded: false, items: [], next: null, pages: [], q: "", event: "", error: "" },
      df: { loaded: false, list: [], problems: [], revision: "", error: "", q: "" },
      ed: { open: false, mode: "new", tag: "", orig: "", f: blank(), errors: {}, general: [], busy: false, ask: false, picking: false, device: "", name: "", devices: [], tags: [] },
      alTypes: TYPES, alLimits: LIMITS, alPers: PERS, alDirections: DIRECTIONS, alEvents: EVENTS,

      init: function () {
        var self = this;
        ui.routed(this, this.alRoute);
        this._stop = ui.poll(function () { return self.alRefresh(); }, REFRESH_MS);
        this.alRoute();
      },
      destroy: function () { ui.unrouted(this); },

      // ---- the route: #/alarms, #/alarms/history, #/alarms/definitions, #/alarms/tag/<channel>/<device>/<tag>
      alRoute: function () {
        var r = Alpine.store("app").route;
        if (r.name !== "alarms") return;
        var self = this, arg = r.arg || "";
        this.tab = arg === "history" ? "history" : (arg === "definitions" || arg.indexOf("tag/") === 0 ? "definitions" : "current");
        this.alRefresh();
        if (this.tab === "history") this.alHistory(null);
        if (arg.indexOf("tag/") === 0) this.alDefinitions().then(function () { self.alEditTag(arg.slice(4)); });
        else if (this.tab === "definitions") this.alDefinitions();
      },
      alTabCurrent: function () { return this.tab === "current"; },
      alTabHistory: function () { return this.tab === "history"; },
      alTabDefs: function () { return this.tab === "definitions"; },
      alSelected: function (name) { return this.tab === name ? "page" : null; },

      // ---- who may do what
      alMayAck: function () { return ui.maySomewhere("alarms.ack"); },
      alMayDefine: function () { return !!Alpine.store("app").streamsWritable; },

      // ---- the current alarms
      alRefresh: function () {
        var self = this;
        if (inflight) return Promise.resolve();
        inflight = true;
        return call("GET", "/api/v1/alarms?limit=" + ROWS + this.alFilterQuery()).then(function (r) {
          self.al.items = r.items || []; self.al.total = r.total || 0; self.al.summary = r.summary || null; self.al.error = ""; self.al.loaded = true;
        }).catch(function (e) { self.al.loaded = true; self.al.error = e.status === 404 ? tr("alarms.not_available") : e.message; })
          .then(function () { inflight = false; });
      },
      alFilterQuery: function () {
        var q = "";
        if (this.al.q.trim()) q += "&tag=" + enc(this.al.q.trim());
        if (this.al.min) q += "&min_severity=" + enc(this.al.min);
        return q;
      },
      alFilterChanged: function () { inflight = false; this.alRefresh(); },
      alCount: function (name) { var s = this.al.summary; return s ? s[name] : 0; },
      alRows: function () {
        var self = this;
        return this.al.items.map(function (a) {
          var parts = splitTag(a.tag);
          return { key: a.key, occurrence: a.occurrence, since: localTime(a.active_since), tag: a.tag, device: parts[0], name: parts[1],
                   condition: self.alCondition(a.condition), severity: a.severity, priority: a.priority, message: a.message, value: self.fmt(a.value),
                   state: self.alState(a.state), stateRaw: a.state,
                   ack: a.ack_by ? tr("alarms.acked_by", { who: a.ack_by, time: localTime(a.ack_at) }) : "", comment: a.comment || "",
                   canAck: ui.may("alarms.ack", a.tag.split("/")[0]) && (a.state === "active" || a.state === "unacked_cleared"),
                   edit: "#/alarms/tag/" + encId(parts[0]) + "/" + parts[1].split("/").map(encodeURIComponent).join("/") };
        });
      },
      alState: function (s) { return tr("alarms.state_" + s); },
      alCondition: function (c) { return tr("alarms.cond_" + c); },
      alEvent: function (e) { return tr("alarms.event_" + e); },
      alRowClass: function (r) { return "al-row al-" + r.stateRaw + " al-pri-" + r.priority; },
      alSevClass: function (r) { return "badge al-sev al-sev-" + r.priority; },
      alIcon: function (r) { return "al-icon al-icon-" + r.stateRaw; },
      alEmptyText: function () {
        if (!this.al.loaded || this.al.error) return "";
        return this.al.items.length ? "" : tr(this.al.q || this.al.min ? "alarms.none_match" : "alarms.none");
      },
      alMoreText: function () { return this.al.total > this.al.items.length ? tr("alarms.more", { shown: this.al.items.length, n: this.al.total }) : ""; },
      alUnacked: function () { return this.alCount("unacknowledged"); },
      alAckAllShown: function () { return this.alMayAck() && this.al.items.some(function (a) { return ui.may("alarms.ack", a.tag.split("/")[0]) && (a.state === "active" || a.state === "unacked_cleared"); }); },
      alAck: function (row) {
        var self = this, body = { occurrence: row.occurrence };
        if (this.al.comment.trim()) body.comment = this.al.comment.trim();
        this.al.busy = true;
        call("POST", "/api/v1/alarms/" + enc(row.key) + "/ack", { body: body }).then(function () {
          ui.shellFlash(tr("alarms.acked_one", { key: row.key }));
        }).catch(function (e) { ui.shellFlash(tr("alarms.ack_failed", { error: e.message }), "error"); })
          .then(function () { self.al.busy = false; inflight = false; self.alRefresh(); });
      },
      alAckAll: function () {
        var self = this, body = {};
        if (this.al.comment.trim()) body.comment = this.al.comment.trim();
        if (this.al.q.trim()) body.tag = this.al.q.trim();
        if (this.al.min) body.min_severity = Number(this.al.min);
        this.al.busy = true;
        call("POST", "/api/v1/alarms/ack-all", { body: body }).then(function (r) {
          ui.shellFlash(tr("alarms.acked_n", { n: r.acknowledged }));
        }).catch(function (e) { ui.shellFlash(tr("alarms.ack_failed", { error: e.message }), "error"); })
          .then(function () { self.al.busy = false; inflight = false; self.alRefresh(); });
      },

      // ---- the event history; `before` null is the newest page
      alHistory: function (before) {
        var self = this, q = "?limit=100";
        if (this.hs.q.trim()) q += "&tag=" + enc(this.hs.q.trim());
        if (this.hs.event) q += "&event=" + enc(this.hs.event);
        if (before !== null) q += "&before=" + before;
        else this.hs.pages = [];
        return call("GET", "/api/v1/alarms/history" + q).then(function (r) {
          self.hs.items = r.items || []; self.hs.next = r.next_before; self.hs.error = ""; self.hs.loaded = true;
        }).catch(function (e) { self.hs.loaded = true; self.hs.error = e.message; });
      },
      alOlder: function () { this.hs.pages.push(this.hs.items.length ? this.hs.items[0].seq + 1 : null); this.alHistory(this.hs.next); },
      alNewer: function () { var b = this.hs.pages.pop(); this.alHistory(this.hs.pages.length ? b : null); },
      alHasOlder: function () { return this.hs.next !== null && this.hs.next !== undefined; },
      alHasNewer: function () { return this.hs.pages.length > 0; },
      alHistoryRows: function () {
        var self = this;
        return this.hs.items.map(function (h) {
          return { seq: h.seq, time: localTime(h.time), tag: h.tag, condition: self.alCondition(h.condition), event: self.alEvent(h.event), eventRaw: h.event,
                   severity: h.severity, priority: h.priority, message: h.message, value: self.fmt(h.value), who: h.who || "", comment: h.event === "acknowledged" ? (h.comment || "") : "" };
        });
      },
      alHistoryEmpty: function () { return this.hs.loaded && !this.hs.error && !this.hs.items.length ? tr("alarms.history_empty") : ""; },

      // ---- the definitions
      alDefinitions: function () {
        var self = this;
        return call("GET", "/api/v1/alarms/definitions").then(function (r) {
          self.df.list = r.definitions || []; self.df.problems = r.problems || []; self.df.revision = r.revision || ""; self.df.error = ""; self.df.loaded = true;
        }).catch(function (e) { self.df.loaded = true; self.df.error = e.message; });
      },
      alType: function (t) { return tr("alarms.type_" + t); },
      alSummary: function (s) {
        var self = this;
        if (s.type === "limit") return LIMITS.filter(function (n) { return s.limits && s.limits[n]; }).map(function (n) { return self.alCondition(n) + " " + s.limits[n].value; }).join(" · ");
        if (s.type === "digital") return tr("alarms.sum_digital", { state: String(s.state === undefined ? true : s.state) });
        return tr("alarms.sum_rate", { rate: s.rate, per: tr("alarms.per_" + (s.per || "second")), direction: tr("alarms.dir_" + (s.direction || "both")) });
      },
      alDefRows: function () {
        var self = this, f = this.df.q.trim().toLowerCase();
        return this.df.list.filter(function (s) { return !f || s.tag.toLowerCase().indexOf(f) !== -1 || s.id.indexOf(f) !== -1; })
          .slice().sort(function (a, b) { return a.tag === b.tag ? (a.id < b.id ? -1 : 1) : (a.tag < b.tag ? -1 : 1); })
          .map(function (s) {
            var p = self.df.problems.filter(function (x) { return x.id === s.id; })[0];
            return { id: s.id, tag: s.tag, type: self.alType(s.type), summary: self.alSummary(s), enabled: tr(s.enabled === false ? "common.no" : "common.yes"), dim: s.enabled === false ? "al-off" : "", problem: p ? p.message : "" };
          });
      },
      alDefEmpty: function () {
        if (!this.df.loaded || this.df.error) return "";
        return this.df.list.length ? "" : tr("alarms.defs_empty");
      },

      // ---- the alarm editor of one tag
      alNew: function () { this.alOpen("", null); },
      alEdit: function (id) {
        var s = this.df.list.filter(function (x) { return x.id === id; })[0];
        if (s) this.alOpen(s.tag, s);
      },
      alEditTag: function (tag) {
        var first = this.df.list.filter(function (x) { return x.tag === tag; })[0];
        this.alOpen(tag, first || null);
      },
      alOpen: function (tag, spec) {
        var ed = this.ed;
        ed.tag = tag; ed.errors = {}; ed.general = []; ed.ask = false; ed.busy = false;
        if (spec) { ed.mode = "edit"; ed.orig = spec.id; ed.f = toForm(spec); }
        else { ed.mode = "new"; ed.orig = ""; ed.f = blank(); if (tag) ed.f.id = this.alFreeId(tag); }
        ed.open = true;
        ed.picking = !tag;
        if (!tag) { ed.device = ""; ed.name = ""; ed.tags = []; this.alLoadDevices(); }
        // New alarm is offered on every tab, but the definitions (and the revision a save must quote) load only on the Definitions tab
        if (!this.df.loaded || !this.df.revision) this.alDefinitions();
        ui.focusDialog("al-dlg");
      },
      alClose: function () {
        this.ed.open = false;
        if ((Alpine.store("app").route.arg || "").indexOf("tag/") === 0) location.hash = "#/alarms/definitions";
      },
      alFreeId: function (tag) {
        var base = slug(splitTag(tag)[1]).slice(0, 34) || "alarm", id = base, n = 1;
        var used = this.df.list.map(function (s) { return s.id; });
        while (used.indexOf(id) !== -1) { n += 1; id = base + "-" + n; }
        return id;
      },
      // the other alarms of the tag in the editor
      alSiblings: function () {
        var tag = this.ed.tag, self = this;
        return this.df.list.filter(function (s) { return tag && s.tag === tag; }).map(function (s) { return { id: s.id, type: self.alType(s.type), on: self.ed.orig === s.id ? "al-chip on" : "al-chip" }; });
      },
      alPickSibling: function (id) { this.alEdit(id); },
      alAnother: function () { this.alOpen(this.ed.tag, null); },
      alNewChip: function () { return this.ed.mode === "new" ? "al-chip on" : "al-chip"; },
      alPicking: function () { return this.ed.picking; },
      alTitle: function () { return this.ed.tag ? tr("alarms.dlg_tag", { tag: this.ed.tag }) : tr("alarms.dlg_new"); },
      alIsEdit: function () { return this.ed.mode === "edit"; },
      alLoadDevices: function () {
        var self = this;
        Promise.all([call("GET", "/api/v1/status"), call("GET", "/api/v1/derived").catch(function () { return { derived: [] }; })]).then(function (r) {
          var ids = [];
          (r[0].channels || []).forEach(function (c) { c.devices.forEach(function (d) { ids.push(d.id); }); });
          (r[1].derived || []).forEach(function (d) { var id = splitTag(d.path)[0]; if (id && ids.indexOf(id) === -1) ids.push(id); });
          self.ed.devices = ids.sort();
        }).catch(function (e) { self.ed.general = [e.message]; });
      },
      alPickDevice: function () {
        var self = this, ed = this.ed, id = ed.device;
        ed.name = ""; ed.tags = []; ed.tag = "";
        if (!id) return;
        var names = function (list) { if (ed.device === id) ed.tags = list; };
        call("GET", "/api/v1/devices/" + encId(id) + "/values").then(function (v) { names(Object.keys(v || {})); })
          .catch(function () {
            call("GET", "/api/v1/devices/" + encId(id) + "/tags").then(function (r) { names((r.tags || []).map(function (t) { return t.name; })); }).catch(function (e) { self.ed.general = [e.message]; });
          });
      },
      alPickTag: function () {
        var ed = this.ed;
        ed.tag = ed.device && ed.name ? ed.device + "/" + ed.name : "";
        if (ed.tag) ed.f.id = this.alFreeId(ed.tag);
      },
      alIsLimit: function () { return this.ed.f.type === "limit"; },
      alIsDigital: function () { return this.ed.f.type === "digital"; },
      alIsRate: function () { return this.ed.f.type === "rate_of_change"; },
      alNeedsStateText: function () { return this.ed.f.stateKind === "number" || this.ed.f.stateKind === "text"; },
      alRaises: function () { return this.ed.f.bad === "raise"; },
      alErr: function (k) { return this.ed.errors[k] || ""; },
      alLimitErr: function (n) { return this.ed.errors["limits." + n] || ""; },
      alCanSave: function () { return !this.ed.busy && this.alMayDefine(); },
      alSaveText: function () { return tr(this.ed.busy ? "alarms.saving" : "alarms.save"); },
      alSave: function () {
        var self = this, ed = this.ed, errs = {};
        var spec = toSpec(ed.f, ed.tag, errs);
        ed.errors = errs; ed.general = errs.tag ? [errs.tag] : [];
        if (!spec) { this.alShowError(); return; }
        // a save quotes the revision the definitions were read at: read them first when this page has not (it answers 428 without one)
        if (!this.df.revision) {
          ed.busy = true;
          return this.alDefinitions().then(function () {
            ed.busy = false;
            if (self.df.revision) self.alSave(); else { ed.general = [self.df.error || tr("alarms.changed_meanwhile")]; self.alShowError(); }
          });
        }
        ed.busy = true;
        var edit = ed.mode === "edit";
        call(edit ? "PUT" : "POST", "/api/v1/alarms/definitions" + (edit ? "/" + enc(ed.orig) : ""), { body: spec, rev: this.df.revision }).then(function () {
          ed.open = false;
          ui.shellFlash(tr("alarms.saved", { id: spec.id }));
          ui.changed();
          return self.alDefinitions().then(function () { if ((Alpine.store("app").route.arg || "").indexOf("tag/") === 0) location.hash = "#/alarms/definitions"; });
        }).catch(function (e) { return self.alWriteFailed(e); }).then(function () { ed.busy = false; });
      },
      alAsk: function () { this.ed.ask = true; },
      alKeep: function () { this.ed.ask = false; },
      alAskText: function () { return tr("alarms.delete_ask", { id: this.ed.orig }); },
      alDelete: function () {
        var self = this, ed = this.ed;
        ed.busy = true;
        call("DELETE", "/api/v1/alarms/definitions/" + enc(ed.orig), { rev: this.df.revision }).then(function () {
          ed.open = false;
          ui.shellFlash(tr("alarms.deleted", { id: ed.orig }));
          ui.changed();
          return self.alDefinitions();
        }).catch(function (e) { return self.alWriteFailed(e); }).then(function () { ed.busy = false; ed.ask = false; });
      },
      alWriteFailed: function (e) {
        var ed = this.ed;
        if (e.status === 412 || e.status === 428) { ed.general = [tr("alarms.changed_meanwhile")]; this.alShowError(); return this.alDefinitions(); }
        var s = serverErrors(e);
        ed.errors = s.fields;
        // a field the form does not show goes into the box at the top
        var shown = ["id", "severity", "deadband", "state", "rate", "window_ms", "on_delay_ms", "off_delay_ms", "bad_severity", "limits"];
        ed.general = s.general.concat(Object.keys(s.fields).filter(function (k) { return shown.indexOf(k) === -1 && k.indexOf("limits.") !== 0; }).map(function (k) { return s.fields[k]; }));
        this.alShowError();
        return Promise.resolve();
      },
      // the dialog scrolls: without this a refusal above or below the visible part looks like a Save that did nothing
      alShowError: function () {
        this.$nextTick(function () {
          var at = Array.prototype.filter.call(document.querySelectorAll("#al-dlg .ws-dlg-body .error, #al-errors"), function (el) { return el.getClientRects().length && el.textContent.trim(); })[0];
          if (!at) return;
          var field = at.closest("label, td"), control = field && field.querySelector("input:not(:disabled), select:not(:disabled)");
          if (control) control.focus({ preventScroll: true });
          at.scrollIntoView({ block: "nearest" });
        });
      },
    };
  };
})();
