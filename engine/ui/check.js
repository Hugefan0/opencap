/* opentag web UI: what the check page advises (D-776): devices for a channel of their own, endpoints that several channels poll,
 * and how long an outage each outbox covers. The part `checkAdvice` of the check page (`checkView` in app.js),
 * which loads this file when it is opened.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.check = function (ui) {
    var tr = ui.tr, HINTS_SHOWN = 100, NAMES_SHOWN = 5;

    function names(all) {
      var text = all.slice(0, NAMES_SHOWN).join(", ");
      return all.length > NAMES_SHOWN ? tr("check.names_more", { names: text, n: all.length - NAMES_SHOWN }) : text;
    }
    function units(all) { return names(all.map(function (u) { return names(u.devices); })); }
    function pct(share) { return Math.round(share * 100); }
    function size(n) {
      var unit = ["B", "KiB", "MiB", "GiB", "TiB"], i = 0;
      while (n >= 1024 && i < unit.length - 1) { n /= 1024; i += 1; }
      return n.toFixed(i ? 1 : 0) + " " + unit[i];
    }

    function hintText(h) {
      var parts = [];
      if (h.kind === "own_channel") {
        parts.push(tr("check.hint_load", { channel: h.channel, pct: pct(h.load) }));
        if (h.move.length) parts.push(tr("check.hint_move", { devices: units(h.move), pct: pct(h.load_after) }));
        if (h.too_slow.length) parts.push(tr("check.hint_too_slow", { devices: units(h.too_slow) }));
      } else if (h.kind === "shared_medium") {
        parts.push(tr("check.hint_medium", { group: h.group, channels: names(h.channels), pct: pct(h.load) }));
      } else {
        parts.push(tr("check.hint_shared", { endpoint: h.endpoint, channels: names(h.channels), n: h.devices.length }));
        if (h.one_line) parts.push(tr("check.hint_one_line"));
        else if (h.connections !== null) parts.push(tr("check.hint_connections", { n: h.connections }));
        if (h.limit !== null) parts.push(tr("check.hint_limit", { what: h.limit_of, n: h.limit }));
      }
      return parts.join(" ");
    }

    return {
      hints: function () {
        return ((this.report && this.report.hints) || []).slice(0, HINTS_SHOWN).map(function (h, i) {
          return { id: i, kind: h.kind, text: hintText(h), bad: h.kind !== "shared_endpoint" || h.over_limit };
        });
      },
      moreHints: function () {
        var n = ((this.report && this.report.hints) || []).length - HINTS_SHOWN;
        return n > 0 ? tr("check.hints_more", { n: n }) : "";
      },
      outboxRows: function () {
        return ((this.report && this.report.outboxes) || []).map(function (o) {
          return {
            agent: o.agent, rate: o.messages_per_s.toFixed(2), needed: (o.upper_bound ? "≤ " : "") + size(o.needed_bytes), capacity: size(o.capacity_bytes),
            covers: o.covered_s === null ? "—" : tr("check.hours", { h: (o.covered_s / 3600).toFixed(1) }), enough: !o.warnings.length
          };
        });
      },
      outageText: function () {
        var o = ((this.report && this.report.outboxes) || [])[0];
        return o ? tr("check.outage", { h: o.outage_s / 3600 }) : "";
      }
    };
  };
})();
