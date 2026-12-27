/* opentag web UI: the New Channel and New Device wizards (UI-04, UI-05; D-242). A mixin of the project tree page
 * (`treeView` in app.js). Page by page (channel, identification, driver, communications, scan and timing, test, tags,
 * summary); Back keeps what was typed; nothing is sent until Finish. The device being made lives in the page's `devDlg`
 * state, so the driver settings form, the field checks and Test connection are the ones of the device dialog, and the
 * engine's own validation of Finish is shown at the page that owns the field.
 * Expressions in index.html stay simple (the CSP build of Alpine): everything is a method or a property here.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.wizard = function (ui) {
    var call = ui.call, tr = ui.tr, enc = ui.enc, changed = ui.changed, DTYPES = ui.DTYPES;

    // the page that owns each field the engine can complain about
    var PAGE_OF = { "channel.name": "channel", "channel.enabled": "channel", name: "device", enabled: "device", driver: "driver", host: "comm", port: "comm",
                    params: "comm", publish: "device", scan_ms: "timing", min_scan_ms: "timing", timeout_ms: "timing", retries: "timing", demote_after: "timing",
                    demote_for_ms: "timing", tags: "tags" };
    var DEVICE_FIELDS = ["name", "enabled", "driver", "host", "port", "params", "scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms", "tags"];

    function blankWz() {
      return { open: false, kind: "", step: 0, channelName: "", channelEnabled: true, tagsText: "", subDeviceId: "", tagDtype: "float32", described: {}, busy: false, error: "", errors: {}, tested: "" };
    }
    function failText(e) { return e && e.message ? e.message : String(e); }

    return {
      wz: blankWz(),

      // ---------------------------------------------------------------- opening and closing
      openWizard: function (kind) {
        var ch = kind === "device" ? this.newDeviceChannel() : "";
        if (!(kind === "device" ? this.canEdit() && ch : this.canEditAll())) return;
        var f = this.blankDevice();
        this.devDlg = { open: false, mode: "new", channel: ch, id: "", orig: null, f: f, errors: {}, error: "", busy: false, test: "", testClass: "", lastDriver: f.driver };
        var w = blankWz();
        w.open = true; w.kind = kind;
        this.wz = w;
        this.loadDrivers(); this.ensureDriverInfo(f.driver);
        this.wzFocus();
      },
      wzFocus: function () { ui.focusDialog("ws-wzdlg"); },
      closeWizard: function () {
        this.wz = blankWz();
        this.devDlg = { open: false, mode: "", channel: "", id: "", orig: null, f: {}, errors: {}, error: "", busy: false, test: "", testClass: "" };
      },
      wzTitle: function () {
        return this.wz.kind === "channel" ? tr("wiz.title_channel") : tr("wiz.title_device", { channel: this.devDlg.channel });
      },

      // ---------------------------------------------------------------- the pages
      wzPages: function () {
        var out = [];
        if (this.wz.kind === "channel") out.push("channel");
        return out.concat(["device", "driver", "comm", "timing", "test", "tags", "summary"]);
      },
      wzPage: function () { return this.wzPages()[this.wz.step] || ""; },
      wzIs: function (id) { return this.wzPage() === id; },
      wzPageLabel: function (id) { return tr("wiz.page_" + id); },
      wzSteps: function () {
        var self = this, cur = this.wz.step;
        return this.wzPages().map(function (id, i) {
          var bad = self.wzPageHasError(id);
          return { id: id, n: i + 1, label: self.wzPageLabel(id), cls: "wz-step" + (i === cur ? " on" : "") + (i < cur ? " done" : "") + (bad ? " bad" : "") };
        });
      },
      wzFirst: function () { return this.wz.step === 0; },
      wzLast: function () { return this.wz.step >= this.wzPages().length - 1; },
      wzBack: function () { if (this.wz.step > 0) this.wz.step -= 1; this.wz.error = ""; },
      wzGo: function (i) { if (i <= this.wz.step) { this.wz.step = i; this.wz.error = ""; } },
      wzNext: function () {
        if (this.wzLast()) return;
        if (!this.wzCheckPage(this.wzPage())) return;
        this.wz.step += 1; this.wz.error = "";
        var id = this.wzPage();
        if (id === "driver") this.ensureDriverInfo(this.devDlg.f.driver);
      },
      wzErr: function (k) { return this.wz.errors[k] || this.devDlg.errors[k] || ""; },
      wzClear: function (k) {
        if (this.wz.errors[k]) { var e = Object.assign({}, this.wz.errors); delete e[k]; this.wz.errors = e; }
        if (this.devDlg.errors[k]) { var d = Object.assign({}, this.devDlg.errors); delete d[k]; this.devDlg.errors = d; }
      },
      wzPageHasError: function (id) {
        var self = this;
        return Object.keys(PAGE_OF).some(function (k) { return PAGE_OF[k] === id && !!self.wzErr(k); });
      },
      // the checks that need no engine: what a page asks for must be there and well formed
      wzCheckPage: function (id) {
        var d = this.devDlg, f = d.f, w = this.wz, errs = {};
        if (id === "channel" && !w.channelName.trim()) errs["channel.name"] = tr("wiz.need_channel_name");
        if (id === "channel" && /[./]/.test(w.channelName)) errs["channel.name"] = tr("wiz.bad_name");
        if (id === "device" && !String(f.name || "").trim()) errs.name = tr("wiz.need_device_name");
        if (id === "device" && /[./]/.test(String(f.name || ""))) errs.name = tr("wiz.bad_name");
        if (id === "driver" && !f.driver) errs.driver = tr("ws.field_required");
        if (id === "comm") {
          if (!this.dvNoEndpoint() && !String(f.host || "").trim()) errs.host = tr("ws.field_required");
          var all = {}, pv = this.dvValues(all);
          ["port", "params"].forEach(function (k) { if (all[k]) errs[k] = all[k]; });
          if (!errs.port && (pv.port < 0 || pv.port > 65535)) errs.port = tr("wiz.bad_port");     // whether 0 works depends on the driver: the engine says
        }
        if (id === "timing") {
          var tv = {}, tvals = this.dvValues(tv);
          ["scan_ms", "min_scan_ms", "timeout_ms", "retries", "demote_after", "demote_for_ms"].forEach(function (k) {
            if (tv[k]) errs[k] = tv[k];
            else if (tvals[k] !== undefined && tvals[k] < (k === "scan_ms" || k === "timeout_ms" ? 1 : 0)) errs[k] = tr("wiz.need_positive");
          });
        }
        if (id === "tags") this.wzTags(errs);
        this.wz.errors = Object.assign({}, this.wz.errors);
        d.errors = Object.assign({}, d.errors);
        Object.keys(PAGE_OF).forEach(function (k) { if (PAGE_OF[k] === id) { delete w.errors[k]; delete d.errors[k]; } });
        Object.keys(errs).forEach(function (k) { if (k.indexOf("channel.") === 0) w.errors[k] = errs[k]; else d.errors[k] = errs[k]; });
        return Object.keys(errs).length === 0;
      },
      wzNextDisabled: function () { return this.wz.busy; },
      wzNextLabel: function () { return this.wzLast() ? tr("wiz.finish") : tr("wiz.next"); },
      wzFinishVisible: function () { return this.wzLast(); },
      wzNextVisible: function () { return !this.wzLast(); },

      // ---------------------------------------------------------------- driver page
      wzDrivers: function () {
        var picked = this.devDlg.f.driver;
        return this.driverCat.map(function (d) {
          return { name: d.name, transport: d.transport, browse: d.supports_browse, cls: "wz-drv" + (picked === d.name ? " on" : "") };
        });
      },
      wzOn: function (d) { return this.devDlg.f.driver === d.name ? "true" : "false"; },
      wzPickDriver: function (n) { this.devDlg.f.driver = n; this.dvDriverChanged(); this.devDlg.errors = Object.assign({}, this.devDlg.errors); delete this.devDlg.errors.driver; },
      wzDriverNote: function () {
        var i = this.dvInfo();
        if (!i) return "";
        return tr(i.supports_browse ? "wiz.driver_browse" : "wiz.driver_no_browse");
      },

      // ---------------------------------------------------------------- test page
      wzTest: function () { this.wz.tested = this.wzTestedSettings(); this.testDv(); },
      // what the result is about: with another address or other settings it says nothing any more
      wzTestedSettings: function () { return JSON.stringify(this.dvValues({})); },
      wzTestText: function () { return this.devDlg.test; },
      wzTestClass: function () { return "wz-test " + this.devDlg.testClass; },

      // ---------------------------------------------------------------- tags page
      // lines "name, address[, dtype]" as tags; errors by line in errs.tags
      wzTags: function (errs) {
        var w = this.wz, out = [], seen = {};
        String(w.tagsText || "").split(/\r?\n/).forEach(function (line, i) {
          if (!line.trim()) return;
          var parts = ui.splitTagLine(line);
          var bad = "";
          if (parts.length < 2 || !parts[0] || !parts[1]) bad = tr("ws.bulk_line_short", { n: i + 1 });
          else if (parts.length > 3) bad = tr("ws.bulk_line_long", { n: i + 1 });
          else if (parts[2] && DTYPES.indexOf(parts[2]) < 0) bad = tr("ws.bulk_line_type", { n: i + 1, type: parts[2] });
          else if (seen[parts[0]]) bad = tr("ws.bulk_line_dup", { n: i + 1, name: parts[0] });
          if (bad) { errs.tags = (errs.tags ? errs.tags + " " : "") + bad; return; }
          seen[parts[0]] = true;
          var tag = { name: parts[0], address: parts[1], dtype: parts[2] || w.tagDtype };
          if (w.described[parts[1]]) tag.description = w.described[parts[1]];      // what browse said of this address
          out.push(tag);
        });
        return out;
      },
      wzTagCount: function () { var e = {}; return this.wzTags(e).length; },
      wzTagsText: function () { return tr("wiz.n_tags", { n: this.wzTagCount() }); },
      wzCanBrowse: function () { var i = this.dvInfo(); return ui.may("devices.probe") && !!i && i.supports_browse !== false; },
      wzTagDtypes: function () { return DTYPES; },
      // the browse dialog on the device as typed (nothing saved): what is ticked comes back as lines
      wzBrowse: function () {
        var self = this, errs = {};
        if (!this.wzCheckPage("comm")) { this.wz.step = this.wzPages().indexOf("comm"); return; }
        var vals = this.dvValues(errs), d = this.devDlg;
        vals.name = String(d.f.name || "").trim() || "wizard";
        vals.channel = d.channel || (this.wz.channelName.trim() || "wizard");
        vals.id = vals.channel + "/" + vals.name;
        vals.tags = [];
        this.openBrowseUnsaved(vals, function (tags) {
          var have = {};
          String(self.wz.tagsText || "").split(/\r?\n/).forEach(function (l) { var n = ui.splitTagLine(l)[0]; if (n) have[n] = true; });
          var add = tags.filter(function (t) { return !have[t.name]; }).map(function (t) {
            if (t.description) self.wz.described[t.address] = t.description;
            return ui.tagField(t.name) + ", " + ui.tagField(t.address) + ", " + t.dtype;
          });
          if (add.length) self.wz.tagsText = (self.wz.tagsText.trim() ? self.wz.tagsText.replace(/\s+$/, "") + "\n" : "") + add.join("\n") + "\n";
        });
      },

      // ---------------------------------------------------------------- summary page
      wzRows: function () {
        var d = this.devDlg, f = d.f, w = this.wz, rows = [], self = this;
        function dflt(k) { var v = String(f[k] === undefined ? "" : f[k]).trim(); return v === "" ? tr("wiz.default_value", { value: self.dvDefault(k) }) : v; }
        if (w.kind === "channel") rows.push({ k: tr("common.channel"), v: w.channelName.trim() + (w.channelEnabled ? "" : " " + tr("wiz.disabled")) });
        else rows.push({ k: tr("common.channel"), v: d.channel });
        rows.push({ k: tr("common.device"), v: String(f.name || "").trim() + (f.enabled ? "" : " " + tr("wiz.disabled")) });
        rows.push({ k: tr("common.driver"), v: f.driver });
        rows.push({ k: tr("wiz.endpoint"), v: this.dvNoEndpoint() ? tr("wiz.none") : String(f.host || "").trim() + ":" + String(f.port || "").trim() });
        rows.push({ k: tr("common.subdeviceid"), v: w.subDeviceId.trim() || tr("wiz.none") });
        var p = this.pvParams();
        rows.push({ k: tr("tree.params"), v: p && Object.keys(p).length ? JSON.stringify(p) : tr("wiz.none") });
        rows.push({ k: tr("tree.scan"), v: dflt("scan_ms") });
        rows.push({ k: tr("tree.min_scan"), v: dflt("min_scan_ms") });
        rows.push({ k: tr("tree.timeout"), v: dflt("timeout_ms") });
        rows.push({ k: tr("tree.retries"), v: dflt("retries") });
        rows.push({ k: tr("wiz.demotion"), v: dflt("demote_after") + " / " + dflt("demote_for_ms") });
        rows.push({ k: tr("common.tags"), v: String(this.wzTagCount()) });
        rows.push({ k: tr("wiz.test"), v: w.tested === this.wzTestedSettings() && d.test ? d.test : tr("wiz.not_tested") });
        return rows;
      },
      wzSummaryNote: function () { return tr(this.wz.kind === "channel" ? "wiz.note_channel" : "wiz.note_device"); },

      // ---------------------------------------------------------------- Finish: one request, errors at the page that owns the field
      wzFinish: function () {
        var self = this, d = this.devDlg, w = this.wz, pages = this.wzPages();
        if (w.busy) return;
        // every page again: Back may have left a faulty one behind
        for (var i = 0; i < pages.length - 1; i += 1) {
          if (!this.wzCheckPage(pages[i])) { w.step = i; return; }
        }
        var errs = {}, vals = this.dvValues(errs);
        vals.name = String(d.f.name).trim();
        vals.tags = this.wzTags({});
        if (w.subDeviceId.trim()) vals.publish = { sub_device_id: w.subDeviceId.trim() };
        w.busy = true; w.error = "";
        var req, rev = this.cfgRevision, id;
        if (w.kind === "channel") {
          var ch = w.channelName.trim();
          id = ch + "/" + vals.name;
          req = call("POST", "/api/v1/channels", { body: { name: ch, enabled: !!w.channelEnabled, devices: [vals] }, rev: rev });
        } else {
          id = d.channel + "/" + vals.name;
          req = call("POST", "/api/v1/channels/" + enc(d.channel) + "/devices", { body: vals, rev: rev });
        }
        req.then(function () {
          var kind = w.kind;
          self.closeWizard(); changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
          self.say(tr(kind === "channel" ? "wiz.created_channel" : "wiz.created_device", { name: id }));
          location.hash = "#/tree/dev/" + ui.encId(id);
        }).catch(function (e) {
          var cur = self.wz;
          cur.busy = false;
          self.wzShowFailure(e);
          if (e.status === 412 || e.status === 428) self.refreshAll();
        });
      },
      // the engine's refusal as field errors; the first page with one is shown
      wzShowFailure: function (e) {
        var self = this, w = this.wz, d = this.devDlg, fields = {}, general = [], isChannel = w.kind === "channel";
        function put(key, msg) { if (!fields[key]) fields[key] = msg; }
        if (e.status === 422 && e.data && Array.isArray(e.data.detail)) {
          e.data.detail.forEach(function (x) {
            var loc = (x.loc || []).map(String), msg = self.clean(x.msg), field = "";
            if (loc[0] === "body") loc.shift();
            if (loc[0] === "devices" && /^\d+$/.test(loc[1] || "")) loc = loc.slice(2);
            else if (isChannel && loc.length === 1 && (loc[0] === "name" || loc[0] === "enabled")) { put("channel." + loc[0], msg); return; }
            if (loc.length && PAGE_OF[loc[0]]) field = loc[0];
            if (field === "tags" && loc.length > 1) { put("tags", msg); return; }     // the planner's refusal already names the tag
            if (!field) {
              // a model check names its field in the text: "channels.0.devices.0.port: invalid type ..." or
              // "Plant/Press1: driver: Input should be ..."; a rule for names says which tag breaks it
              var m = /devices\.\d+\.([a-z_]+)(?:\.([^:\s]+))?:\s*(.*)$/s.exec(msg) || /^[^:]+: ([a-z_]+)(?:\.([^:\s]+))?:\s*(.*)$/s.exec(msg);
              if (m && PAGE_OF[m[1]]) { put(m[1], (m[2] ? m[2] + ": " : "") + m[3]); return; }
              if (/^[^:]+: (?:duplicate )?tag /.test(msg)) { put("tags", msg); return; }
              general.push(msg);
              return;
            }
            put(field, loc.length > 1 ? loc.slice(1).join(".") + ": " + msg : msg);
          });
        } else if (e.status === 409) {
          var text = failText(e);
          if (isChannel && /channel/i.test(text) && /already exists/i.test(text) && !/device/i.test(text.replace(/channel/gi, ""))) put("channel.name", text);
          else if (/already exists/i.test(text)) put("name", text);
          else general.push(text);
        } else general.push(failText(e));
        var deviceErrors = {};
        Object.keys(fields).forEach(function (k) { if (k.indexOf("channel.") === 0) w.errors[k] = fields[k]; else deviceErrors[k] = fields[k]; });
        d.errors = deviceErrors;
        w.error = general.join(" ");
        // go to the first page, in order, that owns a field with an error
        var pages = this.wzPages();
        for (var i = 0; i < pages.length; i += 1) {
          if (this.wzPageHasError(pages[i])) { w.step = i; return; }
        }
        w.step = pages.length - 1;
      },
    };
  };
})();
