/* opentag web UI: the tag browse, auto-generate, multiple-tag-generation and address-help dialogs of a device (UI-07,
 * UI-09, UI-10; D-241). A mixin of the project tree page (`treeView` in app.js), in its own file so the page file stays
 * readable. It talks only to /api/v1: GET|POST /devices/{id}/browse lists what the device offers and
 * POST /devices/{id}/tags:generate adds tags (a dry run first). Nothing here writes a PLC: browsing reads and lists.
 * Expressions in index.html stay simple (the CSP build of Alpine): everything is a method or a property here.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.browse = function (ui) {
    var call = ui.call, tr = ui.tr, encId = ui.encId, changed = ui.changed;
    var SCAN_DEPTH = 8, SCAN_LIMIT = 20000, SHOWN_ROWS = 400, TREE_ROWS = 1500, CHECK_WAIT_MS = 400, checkTimer = null;

    function blankBr() {
      return { open: false, mode: "browse", step: "pick", device: "", driver: "", loading: false, error: "", kids: {}, nodes: {}, opened: {},
               checked: {}, busy: {}, q: "", notes: [], truncated: false, unsupported: false, group: "", onDup: "skip", send: [], rows: [],
               summary: null, revision: "", working: false, names: {}, unsaved: null, onPick: null };
    }
    function blankGn() {
      return { open: false, device: "", driver: "", f: { name: "Tag{n}", start: "1", increment: "1", dtype: "int16", scan_ms: "", group: "", count: "", unit_bits: "", description: "" },
               parts: [], onDup: "skip", rows: [], summary: null, revision: "", working: false, error: "", errors: {}, previewed: false };
    }
    function blankPart(kind) { return { kind: kind || "range", text: "", from: "0", to: "9", step: "1", base: "10", width: "", seq: "" }; }
    function blankAh() { return { open: false, device: "", driver: "", address: "", dtype: "int16", result: "", resultClass: "", working: false, target: "" }; }
    // the name a tag gets from where it is in the tree: "Pump" > "Speed" is Pump.Speed; an array element and a program keep their form
    function cleanName(text) { return String(text).replace(/[\\/"]/g, "_").replace(/\s+/g, "_"); }
    function int(text) { var t = String(text).trim(); return /^-?\d+$/.test(t) ? parseInt(t, 10) : NaN; }
    function failText(e) { return e && e.message ? e.message : String(e); }

    return {
      br: blankBr(), gn: blankGn(), ah: blankAh(), tgSaid: { key: "", text: "", css: "" },

      // ---------------------------------------------------------------- what the toolbar and menus need
      brDevice: function () { return this.selDeviceId(); },
      brDriverOf: function (id) { var c = this.cfg[id]; return c && c.driver ? c.driver : ""; },
      brCanBrowse: function () {
        var id = this.brDevice(), info = id ? this.drvInfo[this.brDriverOf(id)] : null;
        return ui.may("devices.probe") && !!id && !(info && info.supports_browse === false);
      },
      brBlocked: function () {
        var id = this.brDevice();
        if (!ui.may("devices.probe")) return tr("blocked.probe");
        if (!id) return tr("ws.pick_device");
        var info = this.drvInfo[this.brDriverOf(id)];
        if (info && info.supports_browse === false) return tr("browse.driver_no_browse", { driver: info.name });
        return "";
      },
      brGenBlocked: function () { return this.canEdit() ? (this.brDevice() ? "" : tr("ws.pick_device")) : this.editBlockedText(); },

      // ---------------------------------------------------------------- browse a device (UI-09)
      openBrowse: function (auto) {
        var id = this.brDevice();
        if (!id || !ui.may("devices.probe")) return;
        var b = blankBr();
        b.open = true; b.mode = auto ? "auto" : "browse"; b.device = id; b.driver = this.brDriverOf(id);
        this.br = b;
        ui.focusDialog("ws-brdlg");
        this.ensureDriverInfo(b.driver);
        if (auto) this.brScan(); else this.brLoad("");
      },
      // the wizards browse a device that is not saved yet; what is ticked goes back to them, nothing is reviewed or written here
      openBrowseUnsaved: function (device, onPick) {
        if (!ui.may("devices.probe")) return;
        var b = blankBr();
        b.open = true; b.mode = "browse"; b.device = device.id; b.driver = device.driver; b.unsaved = device; b.onPick = onPick;
        this.br = b;
        ui.focusDialog("ws-brdlg");
        this.ensureDriverInfo(b.driver);
        this.brLoad("");
      },
      closeBrowse: function () { this.br = blankBr(); },
      brFetch: function (parent, depth, limit) {
        var b = this.br;
        if (b.unsaved) return call("POST", "/api/v1/devices/browse", { body: { device: b.unsaved, parent: parent || undefined, depth: depth, limit: limit } });
        return call("GET", this.brUrl(parent, depth, limit));
      },
      brUrl: function (parent, depth, limit) {
        var q = ["depth=" + depth, "limit=" + limit];
        if (parent) q.push("parent=" + encodeURIComponent(parent));
        return "/api/v1/devices/" + encId(this.br.device) + "/browse?" + q.join("&");
      },
      // the nodes of an answer into the tree maps; `parent` is where they were asked for
      brTake: function (r, parent) {
        var b = this.br, kids = Object.assign({}, b.kids), nodes = Object.assign({}, b.nodes);
        var fresh = {};
        (r.nodes || []).forEach(function (n) {
          nodes[n.id] = n;
          var p = n.parent || "";
          if (!fresh[p]) fresh[p] = [];
          fresh[p].push(n.id);
        });
        if (!fresh[parent || ""]) fresh[parent || ""] = [];
        Object.keys(fresh).forEach(function (p) { kids[p] = fresh[p]; });
        b.kids = kids; b.nodes = nodes;
        (r.notes || []).forEach(function (n) { if (b.notes.indexOf(n) === -1) b.notes.push(n); });
        if (r.truncated) b.truncated = true;
      },
      brFail: function (e) {
        var b = this.br;
        b.unsupported = e.status === 409;
        b.error = failText(e);
      },
      brLoad: function (parent) {
        var self = this, b = this.br;
        if (parent) { var busy = Object.assign({}, b.busy); busy[parent] = true; b.busy = busy; } else b.loading = true;
        b.error = "";
        return this.brFetch(parent, 1, 5000).then(function (r) {
          if (self.br !== b) return;
          self.brTake(r, parent);
        }).catch(function (e) { if (self.br === b) self.brFail(e); }).then(function () {
          if (self.br !== b) return;
          var busy = Object.assign({}, b.busy); delete busy[parent]; b.busy = busy; b.loading = false;
        });
      },
      // the whole address space of the device, to generate every tag (Auto-generate tags)
      brScan: function () {
        var self = this, b = this.br;
        b.loading = true; b.error = "";
        return this.brFetch("", SCAN_DEPTH, SCAN_LIMIT).then(function (r) {
          if (self.br !== b) return;
          self.brTake(r, "");
          var checked = {};
          Object.keys(b.nodes).forEach(function (id) { var n = b.nodes[id]; if (self.brSelectable(n) && !n.present) checked[id] = true; });
          b.checked = checked;
          b.loading = false;
          self.brReview();
        }).catch(function (e) { if (self.br === b) { b.loading = false; self.brFail(e); } });
      },
      brSelectable: function (n) { return !!n && n.kind === "tag" && !!n.address && !!n.dtype; },
      // a tag as tags:generate takes it; what the device says about the node becomes the tag's description
      brTagOf: function (name, address, dtype, description) {
        var t = { name: name, address: address, dtype: dtype };
        if (description) t.description = description;
        return t;
      },
      brToggleOpen: function (id) {
        var b = this.br, o = Object.assign({}, b.opened), n = b.nodes[id];
        if (!n || !n.has_children) return;
        o[id] = !o[id];
        b.opened = o;
        if (o[id] && !b.kids[id]) this.brLoad(id);
      },
      // the visible rows: the tree below the roots, open folders only (or every loaded node that matches the search)
      brRows: function () {
        var b = this.br, out = [], self = this, q = b.q.trim().toLowerCase();
        function matches(id) {
          var n = b.nodes[id];
          if (!n) return false;
          if (n.name.toLowerCase().indexOf(q) !== -1 || (n.address || "").toLowerCase().indexOf(q) !== -1) return true;
          return (b.kids[id] || []).some(matches);
        }
        function walk(ids, depth) {
          for (var i = 0; i < ids.length && out.length < TREE_ROWS; i += 1) {
            var id = ids[i], n = b.nodes[id];
            if (!n || (q && !matches(id))) continue;
            var open = !!b.opened[id] || (!!q && !!(b.kids[id] || []).length);
            out.push({ id: id, node: n, depth: depth, open: open });
            if (open && b.kids[id]) walk(b.kids[id], depth + 1);
          }
        }
        walk(b.kids[""] || [], 0);
        return out;
      },
      brIndent: function (r) { return "ws-ind ws-ind-" + Math.min(r.depth, 8); },
      brRowClass: function (r) { return "br-row" + (this.brIsChecked(r.node) === 1 ? " on" : ""); },
      brChevron: function (r) { return r.node.has_children ? (r.open ? "▾" : "▸") : ""; },
      brBusy: function (r) { return !!this.br.busy[r.id]; },
      // the selectable tags at or below a node, among the nodes loaded
      brLeaves: function (id) {
        var b = this.br, out = [], self = this;
        (function walk(i) {
          var n = b.nodes[i];
          if (!n) return;
          if (self.brSelectable(n)) out.push(i);
          (b.kids[i] || []).forEach(walk);
        })(id);
        return out;
      },
      // 1 all, 2 some, 0 none
      brIsChecked: function (n) {
        var leaves = this.brLeaves(n.id), on = 0, b = this.br;
        if (!leaves.length) return 0;
        leaves.forEach(function (i) { if (b.checked[i]) on += 1; });
        return on === 0 ? 0 : (on === leaves.length ? 1 : 2);
      },
      brAria: function (r) { var c = this.brIsChecked(r.node); return c === 1 ? "true" : (c === 2 ? "mixed" : "false"); },
      brExpanded: function (r) { return r.node.has_children ? (r.open ? "true" : "false") : null; },
      brGlyph: function (r) { var c = this.brIsChecked(r.node); return c === 1 ? "☑" : (c === 2 ? "▣" : "☐"); },
      brCanCheck: function (r) { return this.brSelectable(r.node) || (r.node.kind === "folder" && !!r.node.has_children); },
      brCheck: function (id) {
        var self = this, b = this.br, n = b.nodes[id];
        if (!n) return;
        // a folder whose children are not loaded yet: load the branch, then take it whole
        if (n.kind === "folder" && n.has_children && !b.kids[id]) {
          var busy = Object.assign({}, b.busy); busy[id] = true; b.busy = busy;
          this.brFetch(id, SCAN_DEPTH, SCAN_LIMIT).then(function (r) {
            if (self.br !== b) return;
            self.brTake(r, id);
            var o = Object.assign({}, b.opened); o[id] = true; b.opened = o;
            self.brMark(id, true);
          }).catch(function (e) { if (self.br === b) self.brFail(e); }).then(function () {
            if (self.br !== b) return;
            var bz = Object.assign({}, b.busy); delete bz[id]; b.busy = bz;
          });
          return;
        }
        this.brMark(id, this.brIsChecked(n) !== 1);
      },
      brMark: function (id, on) {
        var b = this.br, c = Object.assign({}, b.checked);
        this.brLeaves(id).forEach(function (i) { if (on) c[i] = true; else delete c[i]; });
        b.checked = c;
      },
      brCheckedIds: function () {
        var b = this.br;
        return Object.keys(b.checked).filter(function (i) { return b.checked[i] && b.nodes[i]; }).sort(function (x, y) {
          return b.nodes[x].id < b.nodes[y].id ? -1 : 1;
        });
      },
      brCount: function () { return this.brCheckedIds().length; },
      brCountText: function () { return tr("browse.n_selected", { n: this.brCount() }); },
      brAll: function () {
        var self = this, b = this.br, c = {};
        Object.keys(b.nodes).forEach(function (i) { if (self.brSelectable(b.nodes[i])) c[i] = true; });
        b.checked = c;
      },
      brNone: function () { this.br.checked = {}; },
      // Pump > Speed is "Pump.Speed", Levels > [2] is "Levels[2]", Program:Main > Count is "Main.Count"
      brSuggest: function (id) {
        var b = this.br, parts = [], cur = b.nodes[id], guard = 0;
        while (cur && guard < 40) {
          parts.unshift(cur.name);
          cur = cur.parent ? b.nodes[cur.parent] : null;
          guard += 1;
        }
        var out = "";
        parts.forEach(function (p) {
          var q = p.replace(/^Program:/, "");
          out += (out && q.charAt(0) !== "[" ? "." : "") + q;
        });
        return cleanName(out);
      },
      brNameOf: function (id) { var n = this.br.names[id]; return n === undefined ? this.brSuggest(id) : n; },
      // pick -> review: the dry run of tags:generate for the ticked tags
      brReview: function () {
        var self = this, b = this.br, ids = this.brCheckedIds();
        if (!ids.length) return;
        if (b.unsaved) {      // a wizard asked: hand the tags back (it checks them with the whole device on Finish)
          var picked = ids.map(function (i) { var n = b.nodes[i]; return self.brTagOf(self.brSuggest(i), n.address, n.dtype, n.description); });
          var back = b.onPick;
          this.closeBrowse();
          if (back) back(picked);
          return;
        }
        b.send = ids.map(function (i) { var n = b.nodes[i]; return { id: i, name: self.brNameOf(i), address: n.address, dtype: n.dtype, description: n.description }; });
        b.step = "review"; b.error = "";
        return this.brPreview();
      },
      brPreview: function () {
        var self = this, b = this.br;
        b.working = true; b.error = "";
        var body = { tags: b.send.map(function (s) { return self.brTagOf(s.name, s.address, s.dtype, s.description); }), on_duplicate: b.onDup, dry_run: true };
        if (b.group.trim()) body.group = b.group.trim();
        return call("POST", "/api/v1/devices/" + encId(b.device) + "/tags:generate", { body: body }).then(function (r) {
          if (self.br !== b) return;
          b.summary = r.summary; b.revision = r.revision; b.rows = r.tags || [];
          b.truncated = b.truncated || !!r.truncated;
        }).catch(function (e) { if (self.br === b) { b.summary = null; b.rows = []; b.error = failText(e); } }).then(function () { if (self.br === b) b.working = false; });
      },
      brRenamed: function (s) { this.br.names[s.id] = s.name; },
      brBack: function () { this.br.step = "pick"; this.br.error = ""; },
      brReviewRows: function () {
        var b = this.br, rows = b.rows || [], out = [];
        for (var i = 0; i < b.send.length && out.length < SHOWN_ROWS; i += 1) {
          // the server lists the tags in the order they were sent (the group prefix is added to every name)
          out.push({ s: b.send[i], row: rows[i] || null });
        }
        return out;
      },
      brRowStatus: function (x) { return x.row ? tr("browse.status_" + x.row.status) : ""; },
      brRowClass2: function (x) { return x.row ? "badge st-" + x.row.status : "badge"; },
      brRowReason: function (x) { return x.row && x.row.reason ? x.row.reason : ""; },
      brMoreRows: function () { var n = this.br.send.length - SHOWN_ROWS; return n > 0 ? tr("browse.more_rows", { n: n }) : ""; },
      brSummaryText: function () {
        var s = this.br.summary;
        if (!s) return "";
        return tr("browse.summary", { generated: s.generated, new: s.new, replace: s.replace, duplicate: s.duplicate, invalid: s.invalid });
      },
      brWillAdd: function () { var s = this.br.summary; return s ? s.new + s.replace : 0; },
      brCanApply: function () { return this.canEdit() && !this.br.working && this.brWillAdd() > 0 && !!this.br.revision; },
      brApplyText: function () { return tr("browse.add_n", { n: this.brWillAdd() }); },
      brApply: function () {
        var self = this, b = this.br;
        if (!this.brCanApply()) return;
        b.working = true; b.error = "";
        var body = { tags: b.send.map(function (s) { return self.brTagOf(s.name, s.address, s.dtype, s.description); }), on_duplicate: b.onDup, dry_run: false };
        if (b.group.trim()) body.group = b.group.trim();
        return call("POST", "/api/v1/devices/" + encId(b.device) + "/tags:generate", { body: body, rev: b.revision }).then(function (r) {
          var d = r.data || {}, n = (d.added || []).length + (d.replaced || []).length;
          self.closeBrowse(); changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
          self.say(tr("browse.added", { n: n, device: b.device }));
        }).catch(function (e) {
          if (self.br !== b) return;
          b.working = false; b.error = failText(e);
          if (e.status === 412 || e.status === 428) { self.refreshAll(); self.brPreview(); }
        });
      },
      brTitle: function () { return tr(this.br.unsaved ? "browse.title_unsaved" : (this.br.mode === "auto" ? "browse.auto_title" : "browse.title"), { device: this.br.device }); },
      brIntro: function () { return tr(this.br.unsaved ? "browse.intro_unsaved" : (this.br.mode === "auto" ? "browse.auto_intro" : "browse.intro")); },
      brPicking: function () { return this.br.step === "pick" && !this.br.unsupported; },
      brReviewing: function () { return this.br.step === "review"; },
      brNotes: function () { return this.br.notes.concat(this.br.truncated ? [tr("browse.truncated")] : []); },
      brEmpty: function () { return this.br.step === "pick" && !this.br.loading && !this.br.error && !(this.br.kids[""] || []).length; },
      brFilterShown: function () { return Object.keys(this.br.nodes).length > 12; },

      // ---------------------------------------------------------------- generate many tags from a pattern (UI-10, TAG-09)
      openGenerate: function () {
        var id = this.brDevice();
        if (!id || !this.canEdit()) return;
        var g = blankGn();
        g.open = true; g.device = id; g.driver = this.brDriverOf(id);
        g.parts = [blankPart("text"), blankPart("range")];
        g.f.dtype = (this.drvInfo[g.driver] && this.drvInfo[g.driver].dtypes && this.drvInfo[g.driver].dtypes[0]) || "int16";
        this.gn = g;
        ui.focusDialog("ws-gndlg");
        this.ensureDriverInfo(g.driver);
      },
      closeGenerate: function () { this.gn = blankGn(); },
      gnDtypes: function () { var i = this.drvInfo[this.gn.driver]; return i && i.dtypes && i.dtypes.length ? i.dtypes : ["bool", "int16", "uint16", "int32", "uint32", "int64", "uint64", "float32", "float64", "string"]; },
      gnAddPart: function (kind) { this.gn.parts.push(blankPart(kind)); this.gnChanged(); },
      gnDelPart: function (i) { if (this.gn.parts.length > 1) { this.gn.parts.splice(i, 1); this.gnChanged(); } },
      gnChanged: function () { this.gn.previewed = false; this.gn.rows = []; this.gn.summary = null; },
      gnIs: function (p, kind) { return p.kind === kind; },
      gnErr: function (k) { return this.gn.errors[k] || ""; },
      gnPartErr: function (i) { return this.gn.errors["part." + i] || ""; },
      // the template of the form, or null with the errors by field
      gnTemplate: function () {
        var g = this.gn, f = g.f, errs = {}, t = { name: f.name.trim(), dtype: f.dtype, address: [] };
        if (!t.name) errs.name = tr("gen.need_name");
        var start = int(f.start), inc = int(f.increment);
        if (isNaN(start)) errs.start = tr("gen.need_number"); else t.start = start;
        if (isNaN(inc)) errs.increment = tr("gen.need_number"); else t.increment = inc;
        if (f.scan_ms.trim()) { var sc = int(f.scan_ms); if (isNaN(sc) || sc < 1) errs.scan_ms = tr("gen.need_number"); else t.scan_ms = sc; }
        if (f.count.trim()) { var c = int(f.count); if (isNaN(c) || c < 1) errs.count = tr("gen.need_number"); else t.count = c; }
        if (f.unit_bits.trim()) { var u = int(f.unit_bits); if (isNaN(u) || u < 1) errs.unit_bits = tr("gen.need_number"); else t.unit_bits = u; }
        if (f.group.trim()) t.group = f.group.trim();
        if (f.description.trim()) t.description = f.description.trim();
        g.parts.forEach(function (p, i) {
          if (p.kind === "text") { if (p.text !== "") t.address.push({ text: p.text }); }
          else if (p.kind === "sequence") {
            var items = p.seq.split(/\r?\n|,/).map(function (x) { return x.trim(); }).filter(function (x) { return x; });
            if (!items.length) errs["part." + i] = tr("gen.need_items"); else t.address.push({ sequence: items });
          } else {
            var from = int(p.from), to = int(p.to), step = p.step.trim().toLowerCase() === "auto" ? "auto" : int(p.step);
            if (isNaN(from) || isNaN(to) || (step !== "auto" && isNaN(step))) errs["part." + i] = tr("gen.need_range");
            else {
              var r = { from: from, to: to, step: step, base: parseInt(p.base, 10) };
              if (p.width.trim()) { var w = int(p.width); if (isNaN(w) || w < 0) errs["part." + i] = tr("gen.need_range"); else r.width = w; }
              t.address.push({ range: r });
            }
          }
        });
        if (!t.address.length && !errs["part.0"]) errs.address = tr("gen.need_address");
        g.errors = errs;
        return Object.keys(errs).length ? null : t;
      },
      gnBody: function (t, dry) {
        var body = { template: t, on_duplicate: this.gn.onDup, dry_run: dry };
        return body;
      },
      gnFail: function (e) {
        var g = this.gn;
        g.working = false;
        if (e.status === 422 && e.data && Array.isArray(e.data.detail)) {
          g.error = e.data.detail.map(function (x) { return x.msg; }).join(" ");
        } else g.error = failText(e);
        g.rows = []; g.summary = null; g.previewed = false;
      },
      gnPreview: function () {
        var self = this, g = this.gn, t = this.gnTemplate();
        g.error = "";
        if (!t) return;
        g.working = true;
        return call("POST", "/api/v1/devices/" + encId(g.device) + "/tags:generate", { body: this.gnBody(t, true) }).then(function (r) {
          if (self.gn !== g) return;
          g.rows = r.tags || []; g.summary = r.summary; g.revision = r.revision; g.previewed = true; g.working = false;
        }).catch(function (e) { if (self.gn === g) self.gnFail(e); });
      },
      gnRows: function () { return (this.gn.rows || []).slice(0, SHOWN_ROWS); },
      gnMore: function () { var n = (this.gn.summary ? this.gn.summary.generated : 0) - SHOWN_ROWS; return n > 0 ? tr("browse.more_rows", { n: n }) : ""; },
      gnRowClass: function (r) { return "badge st-" + r.status; },
      gnStatus: function (r) { return tr("browse.status_" + r.status); },
      gnSummaryText: function () {
        var s = this.gn.summary;
        return s ? tr("browse.summary", { generated: s.generated, new: s.new, replace: s.replace, duplicate: s.duplicate, invalid: s.invalid }) : "";
      },
      gnWillAdd: function () { var s = this.gn.summary; return s ? s.new + s.replace : 0; },
      gnCanApply: function () { return this.canEdit() && !this.gn.working && this.gn.previewed && this.gnWillAdd() > 0; },
      gnApplyText: function () { return tr("browse.add_n", { n: this.gnWillAdd() }); },
      gnApply: function () {
        var self = this, g = this.gn, t = this.gnTemplate();
        if (!t || !this.gnCanApply()) return;
        g.working = true; g.error = "";
        return call("POST", "/api/v1/devices/" + encId(g.device) + "/tags:generate", { body: this.gnBody(t, false), rev: g.revision }).then(function (r) {
          var d = r.data || {}, n = (d.added || []).length + (d.replaced || []).length;
          self.closeGenerate(); changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
          self.say(tr("browse.added", { n: n, device: g.device }));
        }).catch(function (e) {
          if (self.gn !== g) return;
          self.gnFail(e);
          if (e.status === 412 || e.status === 428) { self.refreshAll(); self.gnPreview(); }
        });
      },
      gnHelpText: function () { return this.ahSyntax(this.gn.driver); },

      // ---------------------------------------------------------------- address help per driver (UI-07)
      openAddressHelp: function (target) {
        var id = this.brDevice() || (this.tagDlg && this.tagDlg.device) || "", a = blankAh();
        if (!id) return;
        a.open = true; a.device = id; a.driver = this.brDriverOf(id); a.target = target || "";
        var info = this.drvInfo[a.driver], offered = info && info.dtypes ? info.dtypes : [];
        a.dtype = offered.indexOf("int16") !== -1 || !offered.length ? "int16" : offered[0];
        if (target === "tag" && this.tagDlg && offered.indexOf(this.tagDlg.f.dtype) !== -1) a.dtype = this.tagDlg.f.dtype;   // the tag being edited
        if (target === "tag" && this.tagDlg && this.tagDlg.f.address) a.address = this.tagDlg.f.address;
        this.ah = a;
        ui.focusDialog("ws-ahdlg");
        this.ensureDriverInfo(a.driver);
      },
      closeAddressHelp: function () { this.ah = blankAh(); },
      ahSyntax: function (driver) { return ui.hasText("help.addr_" + driver) ? tr("help.addr_" + driver) : tr("help.addr_generic"); },
      ahInfo: function () { return this.drvInfo[this.ah.driver] || null; },
      ahForms: function () { var i = this.ahInfo(); return (i && i.address_help) || []; },
      ahDtypes: function () { var i = this.ahInfo(); return i && i.dtypes && i.dtypes.length ? i.dtypes : ["int16"]; },
      ahTitle: function () { return tr("help.title", { driver: this.ah.driver }); },
      ahPick: function (a) {
        this.ah.address = a.example; this.ah.dtype = a.dtype;
        if (this.ah.target === "tag" && this.tagDlg && this.tagDlg.open) this.tgPickForm(a);
        this.ah.result = ""; this.ah.resultClass = "";
      },
      ahCanCheck: function () { return ui.may("project.edit") && !this.ah.working && this.ah.address.trim() !== ""; },
      // the driver's own planner on a draft tag: nothing is saved (D-775). Gives the sentence and its class.
      tgAsk: function (device, tag) {
        return call("POST", "/api/v1/devices/" + encId(device) + "/tags/validate", { body: tag }).then(function (r) {
          return r.ok ? { text: tr("help.check_ok"), css: "ok small" } : { text: tr("help.check_bad", { reason: r.reason || "" }), css: "error small" };
        }, function (e) { return { text: failText(e), css: "error small" }; });
      },
      ahCheck: function () {
        var self = this, a = this.ah;
        if (!this.ahCanCheck()) return;
        a.working = true; a.result = ""; a.resultClass = "";
        return this.tgAsk(a.device, { address: a.address.trim(), dtype: a.dtype }).then(function (v) {
          a.working = false;
          if (self.ah === a) { a.result = v.text; a.resultClass = v.css; }
        });
      },

      // ---- the same check in the tag dialog, a moment after the last key. A verdict is about one address, dtype and array of one
      // device: it is not shown for another one.
      tgForms: function () { var i = this.tgInfo(); return (i && i.address_help) || []; },
      tgFormTitle: function (a) { return a.area + ": " + a.form; },
      tgPickForm: function (a) { this.tagDlg.f.address = a.example; this.tagDlg.f.dtype = a.dtype; this.tgCheck(); },
      tgDraft: function () {
        var d = this.tagDlg, f = d.f, tag = { address: String(f.address).trim(), dtype: f.dtype }, array = ui.parseArrayShape(String(f.array || "").trim());
        if (array) tag.array = array;
        return { device: d.device, tag: tag, key: JSON.stringify([d.device, tag]) };
      },
      tgCheck: function () {
        var self = this, draft = this.tgDraft();
        clearTimeout(checkTimer);
        if (!draft.tag.address) return;
        checkTimer = setTimeout(function () {
          self.tgAsk(draft.device, draft.tag).then(function (v) { self.tgSaid = { key: draft.key, text: v.text, css: v.css }; });
        }, CHECK_WAIT_MS);
      },
      tgVerdict: function () { return this.tagDlg.open && this.tgSaid.key === this.tgDraft().key ? this.tgSaid : { text: "", css: "" }; },
    };
  };
})();
