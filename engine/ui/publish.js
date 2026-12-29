/* opentag web UI: the publishing settings of a device in the Edit device dialog (`publish` in project.json: SubDeviceId, topic, env,
 * mode, interval, heartbeat, deadband, message format, system tags, whether it sends data at all). A mixin of the project tree page (`treeView` in app.js), in its
 * own file so the page file stays readable. The dialog keeps the settings as text fields (`pub_*` of the form),
 * turns them into the `publish` object of the device, and into a merge patch against what the device has now: a field left empty
 * takes the default, which removes the key from the file when it was set. The page refuses what is not a number or is below the publisher's floor; the server checks the rest, and its message names the field.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.publish = function (ui) {
    var tr = ui.tr;
    // the values the engine uses for a key that is not in the file
    var DEFAULTS = { env: "prod", mode: "interval", interval_ms: 10000, heartbeat_ms: 300000, deadband: 0, format: "subdevice_json", include_system_tags: false, enabled: true };
    var KEYS = ["sub_device_id", "topic", "env", "mode", "interval_ms", "heartbeat_ms", "deadband", "format", "include_system_tags", "enabled"];
    var TEXT = ["sub_device_id", "topic", "env"];
    var WHOLE = ["interval_ms", "heartbeat_ms"];
    var MIN_MS = 50;                    // the publisher never goes faster than this (MIN_PERIOD_MS), so a smaller value would only mislead

    function shown(v) { return v === undefined || v === null ? "" : String(v); }

    return {
      // the form's publishing fields, empty (the placeholders show the defaults)
      pbBlank: function (f) {
        KEYS.forEach(function (k) { f["pub_" + k] = ""; });
        f.pub_mode = DEFAULTS.mode; f.pub_format = DEFAULTS.format; f.pub_include_system_tags = false; f.pub_enabled = true;
        return f;
      },
      // the fields from a device's `publish` object: only what the file sets, so an untouched default stays out of the file
      pbFill: function (f, p) {
        p = p || {};
        this.pbBlank(f);
        TEXT.concat(WHOLE, ["deadband"]).forEach(function (k) { f["pub_" + k] = shown(p[k]); });
        if (p.mode) f.pub_mode = p.mode;
        if (p.format) f.pub_format = p.format;
        f.pub_include_system_tags = p.include_system_tags === true;
        f.pub_enabled = p.enabled !== false;
        return f;
      },
      pbDefault: function (k) { return String(DEFAULTS[k]); },
      pbOnChange: function () { return this.devDlg.f.pub_mode === "on_change"; },
      // the `publish` object the fields say: keys the user set, and nothing for a default (errors by field name)
      pbValues: function (f, errs) {
        var out = {};
        TEXT.forEach(function (k) { var t = String(f["pub_" + k] === undefined ? "" : f["pub_" + k]).trim(); if (t) out[k] = t; });
        WHOLE.forEach(function (k) {
          var t = String(f["pub_" + k] === undefined ? "" : f["pub_" + k]).trim();
          if (!t) return;
          if (!/^[0-9]+$/.test(t)) { errs["pub_" + k] = tr("ws.field_integer"); return; }
          if (parseInt(t, 10) < MIN_MS) { errs["pub_" + k] = tr("ws.pub_min", { min: MIN_MS }); return; }
          out[k] = parseInt(t, 10);
        });
        var db = String(f.pub_deadband === undefined ? "" : f.pub_deadband).trim();
        if (db) {
          if (!/^([0-9]+\.?[0-9]*|\.[0-9]+)$/.test(db)) errs.pub_deadband = tr("ws.field_number");
          else out.deadband = parseFloat(db);
        }
        if (f.pub_mode && f.pub_mode !== DEFAULTS.mode) out.mode = f.pub_mode;
        if (f.pub_format && f.pub_format !== DEFAULTS.format) out.format = f.pub_format;
        if (f.pub_include_system_tags) out.include_system_tags = true;
        if (f.pub_enabled === false) out.enabled = false;
        return out;
      },
      // a merge patch of `publish` against what the device has now: a key that differs, null where the user went back to the default
      pbPatch: function (want, orig) {
        var was = orig || {}, patch = {};
        KEYS.forEach(function (k) {
          var a = want[k] === undefined ? DEFAULTS[k] : want[k];
          var b = was[k] === undefined || was[k] === null ? DEFAULTS[k] : was[k];
          if (a !== b) patch[k] = want[k] === undefined ? null : want[k];
        });
        return patch;
      }
    };
  };
})();
