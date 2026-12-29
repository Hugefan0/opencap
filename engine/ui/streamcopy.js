/* opentag web UI: a built-in output of the node as a stream that can be changed (RFC 0006 section 8, D-812).
 * A mixin of `copyDialog` (app.js), which stands inside the streams page while the page's `copying` is set. The page does not load
 * this file: "Customise" does, when it is first used. It asks the engine what a copy would be and shows that, with everything the
 * copy does not do as the original does; the copy is made against the revision that was looked at. The differences and the
 * reasons are the engine's own texts, as its warnings are.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.streamcopy = function (ui) {
    var call = ui.call, tr = ui.tr;
    // so many devices are named
    var SHOWN = 10;

    function blank() { return { open: false, of: "", plan: null, part: "0", id: "", over: "", others: [], busy: false, error: "" }; }
    function reason(e) {
      var detail = e.data && e.data.detail;
      return Array.isArray(detail) && detail.length ? detail.map(function (d) { return d.msg; }).join(" ") : e.message || String(e);
    }

    return {
      sc: blank(),
      init: function () {
        this.sc.open = true; this.sc.of = this.copying;
        var m = this.sc;
        call("GET", "/api/v1/connections").then(function (r) {
          m.others = (r.connections || []).filter(function (c) { return c.type === "mqtt"; }).map(function (c) { return c.name; });
        }).catch(function () { m.others = []; });
        this.scLook();
        ui.focusDialog("sc-dlg");
      },
      scClose: function () { this.sc = blank(); this.copying = ""; },
      // `why` is said above the plan that comes
      scLook: function (why) {
        var self = this, m = this.sc;
        return call("GET", "/api/v1/streams/_copy?copy_of=" + encodeURIComponent(m.of) + "&connection=" + encodeURIComponent(m.over)).then(function (plan) {
          if (self.sc !== m) return;                       // the dialog was closed in the meantime
          if (!plan.parts.length) { m.error = tr("scopy.nothing"); }
          m.plan = plan; m.busy = false;
          if (!plan.parts[Number(m.part)]) m.part = "0";
          if (!m.id && plan.parts.length) m.id = plan.parts[0].stream.id;
          if (why) m.error = why;
        }).catch(function (e) { if (self.sc === m) { m.busy = false; m.plan = null; m.error = reason(e); } });
      },
      // another connection than the one of the original's address
      scOver: function () { this.sc.error = ""; this.scLook(); },
      scHasOthers: function () { return this.sc.others.length > 0; },
      scTitle: function () { return this.sc.of ? tr("scopy.title", { id: this.sc.of }) : ""; },
      scOne: function () { var m = this.sc; return (m.plan && m.plan.parts[Number(m.part)]) || null; },
      scHasChoice: function () { return !!this.sc.plan && this.sc.plan.parts.length > 1; },
      scParts: function () {
        return this.sc.plan ? this.sc.plan.parts.map(function (p, i) {
          return { value: String(i), text: tr("scopy.part_option", { first: p.devices[0], n: p.devices.length }) };
        }) : [];
      },
      scDevices: function () {
        var one = this.scOne(), all = one ? one.devices : [];
        if (!all.length) return "";
        return tr(all.length > SHOWN ? "scopy.devices_more" : "scopy.devices", { list: all.slice(0, SHOWN).join(", "), n: all.length - SHOWN });
      },
      scDifferences: function () { var one = this.scOne(); return one ? one.differences : []; },
      scLeft: function () { return this.sc.plan ? this.sc.plan.left_out : []; },
      // a connection that has to be made is a setting of the node
      scMayConnect: function () { return !this.sc.plan || !this.sc.plan.connection.new || ui.may("node.settings"); },
      scConnection: function () {
        var c = this.sc.plan && this.sc.plan.connection;
        return c ? tr(!c.new ? "scopy.connection_old" : this.scMayConnect() ? "scopy.connection_new" : "scopy.connection_no_right", c) : "";
      },
      scDisabled: function () { return this.sc.busy || !this.scOne() || !this.sc.id.trim() || !this.scMayConnect(); },
      scCreate: function () {
        var self = this, m = this.sc;
        if (this.scDisabled()) return;
        m.busy = true; m.error = "";
        var body = { copy_of: m.of, id: m.id.trim(), device: this.scOne().devices[0] };
        if (m.over) body.connection = m.over;
        call("POST", "/api/v1/streams", { body: body, rev: m.plan.revision }).then(function () {
          if (self.sc === m) self.scClose();
          ui.changed();
          ui.shellFlash(tr("scopy.created", { id: body.id }), "ok");
          location.hash = "#/stream/" + encodeURIComponent(body.id);
        }).catch(function (e) {
          if (self.sc !== m) return;
          if (e.status === 412) return self.scLook(tr("scopy.stale"));
          m.busy = false; m.error = reason(e);
        });
      }
    };
  };
})();
