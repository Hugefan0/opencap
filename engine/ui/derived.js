// Derived tags in the Configuration window (docs/spec/derived-tags.md): the "Derived Tags" branch of the project tree, its
// table, and the tag dialog with the expression editor, the input picker, the live preview and the error list.
// This file is a mixin of the tree view (`treeView`): app.js calls `window.opentagMixins.derived(ui)` with the helpers it
// owns (`ui`) and merges what comes back into the view, so everything here is a method or state of the tree.
(function () {
  "use strict";
  var DTYPES = ["float64", "float32", "int32", "uint32", "int16", "uint16", "int64", "uint64", "int8", "uint8", "bool", "string"];
  var ID = /^[a-z0-9-]+$/;
  var NAME = /^[A-Za-z_][A-Za-z0-9_]{0,31}$/;
  var PERS = ["second", "minute", "hour", "day"];
  var AGGS = ["avg", "min", "max", "sum", "count", "rate"];

  function blank() {
    return { id: "", path: "Derived/Calc/", dtype: "float64", unit: "", description: "", enabled: true, kind: "expression", expression: "", script: "return a;\n",
             rate: "", per: "hour", reset: "", persist: true, aggregate: "avg", window_s: "60", window_mode: "sliding",
             quality: "propagate", trigger: "on_change", every: "1000" };
  }

  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.derived = function (ui) {
    var tr = ui.tr, call = ui.call, enc = ui.enc;
    var pvToken = 0, pvTimer = 0;

    function toForm(s) {
      var f = blank();
      f.id = s.id; f.path = s.path; f.dtype = s.dtype; f.unit = s.unit || ""; f.description = s.description || ""; f.enabled = s.enabled !== false;
      f.kind = s.kind || "expression"; f.expression = s.expression || ""; f.script = s.script || (f.kind === "script" ? "" : f.script);
      f.rate = s.rate || ""; f.per = s.per || "hour"; f.reset = s.reset || ""; f.quality = s.quality || "propagate";
      f.persist = s.persist !== false; f.aggregate = s.aggregate || "avg"; f.window_mode = s.window_mode || "sliding";
      f.window_s = s.window_ms ? String(s.window_ms / 1000) : "60";
      var t = s.trigger;
      f.trigger = t && t.kind === "interval" ? "interval" : "on_change"; f.every = t && t.every_ms ? String(t.every_ms) : "1000";
      return f;
    }

    // the form as a derived tag (JSON), or null with the errors by field
    function toSpec(f, inputs, errs) {
      var s = { id: f.id.trim(), path: f.path.trim(), dtype: f.dtype, enabled: !!f.enabled, kind: f.kind, inputs: {} };
      if (!s.id) errs.id = tr("derived.need_id"); else if (s.id.length > 40 || !ID.test(s.id)) errs.id = tr("derived.bad_id");
      if (s.path.split("/").length < 3 || s.path.split("/").some(function (p) { return !p; })) errs.path = tr("derived.bad_path");
      if (f.unit.trim()) s.unit = f.unit.trim();
      if (f.description.trim()) s.description = f.description.trim();
      var seen = {};
      inputs.forEach(function (r, i) {
        var n = r.name.trim(), p = r.path.trim();
        if (!n && !p) return;
        if (!NAME.test(n)) errs["inputs." + i] = tr("derived.bad_input_name");
        else if (seen[n]) errs["inputs." + i] = tr("derived.dup_input_name");
        else if (!p) errs["inputs." + i] = tr("derived.need_input_path");
        else { seen[n] = true; s.inputs[n] = p; }
      });
      if (!Object.keys(s.inputs).length && !errs["inputs.0"]) errs.inputs = tr("derived.need_input");
      if (f.kind === "expression") { s.expression = f.expression; if (!f.expression.trim()) errs.expression = tr("derived.need_expression"); }
      else if (f.kind === "script") { s.script = f.script; if (!f.script.trim()) errs.script = tr("derived.need_script"); }
      else if (f.kind === "window") {
        if (Object.keys(s.inputs).length !== 1 && !errs.inputs && !errs["inputs.0"]) errs.inputs = tr("derived.window_one_input");
        s.aggregate = f.aggregate;
        var secs = Number(f.window_s);
        if (!isFinite(secs) || secs < 1 || secs > 604800 || Math.round(secs * 1000) !== secs * 1000) errs.window_s = tr("derived.bad_window"); else s.window_ms = Math.round(secs * 1000);
        if (f.window_mode !== "sliding") s.window_mode = f.window_mode;
        if (f.aggregate === "rate") s.per = f.per;
        if (f.trigger !== "interval") errs.trigger = tr("derived.window_needs_interval");
      }
      else {
        if (!f.rate || !s.inputs[f.rate]) errs.rate = tr("derived.need_rate"); else s.rate = f.rate;
        s.per = f.per;
        if (f.reset) { if (!s.inputs[f.reset] || f.reset === f.rate) errs.reset = tr("derived.bad_reset"); else s.reset = f.reset; }
        if (!f.persist) s.persist = false;
      }
      if (f.quality !== "propagate") s.quality = f.quality;
      if (f.trigger === "interval") {
        var n2 = Number(f.every);
        if (!isFinite(n2) || Math.floor(n2) !== n2 || n2 < 50 || n2 > 86400000) errs.every = tr("derived.bad_every"); else s.trigger = { kind: "interval", every_ms: n2 };
      }
      return Object.keys(errs).length ? null : s;
    }

    // server answers: {loc: ["derived", id, field...], msg} -> by field, the rest as general text
    function serverErrors(e) {
      var fields = {}, general = [];
      if (e && e.data && Array.isArray(e.data.detail)) {
        e.data.detail.forEach(function (x) {
          var loc = (x.loc || []).map(String);
          if (loc[0] === "body") loc.shift(); else if (loc[0] === "derived") loc = loc.slice(2);
          var key = loc[0] === "inputs" && loc[1] ? "input:" + loc[1] : (loc[0] || "");
          var msg = (x.msg || "").replace(/^derived\[\d+\] \([^)]*\)\.[^:]*: /, "");
          if (key && !fields[key]) fields[key] = msg; else general.push(msg);
        });
      } else general.push(e && e.message ? e.message : String(e));
      return { fields: fields, general: general };
    }

    function where(message) {
      var m = /\(line (\d+), column (\d+)\)/.exec(message || "");
      return m ? { line: +m[1], column: +m[2] } : null;
    }

    return {
      drv: { loaded: false, list: [], revision: "", values: {}, state: { running: false, problems: [], tags: [] }, error: "", ask: "", busy: false,
             resetAsk: "", resetValue: "", resetError: "" },
      dd: { open: false, mode: "", orig: "", f: blank(), inputs: [], errors: {}, general: [], busy: false, problems: [], frameReady: false,
            pv: { busy: false, data: null, note: "" }, pick: { device: "", tag: "", name: "", tags: [], loading: false } },
      drvDtypes: DTYPES,
      drvPers: PERS,
      drvAggs: AGGS,

      drvInit: function () {
        var self = this;
        this._drvMsg = function (ev) {
          var d = ui.fromEditor(ev);
          if (!d || !self.dd.open) return;
          if (d.type === "ready") { self.dd.frameReady = true; self.drvOpenEditor(); }
          else if (d.type === "change" || d.type === "save") { if (self.dd.f.kind === "script") self.dd.f.script = d.source; else self.dd.f.expression = d.source; }
          else if (d.type === "problems") self.dd.problems = d.list || [];
        };
        window.addEventListener("message", this._drvMsg);
        this.$watch("dd.f", function () { self.drvSchedule(); });
        this.$watch("dd.inputs", function () { self.drvSchedule(); });
        this.drvLoad();
        this._drvStop = ui.poll(function () { return self.drvLoad(); }, 5000);
      },
      drvDestroy: function () {
        if (this._drvMsg) window.removeEventListener("message", this._drvMsg);
        if (this._drvStop) this._drvStop();
        clearTimeout(pvTimer);
      },

      // ---- data: the definitions, what the engine runs, the live values of the virtual devices
      drvLoad: function () {
        var self = this;
        if (ui.isLimited()) return Promise.resolve();
        return call("GET", "/api/v1/derived").then(function (r) {
          self.drv.list = r.derived || []; self.drv.revision = r.revision || ""; self.drv.loaded = true; self.drv.error = "";
          var devices = {};
          self.drv.list.forEach(function (s) { var p = s.path.split("/"); if (p.length >= 3) devices[p[0] + "/" + p[1]] = true; });
          var jobs = Object.keys(devices).map(function (id) {
            return call("GET", "/api/v1/devices/" + enc(id) + "/values").then(function (v) {
              Object.keys(v || {}).forEach(function (t) { self.drv.values[id + "/" + t] = v[t]; });
            }).catch(function () { /* the device appears after a reload */ });
          });
          jobs.push(call("GET", "/api/v1/derived/_state").then(function (s) { self.drv.state = s; }).catch(function () { /* older engine */ }));
          return Promise.all(jobs);
        }).catch(function (e) { self.drv.loaded = true; self.drv.error = e.status === 404 ? tr("derived.not_available") : e.message; });
      },
      drvMay: function () { return !!Alpine.store("app").streamsWritable; },
      drvCount: function () { return this.drv.list.length; },
      drvEngine: function (id) {
        var t = this.drv.state.tags.filter(function (x) { return x.id === id; })[0];
        return t && t.engine ? tr("derived.engine_" + t.engine) : "—";
      },
      drvProblem: function (id) { var p = this.drv.state.problems.filter(function (x) { return x.id === id; })[0]; return p ? p.message : ""; },
      drvLastError: function (id) {
        var t = this.drv.state.tags.filter(function (x) { return x.id === id; })[0];
        return t && t.last_error ? t.last_error.message : "";
      },
      drvRows: function () {
        var self = this, f = this.paneFilter.trim().toLowerCase();
        return this.drv.list.filter(function (s) { return !f || s.id.indexOf(f) !== -1 || s.path.toLowerCase().indexOf(f) !== -1; }).map(function (s) {
          var v = self.drv.values[s.path], err = self.drvProblem(s.id) || self.drvLastError(s.id);
          return { id: s.id, path: s.path, kind: tr("derived.kind_" + (s.kind || "expression")), engine: self.drvEngine(s.id), dtype: s.dtype,
                   value: v ? self.fmt(v.value) : "—", quality: v ? v.quality : "", text: s.kind === "script" ? tr("derived.script_label") : (s.expression || (s.kind === "totalizer" ? tr("derived.totalizer_of", { rate: s.inputs[s.rate] || "" }) : (s.kind === "window" ? tr("derived.window_of", { agg: tr("derived.agg_" + s.aggregate), input: Object.keys(s.inputs).map(function (k) { return s.inputs[k]; })[0] || "", secs: String((s.window_ms || 0) / 1000) }) : ""))),
                   error: err, enabled: s.enabled !== false, total: s.kind === "totalizer", href: "#/tree/advanced/" + enc(s.id) };
        });
      },
      drvEmptyText: function () {
        if (!this.drv.loaded) return "";
        if (this.drv.error) return this.drv.error;
        return this.drv.list.length ? "" : tr("derived.empty");
      },
      drvSelected: function (id) { return this.sel.kind === "advanced" && this.sel.derived === id; },
      // the rows under the Derived Tags node of the tree
      drvTreeRows: function (out, row, searching) {
        var self = this, s = this.sel, open = this.isOpen("advanced");
        out.push(row("advanced", "advanced", 0, tr("ws.advanced"), { expandable: this.drv.list.length > 0, open: open, href: "#/tree/advanced", selected: s.kind === "advanced" && !s.derived,
                                                                     hint: this.drv.list.length ? String(this.drv.list.length) : "" }));
        if (!open) return;
        this.drv.list.forEach(function (d) {
          var v = self.drv.values[d.path], name = d.path.split("/").slice(2).join("/");
          out.push(row("derived:" + d.id, "derivedtag", 1, name, { quality: v ? v.quality : "", hint: v ? self.fmt(v.value) : "", href: "#/tree/advanced/" + enc(d.id), selected: self.drvSelected(d.id), dim: d.enabled === false }));
        });
      },

      // ---- the dialog
      drvNew: function () {
        this.dd.mode = "new"; this.dd.orig = ""; this.dd.f = blank(); this.dd.inputs = [{ name: "a", path: "" }];
        this.drvOpenDialog();
      },
      drvEdit: function (id) {
        var s = this.drv.list.filter(function (x) { return x.id === id; })[0];
        if (!s) return;
        this.dd.mode = "edit"; this.dd.orig = id; this.dd.f = toForm(s);
        this.dd.inputs = Object.keys(s.inputs || {}).map(function (n) { return { name: n, path: s.inputs[n] }; });
        this.drvOpenDialog();
      },
      drvOpenDialog: function () {
        var self = this;
        this.dd.errors = {}; this.dd.general = []; this.dd.problems = []; this.dd.pv = { busy: false, data: null, note: "" }; this.dd.pick = { device: "", tag: "", name: "", tags: [], loading: false };
        this.dd.open = true;
        ui.focusDialog("drv-dlg");
        setTimeout(function () { ui.makeEditorFrame("drv-editor-host"); if (self.dd.frameReady) self.drvOpenEditor(); self.drvSchedule(); }, 0);
      },
      drvOpenEditor: function () {
        var f = this.dd.f;
        ui.toEditor({ type: "open", source: f.kind === "script" ? f.script : f.expression, dark: ui.darkNow(), mode: "derived", kind: f.kind,
                      inputs: this.dd.inputs.map(function (r) { return r.name.trim(); }).filter(Boolean) });
      },
      drvClose: function () { this.dd.open = false; clearTimeout(pvTimer); },
      drvTitle: function () { return this.dd.mode === "edit" ? tr("derived.dlg_edit", { id: this.dd.orig }) : tr("derived.dlg_new"); },
      drvIsEdit: function () { return this.dd.mode === "edit"; },
      drvIsExpr: function () { return this.dd.f.kind === "expression" || this.dd.f.kind === "script"; },
      drvIsTotal: function () { return this.dd.f.kind === "totalizer"; },
      drvIsWindow: function () { return this.dd.f.kind === "window"; },
      drvIsRate: function () { return this.dd.f.kind === "window" && this.dd.f.aggregate === "rate"; },
      // a window is evaluated on a timer (an on_change window would not age while its input stays still)
      drvKindChanged: function () { if (this.dd.f.kind === "window") this.dd.f.trigger = "interval"; this.drvOpenEditor(); },
      drvIsInterval: function () { return this.dd.f.trigger === "interval"; },
      drvErr: function (k) { return this.dd.errors[k] || ""; },
      drvInputErr: function (i) { return this.dd.errors["inputs." + i] || this.dd.errors["input:" + i] || ""; },
      drvInputNames: function () { return this.dd.inputs.map(function (r) { return r.name.trim(); }).filter(Boolean); },
      drvAddInput: function () {
        var used = this.drvInputNames(), n = "abcdefghijklmnopqrstuvwxyz".split("").filter(function (c) { return used.indexOf(c) === -1; })[0] || "x" + used.length;
        this.dd.inputs.push({ name: n, path: "" });
      },
      drvRemoveInput: function (i) { this.dd.inputs.splice(i, 1); },
      drvCanSubmit: function () { return !this.dd.busy && this.drvMay(); },
      drvOk: function () { return tr(this.dd.busy ? "derived.saving" : "derived.save"); },
      drvFormat: function () { ui.toEditor({ type: "format" }); },

      // ---- the input picker: device, then tag, then a name; the paths come from the configuration routes
      // built only while the dialog is open (D-660): its 2,000 options were rebuilt at every status refresh of the tree
      drvDevices: function () { return this.dd.open ? this.deviceList().map(function (d) { return d.id; }) : []; },
      drvPickDevice: function () {
        var self = this, p = this.dd.pick;
        p.tag = ""; p.tags = [];
        if (!p.device) return;
        p.loading = true;
        var derived = this.drv.list.filter(function (s) { return s.path.indexOf(p.device + "/") === 0; });
        call("GET", "/api/v1/devices/" + enc(p.device) + "/tags").then(function (r) {
          var items = Array.isArray(r) ? r : (r.tags || r.items || []);
          p.tags = items.map(function (t) { return typeof t === "string" ? t : t.name; }).filter(Boolean).slice(0, 2000);
          p.loading = false;
        }).catch(function () { p.tags = derived.map(function (s) { return s.path.split("/").slice(2).join("/"); }); p.loading = false; });
      },
      drvDerivedPaths: function () { return this.drv.list.filter(function (s) { return s.id !== "" ; }).map(function (s) { return s.path; }); },
      drvPickAdd: function () {
        var p = this.dd.pick;
        if (!p.device || !p.tag) return;
        var path = p.device + "/" + p.tag, used = this.drvInputNames();
        var name = p.name.trim() || "abcdefghijklmnopqrstuvwxyz".split("").filter(function (c) { return used.indexOf(c) === -1; })[0] || "x" + used.length;
        var empty = this.dd.inputs.filter(function (r) { return !r.path.trim(); })[0];
        if (empty) { empty.path = path; if (p.name.trim()) empty.name = name; } else this.dd.inputs.push({ name: name, path: path });
        p.name = "";
        this.drvOpenEditor();
      },
      drvPickDerived: function (path) {
        if (!path) return;
        var used = this.drvInputNames(), name = "abcdefghijklmnopqrstuvwxyz".split("").filter(function (c) { return used.indexOf(c) === -1; })[0] || "x" + used.length;
        this.dd.inputs.push({ name: name, path: path });
      },
      drvFunctions: function () { return "avg(a, b)  min()  max()  sum()  count()  abs()  sqrt()  pow()  round(x, 2)  floor()  ceil()  clamp(x, lo, hi)  scale(x, il, ih, ol, oh)  bit(x, n)  bits(x, lo, w)  between(x, lo, hi)  good(x)  ?:"; },

      // ---- the live preview: POST /api/v1/derived/_preview {derived}; the answer is a 200 with the findings
      drvSchedule: function () {
        var self = this;
        if (!this.dd.open) return;
        clearTimeout(pvTimer);
        pvTimer = setTimeout(function () { self.drvPreview(); }, 400);
      },
      drvPreview: function () {
        var self = this, errs = {}, spec = toSpec(this.dd.f, this.dd.inputs, errs), my = ++pvToken, pv = this.dd.pv;
        if (!spec) { pv.data = null; pv.busy = false; pv.note = tr("derived.pv_incomplete"); ui.toEditor({ type: "markers", list: [] }); return; }
        pv.busy = true;
        call("POST", "/api/v1/derived/_preview", { body: { derived: spec } }).then(function (r) {
          if (my !== pvToken) return;
          pv.busy = false; pv.data = r; pv.note = "";
          var marks = [];
          (r.errors || []).forEach(function (x) { var w = where(x.message); if (w) marks.push({ line: w.line, column: w.column, message: x.message }); });
          ui.toEditor({ type: "markers", list: marks });
        }).catch(function (e) {
          if (my !== pvToken) return;
          pv.busy = false; pv.data = null;
          pv.note = e.status === 403 ? tr("derived.pv_forbidden") : e.status === 404 || e.status === 405 ? tr("derived.pv_unavailable") : e.message;
        });
      },
      drvPvNote: function () { return this.dd.pv.busy && !this.dd.pv.data ? tr("derived.pv_busy") : this.dd.pv.note; },
      drvPvEngine: function () { var d = this.dd.pv.data; return d && d.engine ? tr("derived.engine_" + d.engine) : ""; },
      drvPvResult: function () {
        var d = this.dd.pv.data, r = d && d.result;
        if (!r) return "";
        return r.error ? "" : tr("derived.pv_result", { value: this.fmt(r.value), quality: r.quality });
      },
      drvPvInputs: function () {
        var self = this, d = this.dd.pv.data;
        return d && d.inputs ? d.inputs.map(function (i) { return { name: i.name, path: i.path, text: i.reading ? self.fmt(i.reading.value) + " (" + i.reading.quality + ")" : "—" }; }) : [];
      },
      // every problem in one list: the server's findings of the draft, the editor's own, the saved-form errors
      drvErrorList: function () {
        var out = [], d = this.dd.pv.data, i = 0;
        (this.dd.general || []).forEach(function (m) { out.push({ id: "g" + i++, text: m }); });
        if (d) (d.errors || []).forEach(function (x) { out.push({ id: "p" + i++, text: tr("derived.err_" + x.stage, { message: x.message }) }); });
        (this.dd.problems || []).forEach(function (p) { out.push({ id: "e" + i++, text: tr("derived.err_editor", { line: p.line, column: p.column, message: p.message }) }); });
        return out;
      },

      // ---- save and delete
      drvSubmit: function () {
        var self = this, errs = {}, spec = toSpec(this.dd.f, this.dd.inputs, errs);
        this.dd.errors = errs; this.dd.general = [];
        if (!spec) { this.dd.general = [tr("derived.fix_fields")]; return; }
        this.dd.busy = true;
        var edit = this.dd.mode === "edit", req = edit ? call("PUT", "/api/v1/derived/" + enc(this.dd.orig), { body: spec, rev: this.drv.revision }) : call("POST", "/api/v1/derived", { body: spec, rev: this.drv.revision });
        req.then(function () {
          self.dd.busy = false; self.dd.open = false; ui.shellFlash(tr(edit ? "derived.saved" : "derived.created", { id: spec.id }), "ok");
          window.dispatchEvent(new Event("opentag:changed"));
          self.drvLoad();
        }).catch(function (e) {
          self.dd.busy = false;
          if (e.status === 412 || e.status === 428) { self.dd.general = [tr("derived.stale")]; self.drvLoad(); return; }
          var r = serverErrors(e);
          self.dd.errors = r.fields; self.dd.general = r.general;
        });
      },
      // ---- reset the total of a totalizer: POST /api/v1/derived/{id}/reset-total ({} is 0, {"value": n} a preset)
      drvAskReset: function (id) { this.drv.ask = ""; this.drv.resetAsk = id; this.drv.resetValue = ""; this.drv.resetError = ""; },
      drvCancelReset: function () { this.drv.resetAsk = ""; this.drv.resetError = ""; },
      drvResetText: function () {
        var id = this.drv.resetAsk, s = this.drv.list.filter(function (x) { return x.id === id; })[0], v = s ? this.drv.values[s.path] : null;
        return tr("derived.reset_confirm", { id: id, value: v ? this.fmt(v.value) : "—" });
      },
      drvReset: function () {
        var self = this, id = this.drv.resetAsk, raw = String(this.drv.resetValue).trim(), opts = {};
        if (!id) return;
        this.drv.resetError = "";
        if (raw !== "") {
          if (!/^[-+]?(\d+\.?\d*|\.\d+)([eE][-+]?\d+)?$/.test(raw) || !isFinite(Number(raw))) { this.drv.resetError = tr("derived.reset_bad_value"); return; }
          opts.body = { value: Number(raw) };
        }
        this.drv.busy = true;
        call("POST", "/api/v1/derived/" + enc(id) + "/reset-total", opts).then(function (r) {
          self.drv.busy = false; self.drv.resetAsk = "";
          ui.shellFlash(tr("derived.reset_done", { id: id, value: self.fmt(r.value), previous: self.fmt(r.previous) }), "ok");
          self.drvLoad();
        }).catch(function (e) {
          self.drv.busy = false;
          var d = e.data && typeof e.data.detail === "string" ? e.data.detail : "";
          self.drv.resetError = e.status === 404 ? tr("derived.reset_not_running", { id: id }) : e.status === 409 ? tr("derived.reset_not_total", { id: id })
            : e.status === 422 ? tr("derived.reset_bad_value") : d || e.message;
        });
      },
      drvAsk: function (id) { this.drv.resetAsk = ""; this.drv.ask = id; },
      drvCancelAsk: function () { this.drv.ask = ""; },
      drvAskText: function () { return tr("derived.confirm_delete", { id: this.drv.ask }); },
      drvDelete: function () {
        var self = this, id = this.drv.ask;
        this.drv.busy = true;
        call("DELETE", "/api/v1/derived/" + enc(id), { rev: this.drv.revision }).then(function () {
          self.drv.busy = false; self.drv.ask = ""; ui.shellFlash(tr("derived.deleted", { id: id }), "ok");
          window.dispatchEvent(new Event("opentag:changed"));
          self.drvLoad();
        }).catch(function (e) {
          self.drv.busy = false; self.drv.ask = "";
          self.drv.error = e.status === 412 || e.status === 428 ? tr("derived.stale") : serverErrors(e).general.join(" ") || e.message;
          self.drvLoad();
        });
      }
    };
  };
})();
