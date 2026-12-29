/* opentag web UI: how a device uses the wire: the timing fields and the other addresses in the Edit device dialog. A mixin of the
 * project tree page (`treeView` in app.js). The Channel properties dialog (line.js) reads its numbers with the same functions.
 * A field left empty takes the default, which removes the key from the project. The ranges here only spare a round trip: the engine checks them too.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.timing = function (ui) {
    var tr = ui.tr;
    // the whole numbers a device has: [key, lowest, highest]
    var DEVICE = [["connect_timeout_ms", 1000, 30000], ["inter_request_delay_ms", 0, 300000]];

    function shown(v) { return v === undefined || v === null ? "" : String(v); }
    // the other addresses of a device as text, one `host:port` for each line
    function hostsText(list) { return (list || []).map(function (h) { return h.host + ":" + h.port; }).join("\n"); }
    function hostsOf(text, errs) {
      var out = [];
      shown(text).split("\n").forEach(function (l) {
        var t = l.trim(), cut = t.lastIndexOf(":"), port = t.slice(cut + 1);
        if (!t) return;
        if (cut < 1 || !/^[0-9]+$/.test(port)) { errs.hosts = tr("line.hosts_format", { line: t }); return; }
        out.push({ host: t.slice(0, cut).trim(), port: parseInt(port, 10) });
      });
      return out.length ? out : undefined;
    }

    return {
      // the numbers of a form by name, and what is wrong with it
      lnNumbers: function (rows, f, errs) {
        var out = {};
        rows.forEach(function (r) {
          var t = shown(f[r[0]]).trim();
          if (!t) return;
          if (!/^[0-9]+$/.test(t) || parseInt(t, 10) < r[1] || parseInt(t, 10) > r[2]) errs[r[0]] = tr("ws.dyn_range", { lo: r[1], hi: r[2] });
          else out[r[0]] = parseInt(t, 10);
        });
        return out;
      },
      // what a merge patch has to say: the keys that changed, and null for one that was emptied
      lnChanges: function (keys, now, before) {
        var patch = {};
        keys.forEach(function (k) {
          var was = before[k] === undefined ? null : before[k], is = now[k] === undefined ? null : now[k];
          if (JSON.stringify(was) !== JSON.stringify(is)) patch[k] = is;
        });
        return patch;
      },
      lnKeys: function () { return DEVICE.map(function (r) { return r[0]; }).concat("hosts"); },
      lnFill: function (f, d) { DEVICE.forEach(function (r) { f[r[0]] = shown(d[r[0]]); }); f.hosts = hostsText(d.hosts); return f; },
      lnValues: function (f, errs) {
        var out = this.lnNumbers(DEVICE, f, errs), hosts = hostsOf(f.hosts, errs);
        if (hosts) out.hosts = hosts;
        return out;
      },
      lnPatch: function (vals, orig) { return this.lnChanges(this.lnKeys(), vals, orig); }
    };
  };
})();
