/* opentag web UI: another name for a channel or a device, or another channel for a device (D-765).
 * A mixin of the project tree page (`treeView` in app.js). It asks the engine first what the change would do (`dry_run`), shows
 * that, and only then offers to make it. The change is made against the revision that was looked at, so what is shown is what is done.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.move = function (ui) {
    var call = ui.call, tr = ui.tr, encId = ui.encId;
    // so many of the things that follow are shown; the count is of all of them
    var SHOWN = 100;

    function blank() {
      return { open: false, kind: "", id: "", name: "", channel: "", channels: [], busy: false, error: "", errors: [], told: null, revision: "" };
    }

    return {
      mv: blank(),

      mvOf: function () { return this.sel.kind === "channel" ? "channel" : "device"; },
      mvCan: function (kind) { return kind === "channel" ? this.canEditAll() && this.sel.kind === "channel" : this.canEdit() && !!this.selDeviceId(); },
      mvBlocked: function (kind) {
        if (this.mvCan(kind)) return "";
        return kind === "device" && this.canEdit() ? tr("ws.pick_device") : this.editBlockedText();
      },
      mvItem: function (kind) {
        return { key: "move_" + kind, label: tr("move.menu_" + kind), disabled: !this.mvCan(kind), title: this.mvBlocked(kind) };
      },
      openMove: function (kind) {
        if (!this.mvCan(kind)) return;
        var m = blank(), id = kind === "channel" ? this.sel.id : this.selDeviceId(), cut = id.indexOf("/");
        m.open = true; m.kind = kind; m.id = id;
        m.name = kind === "channel" ? id : id.slice(cut + 1);
        m.channel = kind === "channel" ? "" : id.slice(0, cut);
        m.channels = this.channelList().map(function (c) { return c.name; }).filter(function (name) { return ui.may("project.edit", name); });
        this.mv = m;
        ui.focusDialog("ws-mvdlg");
      },
      closeMove: function () { this.mv = blank(); },
      mvIsDevice: function () { return this.mv.kind === "device"; },
      mvTitle: function () { return this.mv.kind ? tr("move.title_" + this.mv.kind, { name: this.mv.id }) : ""; },
      mvNewId: function () { var m = this.mv, name = m.name.trim(); return m.kind === "channel" ? name : m.channel + "/" + name; },
      // what was shown is about another name
      mvTyped: function () { this.mv.told = null; this.mv.error = ""; this.mv.errors = []; },
      mvDisabled: function () { return this.mv.busy || !this.mv.name.trim() || this.mvNewId() === this.mv.id; },
      mvOk: function () { return this.mv.told ? tr("move.do", { name: this.mvNewId() }) : tr("move.look"); },
      mvAsk: function (dry) {
        var m = this.mv, path = m.kind === "channel" ? "/api/v1/channels/" + encodeURIComponent(m.id) : "/api/v1/devices/" + encId(m.id);
        var body = m.kind === "channel" ? { name: m.name.trim() } : { name: m.name.trim(), channel: m.channel };
        return call("PATCH", path + (dry ? "?dry_run=true" : ""), { body: body, rev: dry ? this.cfgRevision : m.revision });
      },
      submitMove: function () {
        var self = this, m = this.mv, dry = !m.told;
        if (this.mvDisabled()) return;
        m.busy = true; m.error = ""; m.errors = [];
        this.mvAsk(dry).then(function (r) {
          if (self.mv !== m) return;                      // the dialog was closed in the meantime
          m.busy = false;
          if (dry) {
            m.revision = r.revision;
            m.told = { warnings: (r.warnings || []).map(self.mvClean, self), follows: r.references_updated || [] };
            return;
          }
          var to = self.mvNewId(), kind = m.kind;
          self.closeMove();
          ui.changed(); self.cfg = {}; self.cfgTags = {}; self.refreshAll();
          self.say(tr("move.done", { from: m.id, to: to }));
          location.hash = kind === "channel" ? "#/tree/ch/" + encId(to) : "#/tree/dev/" + encId(to);
        }).catch(function (e) {
          if (self.mv !== m) return;
          m.busy = false; m.told = null;
          var detail = e.data && e.data.detail;
          if (e.status !== 412 && e.status !== 428 && Array.isArray(detail)) {
            m.error = self.clean(e.data.message || "");
            m.errors = detail.map(function (x) { return self.clean(x.msg || ""); });
          } else m.error = self.failText(e);
          if (e.status === 412 || e.status === 428) self.refreshAll();
        });
      },
      mvClean: function (text) { return this.clean(text); },
      mvWarnings: function () { return this.mv.told ? this.mv.told.warnings : []; },
      mvFollows: function () {
        var told = this.mv.told;
        if (!told) return [];
        return told.follows.slice(0, SHOWN).map(function (u) { return tr("grp.ref_line", { kind: u.kind, id: u.id, field: u.field, from: u.from, to: u.to }); });
      },
      mvFollowsTitle: function () {
        var n = this.mv.told ? this.mv.told.follows.length : 0;
        return n ? tr("move.follows", { n: n }) : tr("move.follows_none");
      }
    };
  };
})();
