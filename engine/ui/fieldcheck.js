/* opentag web UI: the field check dialog of a device (the first-contact check of `opentag-engine field-check`, in the browser).
 * A mixin of the project tree page (`treeView` in app.js), in its own file so the page file stays readable. It talks only to
 * /api/v1: POST /devices/{id}/field-check runs the check (connect, identity, read cycles with timing, the expected values you
 * type or load, reconnect, a browse probe) and answers the report, its Markdown copy and the progress lines. The check only
 * reads. Expressions in index.html stay simple (the CSP build of Alpine): everything is a method or a property here.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.fieldcheck = function (ui) {
    var call = ui.call, tr = ui.tr, encId = ui.encId;
    var MAX_CYCLES = 100;
    // the label of each step and of each verdict; the engine's step and verdict ids are the cases
    function stepLabel(id) {
      switch (id) {
        case "connect": return tr("fc.step_connect");
        case "identity": return tr("fc.step_identity");
        case "read": return tr("fc.step_read");
        case "expect": return tr("fc.step_expect");
        case "reconnect": return tr("fc.step_reconnect");
        case "browse": return tr("fc.step_browse");
        default: return tr("fc.step_config");
      }
    }
    function verdictLabel(v) {
      switch (v) {
        case "pass": return tr("fc.v_pass");
        case "warning": return tr("fc.v_warning");
        case "fail": return tr("fc.v_fail");
        default: return tr("fc.v_skipped");
      }
    }
    var VERDICT_CLASS = { pass: "st-new", warning: "st-duplicate", fail: "st-invalid", skipped: "" };

    function blankFc() {
      return { open: false, device: "", cycles: "10", expect: "", redactNames: false, running: false, error: "", result: null };
    }
    function failText(e) { return e && e.message ? e.message : String(e); }
    function fileStem(id) { return String(id).replace(/[^A-Za-z0-9._-]+/g, "_"); }
    function download(name, type, text) {
      var a = document.createElement("a");
      a.href = URL.createObjectURL(new Blob([text], { type: type }));
      a.download = name;
      document.body.appendChild(a); a.click();
      setTimeout(function () { URL.revokeObjectURL(a.href); a.remove(); }, 1000);
    }

    return {
      fc: blankFc(),

      // ---------------------------------------------------------------- what the menus need
      fcDevice: function () { return this.selDeviceId(); },
      fcCanRun: function () { return ui.may("devices.probe") && !!this.fcDevice(); },
      fcBlocked: function () {
        if (!ui.may("devices.probe")) return tr("blocked.probe");
        return this.fcDevice() ? "" : tr("ws.pick_device");
      },

      // ---------------------------------------------------------------- the dialog
      openFieldCheck: function () {
        var id = this.fcDevice();
        if (!id || !ui.may("devices.probe")) return;
        var f = blankFc();
        f.open = true; f.device = id;
        this.fc = f;
        ui.focusDialog("ws-fcdlg");
      },
      closeFieldCheck: function () { this.fc = blankFc(); },
      fcTitle: function () { return tr("fc.title", { device: this.fc.device }); },
      fcCyclesValue: function () {
        var t = String(this.fc.cycles).trim(), n = /^\d+$/.test(t) ? parseInt(t, 10) : NaN;
        return n >= 1 && n <= MAX_CYCLES ? n : NaN;
      },
      fcCyclesBad: function () { return isNaN(this.fcCyclesValue()); },
      fcCanStart: function () { return !this.fc.running && !this.fcCyclesBad(); },
      fcRunText: function () { return tr(this.fc.result ? "fc.again" : "fc.run"); },
      fcLoadFile: function (ev) {
        var self = this, f = ev && ev.target && ev.target.files && ev.target.files[0];
        if (!f) return;
        var r = new FileReader();
        r.onload = function () { self.fc.expect = String(r.result || ""); };
        r.onerror = function () { self.fc.error = tr("fc.file_failed", { error: failText(r.error) }); };
        r.readAsText(f);
        ev.target.value = "";
      },
      fcRun: function () {
        var self = this, f = this.fc;
        if (!this.fcCanStart()) return;
        f.running = true; f.error = ""; f.result = null;
        call("POST", "/api/v1/devices/" + encId(f.device) + "/field-check",
             { body: { cycles: this.fcCyclesValue(), expect: f.expect, redact_names: f.redactNames } }).then(function (r) {
          if (self.fc !== f) return;                      // the dialog was closed while the check ran
          f.result = r; f.running = false;
        }, function (e) {
          if (self.fc !== f) return;
          f.running = false; f.error = tr("fc.run_failed", { error: failText(e) });
        });
      },

      // ---------------------------------------------------------------- the report
      fcResultText: function () {
        var r = this.fc.result && this.fc.result.report;
        return r ? tr("fc.result", { result: verdictLabel(r.result) }) : "";
      },
      fcResultClass: function () {
        var r = this.fc.result && this.fc.result.report;
        return "badge " + (r ? VERDICT_CLASS[r.result] || "" : "");
      },
      fcRows: function () {
        var r = this.fc.result && this.fc.result.report;
        if (!r || !r.steps) return [];
        return r.steps.map(function (s) {
          return { id: s.step, label: stepLabel(s.step), verdict: verdictLabel(s.verdict),
                   cls: "badge small " + (VERDICT_CLASS[s.verdict] || ""), summary: s.summary || "", details: s.details || [] };
        });
      },
      fcHasDetails: function (row) { return row.details.length > 0; },
      fcDownloadMarkdown: function () {
        var r = this.fc.result;
        if (r) download(fileStem(this.fc.device) + "-field-check.md", "text/markdown", r.markdown);
      },
      fcDownloadJson: function () {
        var r = this.fc.result;
        if (r) download(fileStem(this.fc.device) + "-field-check.json", "application/json", JSON.stringify(r.report, null, 2) + "\n");
      },
      fcCopyMarkdown: function () {
        var self = this, r = this.fc.result;
        if (!r) return;
        if (!(navigator.clipboard && navigator.clipboard.writeText)) { this.fc.error = tr("fc.copy_failed"); return; }
        navigator.clipboard.writeText(r.markdown).then(function () { self.say(tr("fc.copied")); },
                                                       function () { self.fc.error = tr("fc.copy_failed"); });
      }
    };
  };
})();
