/* opentag web UI: the Channel properties dialog: how the devices of a channel share the wire, and the channel its medium.
 * A mixin of `channelDialog` (app.js), which stands inside the project tree page while the page's `cpName` names a channel. The page
 * does not load this file: the menu item does, when it is first used. A field left empty takes the default.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.line = function (ui) {
    var call = ui.call, tr = ui.tr;
    // the whole numbers a channel has: [key, lowest, highest]
    var NUMBERS = [["inter_device_delay_ms", 0, 60000], ["transactions_per_turn", 1, 99]];
    var TEXTS = ["description", "serialization_group"];
    var KEYS = NUMBERS.map(function (r) { return r[0]; }).concat(TEXTS);

    function shown(v) { return v === undefined || v === null ? "" : String(v); }

    return {
      cp: { open: false, orig: {}, f: {}, errors: {}, error: "", busy: false },
      init: function () {
        var self = this;
        call("GET", "/api/v1/channels/" + encodeURIComponent(this.cpName)).then(function (c) {
          var f = { enabled: c.enabled !== false };
          KEYS.forEach(function (k) { f[k] = shown(c[k]); });
          self.cp = { open: true, orig: c, f: f, errors: {}, error: "", busy: false };
          ui.focusDialog("ws-cpdlg");
        }).catch(function (e) { self.closeChannel(); self.say(self.failText(e)); });
      },
      closeChannel: function () { this.cpName = ""; },
      cpTitle: function () { return tr("chan.title", { name: this.cpName }); },
      cpErr: function (k) { return this.cp.errors[k] || ""; },
      submitChannel: function () {
        var self = this, c = this.cp, name = this.cpName, errs = {}, vals = this.lnNumbers(NUMBERS, c.f, errs);
        if (c.busy) return;
        c.errors = errs; c.error = "";
        if (Object.keys(errs).length) return;
        TEXTS.forEach(function (k) { var t = shown(c.f[k]).trim(); if (t) vals[k] = t; });
        var patch = this.lnChanges(KEYS, vals, c.orig);
        if (c.f.enabled !== (c.orig.enabled !== false)) patch.enabled = c.f.enabled;
        if (!Object.keys(patch).length) { this.closeChannel(); return; }
        c.busy = true;
        call("PATCH", "/api/v1/channels/" + encodeURIComponent(name), { body: patch, rev: c.orig.revision }).then(function () {
          ui.changed(); self.refreshAll();
          self.say(tr("chan.saved", { name: name }));
          self.closeChannel();
        }).catch(function (e) {
          c.busy = false;
          var sp = ui.splitErrors(e, KEYS);
          c.errors = sp.fields;
          c.error = Object.keys(sp.fields).length ? self.clean(sp.general.join(" ")) : self.failText(e);
          if (e.status === 412 || e.status === 428) self.refreshAll();
        });
      }
    };
  };
})();
