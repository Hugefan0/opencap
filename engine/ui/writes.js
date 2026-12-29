// The write path in the web UI (RFC 0002, D-757): the page Writes lists every tag that can be written; the dialogs lie over whichever
// page asked for them: change a value, or several at once, the requests that wait and the stop switch, and the rules of a tag. This file is two mixins:
// app.js calls `window.opentagMixins.writes(ui)` for the page and `.writeDialogs(ui)` for the dialogs. A page opens a dialog with
// `window.opentagWrites.ask({ what: "write" | "batch" | "requests" | "grant", ... })`.
//
// Nothing here decides anything: the engine checks every request and every rule again.
(function () {
  "use strict";
  var ASK = "opentag:writes", REFRESH_MS = 2000, ROWS = 300, BUTTONS = 4, FOUND = 50;
  // what an identity says that stays the same for one PLC
  var LASTING = ["vendor", "product_name", "product_code", "device_type", "revision", "serial", "model", "model_name", "cpu_type", "cpu_code",
    "order_code", "serial_number", "module_type_name", "firmware"];

  window.opentagMixins = window.opentagMixins || {};
  var dialogs = null;
  window.opentagWrites = {
    ask: function (what) { window.dispatchEvent(new CustomEvent(ASK, { detail: what })); },
    isOpen: function () { return !!dialogs && (dialogs.wd.open || dialogs.wb.open || dialogs.wp.open || dialogs.gr.open); },
    // tags are made writable here, not only in a file on the node
    managed: function () { var w = Alpine.store("app").writes; return !!w && w.manage_grants === "api"; }
  };

  function shown(v) { return v === null || v === undefined ? "—" : (typeof v === "object" ? JSON.stringify(v) : String(v)); }
  function labelOf(conf, v) {
    var found = ((conf && conf.write && conf.write.labels) || []).filter(function (l) { return l.value === v; })[0];
    return found ? found.label : "";
  }
  function isNumber(dtype) { return dtype !== "bool" && dtype !== "string"; }
  function blankWrite() {
    return { open: false, step: "", device: "", tag: "", conf: null, grant: null, text: "", pick: "", pickAgain: "", again: "", req: null, token: "", busy: false, error: "", errors: {}, left: 0 };
  }
  function blankBatch() {
    return { open: false, step: "", items: [], req: null, busy: false, error: "", said: [], sure: false, left: 0, done: null };
  }
  function blankRequests() {
    return { open: false, items: [], loading: false, error: "", sel: "", busy: false, kill: false, reason: "", note: "", warn: "" };
  }
  function blankGrant() {
    return { open: false, busy: false, error: "", loading: false, device: "", tag: "", devices: [], tags: [], find: "", conf: null, had: false, old: {}, revision: "",
             roles: [], ways: [], confirm: "single", only: false, rows: [], min: "", max: "", step: "", length: "", interlocks: "", perMinute: "6", maintenance: false, readBack: true,
             on: false, wasOn: false, pin: [], pinned: "", reading: false, pinNote: "" };
  }

  // The values and their names, for both mixins.
  function values(tr) {
    // a value as a person reads it: "Auto (2)"
    function named(conf, v) {
      var label = labelOf(conf, v);
      return label ? tr("writes.value_label", { label: label, value: shown(v) }) : shown(v);
    }
    // the values to pick from, `v` as the dialog keeps the choice; none for a tag whose value is typed
    function choices(conf) {
      var g = conf && conf.write;
      if (!g) return [];
      if (Array.isArray(g.allowed) && g.allowed.length) return g.allowed.map(function (a, i) { return { v: String(i), text: named(conf, a), short: labelOf(conf, a) || shown(a) }; });
      if (conf.dtype !== "bool") return [];
      return [true, false].map(function (b) {
        var plain = tr(b ? "writes.true" : "writes.false");
        return { v: String(b), text: labelOf(conf, b) ? named(conf, b) : plain, short: labelOf(conf, b) || plain };
      });
    }
    // the value as the person typed it, as the JSON value to send; errors by field
    function parse(text, conf, errs, key) {
      var g = conf.write, kind = isNumber(conf.dtype) ? "number" : conf.dtype, v;
      if (Array.isArray(g.allowed) && g.allowed.length) {
        var i = parseInt(text, 10);
        if (isNaN(i) || i < 0 || i >= g.allowed.length) { errs[key] = tr("writes.pick_value"); return undefined; }
        return g.allowed[i];
      }
      if (kind === "bool") {
        if (text !== "true" && text !== "false") { errs[key] = tr("writes.pick_value"); return undefined; }
        return text === "true";
      }
      if (kind === "string") {
        if (g.max_length && String(text).length > g.max_length) { errs[key] = tr("writes.too_long", { n: g.max_length }); return undefined; }
        return String(text);
      }
      var t = String(text === undefined ? "" : text).trim();
      if (!t || isNaN(Number(t)) || !isFinite(Number(t))) { errs[key] = tr("writes.need_number"); return undefined; }
      v = Number(t);
      if (conf.dtype.indexOf("int") === 0 && Math.floor(v) !== v) { errs[key] = tr("writes.need_integer"); return undefined; }
      if (g.min !== undefined && g.min !== null && v < g.min || g.max !== undefined && g.max !== null && v > g.max) { errs[key] = tr("writes.out_of_range", { min: g.min, max: g.max }); return undefined; }
      return v;
    }
    return { named: named, choices: choices, parse: parse };
  }

  // ---------------------------------------------------------------- the page
  window.opentagMixins.writes = function (ui) {
    var tr = ui.tr, call = ui.call, named = values(tr).named, choices = values(tr).choices, parse = values(tr).parse;
    // an item of the list as the settings of a tag, which the dialog takes
    function confOf(i) { return { dtype: i.dtype, write: i.write, scale: i.units ? { units: i.units } : null }; }

    return {
      items: null, q: "", loadError: "", sw: { password: "", busy: false, error: "" },
      // several at once: what was entered, by tag, and what is wrong with it
      several: false, entered: {}, wrong: {},

      init: function () {
        var self = this;
        ui.routed(this, this.load);
        this._stop = ui.poll(function () { return self.load(); }, REFRESH_MS);
        this.load();
      },
      destroy: function () { ui.unrouted(this); },
      load: function () {
        var self = this;
        return ui.loadWritesInfo().then(function (w) {
          if (!w || !w.built || !self.mayWrite()) { self.items = null; self.loadError = ""; return null; }
          return call("GET", "/api/v1/writes/tags").then(function (r) { self.items = r.items; self.loadError = ""; });
        }).catch(function (e) { self.loadError = e.message; });
      },

      mayWrite: function () { return ui.maySomewhere("plc.write") || ui.maySomewhere("plc.approve") || ui.mayAll("plc.maintain"); },
      // what stands in the way of every write on this node
      notice: function () {
        var w = this.writesInfo();
        if (!w || !w.built) return tr("writes.not_built_long");
        if (!w.enabled) return tr("writes.off_how");
        if (w.kill_switch) return tr("writes.stopped_long");
        if (!w.audit_available) return tr("writes.audit_missing");
        return this.mayWrite() ? "" : tr("writes.role_needed");
      },
      // writes on for the node, or the kill switch taken away, by whoever has the permission and types their password once more
      canSwitchOn: function () { var w = this.writesInfo(); return ui.may("writes.switch") && !!w && w.built && (!w.enabled || w.kill_switch); },
      switchOn: function () {
        var self = this, password = this.sw.password;
        if (this.sw.busy) return;
        this.sw = { password: "", busy: true, error: "" };
        call("POST", "/api/v1/writes/on", { body: { password: password } }).then(function (r) {
          if (!r.needs_reload) return null;
          return ui.may("node.operate") ? call("POST", "/api/v1/reload") : ui.shellFlash(tr("writes.switch_reload"), "warn");
        }).then(function () { ui.changed(); return self.load(); }).catch(function (e) {
          self.sw.error = e.reason === "wrong_current" ? tr("writes.switch_wrong") : e.message;
        }).then(function () { self.sw.busy = false; });
      },
      canGrant: function () { var w = this.writesInfo(); return ui.may("writes.grant") && !!w && w.built && w.enabled && window.opentagWrites.managed(); },
      byFile: function () { var w = this.writesInfo(); return ui.may("writes.grant") && !!w && w.enabled && !window.opentagWrites.managed(); },
      isLoaded: function () { return this.items !== null; },
      found: function () {
        var q = this.q.trim().toLowerCase();
        return (this.items || []).filter(function (i) { return (i.device + "/" + i.tag).toLowerCase().indexOf(q) !== -1; });
      },
      rows: function () { return this.found().slice(0, ROWS); },
      moreRows: function () { return Math.max(0, this.found().length - ROWS); },
      nobody: function () { return this.isLoaded() && !this.items.length; },
      noneFound: function () { return this.isLoaded() && this.items.length > 0 && !this.found().length; },
      key: function (i) { return i.device + "#" + i.tag; },

      valueText: function (i) { return named(confOf(i), i.value) + (i.units && i.value !== null ? " " + i.units : ""); },
      badValue: function (i) { return i.quality !== "good" ? i.quality || tr("writes.never_read") : ""; },
      rulesText: function (i) {
        var g = i.write, out = [], all = choices(confOf(i));
        if (all.length) out.push(all.map(function (c) { return c.short; }).join(", "));
        else if (g.min !== null && g.min !== undefined) out.push(tr("writes.range", { min: g.min, max: g.max, units: i.units || "" }).trim());
        else if (g.max_length) out.push(tr("writes.too_long", { n: g.max_length }));
        if (g.max_step) out.push(tr("writes.max_step", { n: g.max_step }));
        return out.join(" · ");
      },
      whoText: function (i) { return i.write.roles.join(", ") + " · " + tr("writes.confirm_" + i.write.confirm); },
      lastText: function (i) {
        if (!i.last) return "—";
        return named(confOf(i), i.last.requested) + " · " + tr("writes.state_" + i.last.state) + " · " + tr("writes.by_when", { who: i.last.requested_by, when: this.ago(i.last.created) });
      },
      blockedText: function (i) { return i.can_write ? "" : i.message; },

      // --- what a person can do
      buttons: function (i) { var all = choices(confOf(i)); return all.length <= BUTTONS ? all : []; },
      hasButtons: function (i) { return this.buttons(i).length > 0; },
      write: function (i, value) { window.opentagWrites.ask({ what: "write", device: i.device, tag: i.tag, conf: confOf(i), value: value }); },
      writeTitle: function (i, c) { return tr("writes.set_to", { tag: i.tag, value: c.text }); },
      rules: function (i) { window.opentagWrites.ask({ what: "grant", device: i.device, tag: i.tag }); },
      add: function () { window.opentagWrites.ask({ what: "grant" }); },
      requests: function () { window.opentagWrites.ask({ what: "requests" }); },

      // --- several at once
      canSeveral: function () { return !this.several && (this.items || []).filter(function (i) { return i.can_write; }).length > 1; },
      startSeveral: function () { this.several = true; this.entered = {}; this.wrong = {}; },
      endSeveral: function () { this.several = false; this.entered = {}; this.wrong = {}; },
      single: function (i) { return i.can_write && !this.several; },
      enters: function (i) { return i.can_write && this.several && i.write.confirm !== "two_person"; },
      alone: function (i) { return i.can_write && this.several && i.write.confirm === "two_person"; },
      options: function (i) { return choices(confOf(i)); },
      picks: function (i) { return this.enters(i) && this.options(i).length > 0; },
      types: function (i) { return this.enters(i) && !this.options(i).length; },
      enteredText: function (i) { return this.entered[this.key(i)] || ""; },
      enter: function (i, text) {
        this.entered = Object.assign({}, this.entered); this.wrong = Object.assign({}, this.wrong);
        this.entered[this.key(i)] = text; delete this.wrong[this.key(i)];
      },
      wrongText: function (i) { return this.several ? this.wrong[this.key(i)] || "" : ""; },
      enterTitle: function (i) { return tr("writes.title", { tag: i.tag, device: i.device }); },
      // in the order of the list, which is the order they are written in; also what the filter hides
      chosen: function () { var self = this; return (this.items || []).filter(function (i) { return self.enters(i) && self.enteredText(i).trim() !== ""; }); },
      reviewText: function () { return tr("writes.several_review", { n: this.chosen().length }); },
      review: function () {
        var self = this, wrong = {}, items = this.chosen().map(function (i) {
          return { device: i.device, tag: i.tag, conf: confOf(i), current: self.valueText(i), value: parse(self.enteredText(i), confOf(i), wrong, self.key(i)) };
        });
        this.wrong = wrong;
        if (Object.keys(wrong).length) { this.q = ""; return; }
        if (items.length) window.opentagWrites.ask({ what: "batch", items: items, done: function () { self.endSeveral(); self.load(); } });
      }
    };
  };

  // ---------------------------------------------------------------- the dialogs
  window.opentagMixins.writeDialogs = function (ui) {
    var tr = ui.tr, call = ui.call, enc = ui.enc, encId = ui.encId, poll = ui.poll, changed = ui.changed, newKey = ui.newKey;
    var focusDialog = ui.focusDialog, loadWritesInfo = ui.loadWritesInfo, named = values(tr).named, choices = values(tr).choices, known = [];

    // what was typed, as a number; throws when it is none
    function number(text, what) {
      var t = String(text === null || text === undefined ? "" : text).trim();
      if (!t || !isFinite(Number(t))) throw new Error(tr("writes.grant_number", { what: what }));
      return Number(t);
    }

    return {
      wd: blankWrite(), wb: blankBatch(), wp: blankRequests(), gr: blankGrant(),

      init: function () {
        var self = this;
        dialogs = this;
        window.addEventListener(ASK, function (ev) {
          var a = ev.detail;
          if (a.what === "write") self.openWrite(a.device, a.tag, a.conf, a.value);
          else if (a.what === "batch") self.openBatch(a.items, a.done);
          else if (a.what === "requests") self.openWrites();
          else if (a.what === "grant") self.openGrant(a.device || "", a.tag || "");
        });
        // the page behind has gone
        window.addEventListener("opentag:route", function () { self.closeWrite(); self.closeBatch(); self.closeWrites(); self.closeGrant(); });
      },

      // ---- change a value: ask, look at the preview, confirm
      writeParse: values(tr).parse,
      wdOptions: function () { return choices(this.wd.conf); },
      wdHasOptions: function () { return this.wdOptions().length > 0; },
      wdRange: function () {
        var g = this.wd.conf && this.wd.conf.write;
        if (!g) return "";
        var parts = [];
        if (g.min !== undefined && g.min !== null) parts.push(tr("writes.range", { min: g.min, max: g.max, units: this.wdUnits() }));
        if (g.max_step !== undefined && g.max_step !== null) parts.push(tr("writes.max_step", { n: g.max_step }));
        if (!this.wdHasOptions()) (g.labels || []).forEach(function (l) { parts.push(tr("writes.value_named", { value: l.value, label: l.label })); });
        if (g.maintenance_only) parts.push(tr("writes.maintenance_only"));
        return parts.join(" · ");
      },
      wdUnits: function () { var c = this.wd.conf; return c && c.scale && c.scale.units ? c.scale.units : ""; },
      wdConfirmMode: function () { var g = this.wd.conf && this.wd.conf.write; return g ? tr("writes.confirm_" + (g.confirm || "single")) : ""; },
      wdTitle: function () { return tr("writes.title", { tag: this.wd.tag, device: this.wd.device }); },
      wdIs: function (step) { return this.wd.step === step; },
      // `value` is asked for at once: the person has picked it from the names of the values
      openWrite: function (device, tag, conf, value) {
        this.wd = blankWrite();
        Object.assign(this.wd, { open: true, step: "form", device: device, tag: tag, conf: conf, grant: conf.write });
        focusDialog("ws-wrdlg");
        if (value !== undefined) { this.wd.pick = value; this.submitWriteRequest(); }
      },
      wdDrop: function (r) { call("POST", "/api/v1/writes/" + enc(r.request_id) + "/cancel").catch(function () { /* it expires by itself */ }).then(function () { loadWritesInfo(); }); },
      closeWrite: function () {
        var w = this.wd;
        if (this._wdTimer) { clearInterval(this._wdTimer); this._wdTimer = null; }
        // a preview nobody confirmed is cancelled, so its token is not left waiting
        if (w.open && w.req && w.req.state === "previewed") this.wdDrop(w.req);
        this.wd = blankWrite();
      },
      wdInput: function () { return this.wdHasOptions() ? this.wd.pick : this.wd.text; },
      wdCanSubmit: function () { return !this.wd.busy && String(this.wdInput() === undefined ? "" : this.wdInput()).trim() !== ""; },
      wdFail: function (e) {
        var reason = e.data && e.data.reason ? e.data.reason : "";
        var text = e.status === 403 && !reason ? tr("writes.forbidden") : e.message;
        return reason ? text + " (" + reason + ")" : text;
      },
      // step 1: ask the engine for a preview (or, for a two-person write, to queue the request)
      submitWriteRequest: function () {
        var self = this, w = this.wd, errs = {};
        if (!this.wdCanSubmit()) return;
        var v = this.writeParse(this.wdInput(), w.conf, errs, "value");
        w.errors = errs; w.error = "";
        if (v === undefined) return;
        w.busy = true; w.requested = v;
        call("POST", "/api/v1/writes/request", { body: { device: w.device, tag: w.tag, value: v },
          headers: { "Idempotency-Key": newKey(), "X-Request-Date": new Date().toUTCString() } }).then(function (r) {
          var cur = self.wd;
          // the dialog was closed, or is for another change by now: this answer is not for it
          if (cur !== w) { if (r.state === "previewed") self.wdDrop(r); return; }
          cur.busy = false; cur.req = r; cur.token = r.token || "";
          cur.step = r.state === "previewed" ? "confirm" : "result";
          if (cur.step === "confirm") self.wdTick(); loadWritesInfo();
        }).catch(function (e) { if (self.wd === w) { w.busy = false; w.error = self.wdFail(e); } loadWritesInfo(); });
      },
      wdTick: function () {
        var self = this;
        if (this._wdTimer) clearInterval(this._wdTimer);
        function tick() {
          var r = self.wd.req, t = r && r.expires_at ? Date.parse(r.expires_at) : 0;
          self.wd.left = t ? Math.max(0, Math.round((t - Date.now()) / 1000)) : 0;
        }
        tick();
        this._wdTimer = setInterval(tick, 500);
      },
      wdExpired: function () { return this.wd.step === "confirm" && this.wd.left <= 0; },
      wdAgain: function () { return this.wdHasOptions() ? this.wd.pickAgain : this.wd.again; },
      wdCanConfirm: function () { return !this.wd.busy && !this.wdExpired() && String(this.wdAgain()).trim() !== ""; },
      // step 2: the value typed again, with the preview's token
      confirmWrite: function () {
        var self = this, w = this.wd, errs = {};
        if (!this.wdCanConfirm()) return;
        var typed = this.wdAgain();
        var v = this.writeParse(typed, w.conf, errs, "again");
        w.errors = errs; w.error = "";
        if (v === undefined) return;
        if (JSON.stringify(v) !== JSON.stringify(w.requested)) { w.errors = { again: tr("writes.again_differs") }; return; }
        w.busy = true;
        call("POST", "/api/v1/writes/" + enc(w.req.request_id) + "/confirm", { body: { token: w.token, value: v } }).then(function (r) {
          if (self.wd !== w) { changed(); loadWritesInfo(); return; }
          w.busy = false; w.req = r; w.step = "result";
          if (self._wdTimer) { clearInterval(self._wdTimer); self._wdTimer = null; }
          changed(); loadWritesInfo();
        }).catch(function (e) { if (self.wd === w) { w.busy = false; w.error = self.wdFail(e); } loadWritesInfo(); });
      },
      wdPreviewRows: function () {
        var r = this.wd.req, p = r && r.preview;
        if (!p) return [];
        var cur = p.current || {}, rows = [];
        var id = p.device && p.device.identity ? p.device.identity : null;
        rows.push([tr("writes.row_device"), p.device ? p.device.id : this.wd.device]);
        if (id) rows.push([tr("writes.row_identity"), Object.keys(id).map(function (k) { return k + ": " + id[k]; }).join(", ") || tr("writes.identity_none")]);
        rows.push([tr("writes.row_tag"), p.tag + " (" + p.address + ")"]);
        rows.push([tr("writes.row_current"), named(this.wd.conf, cur.value) + (p.units ? " " + p.units : "") + " · " + cur.quality + (cur.age_s !== null && cur.age_s !== undefined ? " · " + tr("writes.age", { s: Math.round(cur.age_s * 10) / 10 }) : "")]);
        rows.push([tr("writes.row_requested"), named(this.wd.conf, p.requested) + (p.units ? " " + p.units : "")]);
        if (p.raw !== undefined && JSON.stringify(p.raw) !== JSON.stringify(p.requested)) rows.push([tr("writes.row_raw"), this.fmtWrite(p.raw)]);
        rows.push([tr("writes.row_confirm"), tr("writes.confirm_" + p.confirm)]);
        if (p.interlocks && p.interlocks.length) rows.push([tr("writes.row_interlocks"), p.interlocks.map(function (i) { return typeof i === "string" ? i : JSON.stringify(i); }).join("; ")]);
        return rows;
      },
      fmtWrite: shown,
      // the outcome of a request, as rows
      wdResultRows: function () {
        var r = this.wd.req;
        return r ? this.writeResultRows(r) : [];
      },
      writeResultRows: function (r) {
        var rows = [[tr("writes.row_state"), tr("writes.state_" + r.state)]], x = r.result;
        if (r.requested_by) rows.push([tr("writes.row_by"), r.requested_by]);
        if (r.approver) rows.push([tr("writes.row_approver"), r.approver]);
        if (x) {
          if (x.wire_status) rows.push([tr("writes.row_wire"), x.wire_status]);
          if (x.read_back) rows.push([tr("writes.row_read_back"), this.fmtWrite(x.read_back.value) + " · " + x.read_back.quality + " · " + tr(x.read_back.matches ? "writes.matches" : "writes.differs")]);
          if (x.latency_ms !== undefined && x.latency_ms !== null) rows.push([tr("writes.row_latency"), tr("writes.ms", { n: x.latency_ms })]);
          if (x.note) rows.push([tr("writes.row_note"), x.note]);
          if (x.reason) rows.push([tr("writes.row_reason"), x.reason + (x.message ? ": " + x.message : "")]);
        }
        if (r.expires_at && (r.state === "pending")) rows.push([tr("writes.row_expires"), r.expires_at]);
        rows.push([tr("writes.row_id"), r.request_id]);
        return rows;
      },
      wdResultNote: function () {
        var r = this.wd.req;
        if (!r) return "";
        if (r.state === "pending") return tr("writes.pending_note");
        if (r.state === "written") return tr("writes.written_note");
        if (r.state === "unknown") return tr("writes.unknown_note");
        if (r.state === "read_back_mismatch") return tr("writes.mismatch_note");
        return "";
      },
      wdResultClass: function () { var r = this.wd.req; return r && (r.state === "written" || r.state === "pending") ? "ok" : (r && (r.state === "unknown" || r.state === "read_back_mismatch") ? "warn" : "error"); },

      // ---- several values at once: one preview, one confirmation; written from top to bottom until one fails
      openBatch: function (items, done) {
        var self = this, w;
        this.wb = Object.assign(blankBatch(), { open: true, step: "asking", items: items, done: done, busy: true });
        w = this.wb;
        focusDialog("wr-batch");
        call("POST", "/api/v1/writes/batch", { body: { items: items.map(function (i) { return { device: i.device, tag: i.tag, value: i.value }; }) },
          headers: { "Idempotency-Key": newKey(), "X-Request-Date": new Date().toUTCString() } }).then(function (r) {
          // the dialog was closed meanwhile
          if (self.wb !== w) { if (r.state === "previewed") self.wdDrop(r.items[0]); changed(); return; }
          w.req = r; w.busy = false;
          if (r.state !== "previewed") { self.wbDone(); return; }
          w.step = "confirm"; self.wbTick(); loadWritesInfo();
        }).catch(function (e) {
          if (self.wb === w) { w.busy = false; w.step = "refused"; w.error = self.wdFail(e); w.said = (e.data && e.data.items) || []; }
          loadWritesInfo();
        });
      },
      closeBatch: function () {
        var w = this.wb;
        if (this._wbTimer) { clearInterval(this._wbTimer); this._wbTimer = null; }
        if (w.open && !w.busy && w.step === "confirm") this.wdDrop(w.req.items[0]);
        this.wb = blankBatch();
      },
      wbTick: function () {
        var self = this;
        function tick() { self.wb.left = Math.max(0, Math.round((Date.parse(self.wb.req.expires_at) - Date.now()) / 1000)); }
        tick();
        this._wbTimer = setInterval(tick, 500);
      },
      wbIs: function (step) { return this.wb.step === step; },
      wbTitle: function () { return tr("writes.batch_title", { n: this.wb.items.length }); },
      wbCanConfirm: function () { return this.wbIs("confirm") && !this.wb.busy && this.wb.sure && this.wb.left > 0; },
      wbLeft: function () { return this.wb.busy ? tr("writes.state_sending") : this.wb.left > 0 ? tr("writes.expires_in", { s: this.wb.left }) : tr("writes.expired"); },
      confirmBatch: function () {
        var self = this, w = this.wb;
        if (!this.wbCanConfirm()) return;
        w.busy = true; w.error = "";
        call("POST", "/api/v1/writes/batch/" + enc(w.req.batch_id) + "/confirm", { body: { token: w.req.token, values: w.items.map(function (i) { return i.value; }) } }).then(function (r) {
          if (self.wb !== w) { changed(); loadWritesInfo(); return; }
          w.req = r; w.busy = false; self.wbDone();
        }).catch(function (e) { if (self.wb === w) { w.busy = false; w.step = "refused"; w.error = self.wdFail(e); } loadWritesInfo(); });
      },
      wbDone: function () {
        this.wb.step = "result";
        if (this._wbTimer) { clearInterval(this._wbTimer); this._wbTimer = null; }
        if (this.wb.req.state === "written" && this.wb.done) this.wb.done();
        changed(); loadWritesInfo();
      },
      // one line for each value: the tag, what it is, what it becomes, and how it went
      wbRows: function () {
        var w = this.wb, self = this;
        return w.items.map(function (i, n) {
          var units = i.conf.scale ? " " + i.conf.scale.units : "", r = w.req && w.req.items[n], how = "", good = true, p = r && r.preview;
          if (w.step === "result") { good = r.state === "written"; how = tr("writes.state_" + r.state) + self.wbWhy(r.result); }
          else if (w.step === "refused" && w.said[n]) { good = !w.said[n].reason; how = good ? tr("writes.batch_ready") : w.said[n].message + " (" + w.said[n].reason + ")"; }
          return { key: i.device + "#" + i.tag, tag: i.tag, device: i.device, current: p && p.current ? named(i.conf, p.current.value) + units : i.current, value: named(i.conf, i.value) + units, how: how, good: good };
        });
      },
      wbWhy: function (x) {
        if (!x) return "";
        if (x.message || x.note) return ": " + (x.message || x.note);
        return x.outcome && x.outcome !== "written" && x.wire_status ? ": " + x.wire_status : "";
      },
      wbHow: function () { return this.wbIs("result") || (this.wbIs("refused") && this.wb.said.length > 0); },
      wbSummary: function () {
        var r = this.wb.req, n = this.wb.items.length;
        if (!this.wbIs("result")) return "";
        return r.state === "written" ? tr("writes.batch_written", { n: n }) : tr("writes.batch_stopped", { done: r.written, n: n });
      },
      wbGood: function () { return this.wbIs("result") && this.wb.req.state === "written"; },

      // ---- the writes panel: state of the write path, requests waiting for a second person, the stop switch
      wpAllowed: function () { return ui.maySomewhere("plc.write") || ui.maySomewhere("plc.approve") || ui.mayAll("plc.maintain"); },
      openWrites: function () {
        this.wp = Object.assign(blankRequests(), { open: true, loading: true });
        this.wpLoad(); this.startWp();
        focusDialog("ws-wpdlg");
      },
      startWp: function () { var self = this; if (this._wpStop) this._wpStop(); this._wpStop = poll(function () { return self.wpLoad(); }, 3000); },
      closeWrites: function () { if (this._wpStop) { this._wpStop(); this._wpStop = null; } this.wp = blankRequests(); },
      wpLoad: function () {
        var self = this;
        return loadWritesInfo().then(function (w) {
          if (!w || !w.built || !self.wpAllowed()) { self.wp.loading = false; self.wp.items = []; return null; }
          return call("GET", "/api/v1/writes").then(function (r) { self.wp.items = r.items || []; self.wp.loading = false; self.wp.error = ""; });
        }).catch(function (e) { self.wp.loading = false; self.wp.error = self.wdFail(e); });
      },
      wpStatusLines: function () {
        var w = Alpine.store("app").writes;
        if (!w || !w.built) return [tr("writes.not_built_long")];
        var out = [tr("writes.panel_state", { state: tr(!w.enabled ? "writes.state_off" : w.kill_switch ? "writes.state_stopped" : "writes.state_on") })];
        if (w.kill_switch) out.push(tr("writes.stopped_long"));
        out.push(tr("writes.panel_interfaces", { list: (w.interfaces || []).join(", ") || "—" }));
        var c = w.counters || {};
        out.push(tr("writes.panel_counters", { requests: c.requests || 0, written: c.written || 0, refused: c.refused || 0, unknown: c.unknown || 0, failed: c.failed || 0 }));
        if (!w.audit_available) out.push(tr("writes.audit_missing"));
        (w.maintenance_windows || []).forEach(function (m) { out.push(tr("writes.window", { device: m.device, until: m.until, by: m.opened_by, reason: m.reason })); });
        return out;
      },
      wpBuilt: function () { var w = Alpine.store("app").writes; return !!(w && w.built); },
      wpWaiting: function () { return this.wp.items.filter(function (r) { return r.state === "pending"; }); },
      wpRecent: function () { return this.wp.items.filter(function (r) { return r.state !== "pending" && r.state !== "previewed"; }).slice(0, 8); },
      wpValue: function (r) { var p = r.preview; return p ? this.fmtWrite(p.requested) + (p.units ? " " + p.units : "") : "—"; },
      wpMine: function (r) { return r.requested_by === Alpine.store("app").name; },
      wpSelected: function () { var id = this.wp.sel, f = this.wp.items.filter(function (r) { return r.request_id === id; }); return f[0] || null; },
      wpPick: function (r) { this.wp.sel = r.request_id; this.wp.note = ""; this.wp.error = ""; },
      wpSelRows: function () {
        var r = this.wpSelected();
        if (!r) return [];
        var self = this, rows = [], p = r.preview || {}, cur = p.current || {};
        rows.push([tr("writes.row_device"), r.device]);
        rows.push([tr("writes.row_tag"), r.tag + (p.address ? " (" + p.address + ")" : "")]);
        rows.push([tr("writes.row_by"), r.requested_by]);
        rows.push([tr("writes.row_current"), self.fmtWrite(cur.value) + (p.units ? " " + p.units : "") + " · " + (cur.quality || "")]);
        rows.push([tr("writes.row_requested"), self.wpValue(r)]);
        rows.push([tr("writes.row_expires"), r.expires_at || "—"]);
        return rows;
      },
      wpCanApprove: function (r) { return !this.wp.busy && !!r && r.state === "pending" && !this.wpMine(r) && ui.may("plc.approve", r.device.split("/")[0]); },
      wpCanCancel: function (r) { return !this.wp.busy && !!r && (r.state === "pending") && (this.wpMine(r) || ui.may("plc.maintain")); },
      wpApprove: function () {
        var self = this, r = this.wpSelected();
        if (!this.wpCanApprove(r)) return;
        this.wp.busy = true; this.wp.error = ""; this.wp.note = "";
        call("POST", "/api/v1/writes/" + enc(r.request_id) + "/approve").then(function (res) {
          self.wp.busy = false; self.wp.note = tr("writes.approve_done", { state: tr("writes.state_" + res.state) }); self.wpLoad(); changed();
        }).catch(function (e) { self.wp.busy = false; self.wp.error = self.wdFail(e); self.wpLoad(); });
      },
      wpCancel: function () {
        var self = this, r = this.wpSelected();
        if (!this.wpCanCancel(r)) return;
        this.wp.busy = true; this.wp.error = ""; this.wp.note = "";
        call("POST", "/api/v1/writes/" + enc(r.request_id) + "/cancel").then(function () {
          self.wp.busy = false; self.wp.note = tr("writes.cancel_done"); self.wp.sel = ""; self.wpLoad();
        }).catch(function (e) { self.wp.busy = false; self.wp.error = self.wdFail(e); self.wpLoad(); });
      },
      wpCanStop: function () { var w = Alpine.store("app").writes; return !!(w && w.built && w.enabled && !w.kill_switch && this.wpAllowed()); },
      wpAskStop: function () { this.wp.kill = true; this.wp.reason = ""; },
      wpStop: function () {
        var self = this;
        this.wp.busy = true; this.wp.error = "";
        call("POST", "/api/v1/writes/off", { body: { reason: String(this.wp.reason || "").trim() || tr("writes.stop_default_reason") } }).then(function (r) {
          self.wp.busy = false; self.wp.kill = false; self.wp.note = tr("writes.stop_done", { n: r.cancelled || 0 });
          if (r.persistent === false) self.wp.warn = tr("writes.stop_until_restart");
          self.wpLoad(); changed();
        }).catch(function (e) { self.wp.busy = false; self.wp.error = self.wdFail(e); });
      },

      // ---- the rules of a tag, and which values (`writes.grant`, with `writes.manage_grants: api`)
      openGrant: function (device, tag) {
        var self = this;
        this.gr = Object.assign(blankGrant(), { open: true, device: device, tag: tag, find: tag, loading: true });
        focusDialog("wr-grant");
        var drivers = (Alpine.store("app").writes || {}).drivers || [];
        Promise.all([call("GET", "/api/v1/devices"), call("GET", "/api/v1/roles")]).then(function (both) {
          var r = both[0];
          // a role that may neither ask nor approve has no use in a grant
          known = both[1].roles.filter(function (x) { return x.permissions.indexOf("plc.write") !== -1 || x.permissions.indexOf("plc.approve") !== -1; });
          self.gr.devices = r.devices.filter(function (d) { return drivers.indexOf(d.driver) !== -1; }).map(function (d) { return d.id; });
          self.gr.loading = false;
          if (self.gr.device) return self.grLoad();
          return null;
        }).catch(function (e) { self.gr.loading = false; self.gr.error = e.message; });
      },
      closeGrant: function () { this.gr = blankGrant(); },
      grTitle: function () { return this.gr.conf ? tr("writes.grant_title", { tag: this.gr.tag, device: this.gr.device }) : tr("writes.grant_add"); },
      grNone: function () { return !this.gr.loading && !this.gr.error && !this.gr.devices.length; },
      // the tags of the device as the project has them
      grLoad: function () {
        var self = this, id = this.gr.device;
        this.gr.conf = null; this.gr.tags = []; this.gr.error = "";
        if (!id) return Promise.resolve();
        return call("GET", "/api/v1/devices/" + encId(id)).then(function (r) {
          var g = self.gr, w = r.device.writes || {};
          if (g.device !== id) return;
          g.tags = r.device.tags; g.revision = r.revision;
          g.on = g.wasOn = !!w.enabled;
          g.pinned = !w.enabled ? "" : typeof w.identity === "string" ? tr("writes.grant_not_pinned") : tr("writes.grant_pinned", { list: Object.keys(w.identity || {}).map(function (k) { return k + ": " + w.identity[k]; }).join(", ") });
          if (g.tag) self.grPick(g.tag);
        }).catch(function (e) { self.gr.error = e.message; });
      },
      grDevice: function () { this.gr.tag = ""; this.gr.find = ""; this.grLoad(); },
      grFound: function () {
        var q = this.gr.find.trim().toLowerCase();
        return this.gr.tags.filter(function (t) { return t.enabled !== false && t.name.toLowerCase().indexOf(q) !== -1; }).slice(0, FOUND);
      },
      grChoosing: function () { return !this.gr.conf && !!this.gr.device && this.gr.tags.length > 0; },
      grPick: function (name) {
        var g = this.gr, t = g.tags.filter(function (x) { return x.name === name; })[0];
        if (!t) { g.error = tr("writes.grant_no_tag", { tag: name }); return; }
        var w = t.write || {}, given = !!t.write, label = function (v) { return labelOf(t, v); };
        g.tag = name; g.conf = t; g.had = given; g.old = w; g.error = "";
        g.roles = known.map(function (x) { return { name: x.name, hint: x.description, on: given ? w.roles.indexOf(x.name) !== -1 : x.built_in }; });
        // one that has been deleted, or that a copy of the project from another node brought
        (w.roles || []).forEach(function (r) { if (!g.roles.some(function (x) { return x.name === r; })) g.roles.push({ name: r, hint: tr("writes.grant_role_gone"), on: true }); });
        // clients of the OPC UA server: when the node lets them write, or this tag already does
        var from = given ? w.interfaces || [] : ["rest"], ua = ((Alpine.store("app").writes || {}).interfaces || []).concat(from).indexOf("opcua_server") !== -1;
        g.ways = !ua ? [] : [["rest", tr("writes.grant_way_rest")], ["opcua_server", tr("writes.grant_way_opcua")]].map(function (x) { return { name: x[0], label: x[1], on: from.indexOf(x[0]) !== -1 }; });
        g.confirm = w.confirm || "single";
        g.only = !!(w.allowed && w.allowed.length);
        g.rows = t.dtype === "bool" ? [true, false].map(function (b) { return { value: String(b), label: label(b) }; })
          : (w.allowed || []).map(function (v) { return { value: String(v), label: label(v) }; });
        ["min", "max"].forEach(function (k) { g[k] = w[k] === null || w[k] === undefined ? "" : String(w[k]); });
        g.step = w.max_step ? String(w.max_step) : "";
        g.length = w.max_length ? String(w.max_length) : "";
        g.interlocks = (w.interlocks || []).join("\n");
        g.perMinute = String(w.max_per_minute || 6);
        g.maintenance = !!w.maintenance_only;
        g.readBack = w.read_back !== false;
      },
      grIs: function (kind) {
        var c = this.gr.conf;
        if (!c) return false;
        return kind === "bool" ? c.dtype === "bool" : kind === "string" ? c.dtype === "string" : isNumber(c.dtype);
      },
      grUnits: function () { var c = this.gr.conf; return c && c.scale && c.scale.units ? c.scale.units : ""; },
      grList: function () { return !!this.gr.conf && (this.grIs("bool") || this.gr.only); },
      grOverUa: function () { return this.gr.ways.some(function (x) { return x.on && x.name === "opcua_server"; }); },
      grRange: function () { return this.grIs("number") && !this.gr.only; },
      grLength: function () { return this.grIs("string") && !this.gr.only; },
      grOnly: function () { if (this.gr.only && !this.gr.rows.length) { this.grAddRow(); this.grAddRow(); } },
      grAddRow: function () { this.gr.rows.push({ value: "", label: "" }); },
      grDropRow: function (i) { this.gr.rows.splice(i, 1); },

      // --- the switch of the device
      grTurned: function () {
        var g = this.gr, self = this, id = g.device, away = true;
        if (!g.on || g.wasOn || g.pin.length || g.reading) return;
        g.reading = true; g.pinNote = "";
        call("GET", "/api/v1/devices/" + encId(id) + "/identity").then(function (r) {
          var seen = r.identity || {};
          away = !r.connected;
          self.gr.pin = Object.keys(seen).filter(function (k) { return LASTING.indexOf(k) !== -1 && seen[k] !== null && seen[k] !== ""; })
            .map(function (k) { return { key: k, value: seen[k], on: true }; });
        }).catch(function () { /* the note tells */ }).then(function () {
          self.gr.reading = false;
          if (!self.gr.pin.length) self.gr.pinNote = away ? tr("writes.grant_away") : tr("writes.grant_no_identity");
        });
      },
      grPinning: function () { return this.gr.on && !this.gr.wasOn; },
      grOff: function () { return !!this.gr.conf && !this.gr.on; },
      pinText: function (p) { return p.key + ": " + shown(p.value); },
      grIdentity: function () {
        var out = {};
        this.gr.pin.forEach(function (p) { if (p.on) out[p.key] = p.value; });
        return Object.keys(out).length ? out : "none";
      },

      // The grant as the engine takes it. What this dialog does not show stays as it was. Throws what is wrong.
      grBody: function () {
        var g = this.gr, dtype = g.conf.dtype, rows = [], self = this;
        var out = Object.assign({}, g.old, { roles: [], confirm: g.confirm, maintenance_only: g.maintenance, read_back: g.readBack });
        ["min", "max", "max_step", "max_length", "allowed", "labels"].forEach(function (k) { delete out[k]; });
        Object.keys(out).forEach(function (k) { if (out[k] === null) delete out[k]; });
        if (!g.had) out.interfaces = ["rest"];
        if (g.ways.length) out.interfaces = g.ways.filter(function (x) { return x.on; }).map(function (x) { return x.name; });
        if (!out.interfaces.length) throw new Error(tr("writes.grant_no_way"));
        out.roles = g.roles.filter(function (r) { return r.on; }).map(function (r) { return r.name; });
        if (!out.roles.length) throw new Error(tr("writes.grant_no_role"));
        out.max_per_minute = number(g.perMinute, tr("writes.grant_per_minute"));
        out.interlocks = g.interlocks.split("\n").map(function (l) { return l.trim(); }).filter(Boolean);
        if (this.grList()) {
          rows = g.rows.filter(function (r) { return self.grIs("bool") || String(r.value).trim() !== ""; }).map(function (r) {
            var text = String(r.value), value = dtype === "bool" ? text === "true" : dtype === "string" ? text : number(text, tr("writes.value"));
            return { value: value, label: String(r.label).trim() };
          });
          if (!rows.length) throw new Error(tr("writes.grant_no_values"));
          if (dtype !== "bool") out.allowed = rows.map(function (r) { return r.value; });
          var names = rows.filter(function (r) { return r.label; });
          if (names.length) out.labels = names;
          if (isNumber(dtype)) { out.min = Math.min.apply(null, out.allowed); out.max = Math.max.apply(null, out.allowed); }
        } else if (isNumber(dtype)) {
          out.min = number(g.min, tr("writes.grant_min")); out.max = number(g.max, tr("writes.grant_max"));
          // names of single values, which a file can have without a list of what is allowed
          if (g.old.labels) out.labels = g.old.labels.filter(function (l) { return l.value >= out.min && l.value <= out.max; });
        } else out.max_length = number(g.length, tr("writes.grant_length"));
        if (isNumber(dtype) && String(g.step).trim()) out.max_step = number(g.step, tr("writes.grant_step"));
        return out;
      },
      grCanSave: function () { return !!this.gr.conf && !this.gr.busy && !this.gr.reading; },
      grSave: function () {
        var body, g = this.gr, path = "/api/v1/devices/" + encId(g.device), self = this;
        if (!this.grCanSave()) return;
        g.error = "";
        try { body = this.grBody(); } catch (e) { g.error = e.message; return; }
        this.grSend(function () {
          // the tag first: a grant that is refused must not leave the PLC switched on for nothing
          return call("PUT", path + "/write-grants/" + enc(g.tag), { body: body, rev: g.revision }).then(function (r) {
            self.gr.revision = r.revision; self.gr.had = true;
            if (g.on === g.wasOn) return r;
            return g.on ? call("PUT", path + "/writes", { body: { enabled: true, identity: self.grIdentity() }, rev: r.revision })
              : call("DELETE", path + "/writes", { rev: r.revision });
          });
        }, tr("writes.grant_saved", { tag: g.tag }));
      },
      grRemove: function () {
        var g = this.gr, path = "/api/v1/devices/" + encId(g.device) + "/write-grants/" + enc(g.tag);
        if (g.busy) return;
        this.grSend(function () { return call("DELETE", path, { rev: g.revision }); }, tr("writes.grant_removed", { tag: g.tag }));
      },
      // Make the change, and load it when nothing else of the project waits to be loaded: that is for the person to decide.
      grSend: function (send, done) {
        var self = this, waits = false;
        this.gr.busy = true; this.gr.error = "";
        call("GET", "/api/v1/project/pending").then(function (p) {
          waits = !!p.pending_reload || !ui.may("node.operate");
          return send();
        }).then(function () {
          return waits ? null : call("POST", "/api/v1/reload");
        }).then(function () {
          self.closeGrant();
          ui.shellFlash(done + (waits ? " " + tr("writes.grant_reload") : ""), "ok");
          changed(); loadWritesInfo();
        }).catch(function (e) {
          self.gr.busy = false;
          self.gr.error = e.status === 412 ? tr("writes.grant_changed") : e.message;
          changed();
        });
      },
      grMayRemove: function () { return this.gr.had && ui.may("writes.grant"); }
    };
  };
})();
