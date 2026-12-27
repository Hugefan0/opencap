// The page Roles (RFC 0005 section 10): what somebody may do, as a table of permissions and roles, and the dialog that makes a role or
// changes one. Three roles are built in and stay as they are. The page is for whoever may manage the accounts, and nobody gives a
// permission they do not have themselves: such a box is shown, locked, with the reason. This file is a mixin: app.js calls
// `window.opentagMixins.roles(ui)`.
(function () {
  "use strict";
  var REFRESH_MS = 10000, SWITCH = "writes.switch";
  // the order of the table
  var GROUPS = [
    { key: "see", all: ["read"] },
    { key: "plc", all: ["plc.write", "plc.approve", "plc.maintain", "writes.grant", SWITCH] },
    { key: "edit", all: ["project.edit", "devices.probe"] },
    { key: "operate", all: ["alarms.ack", "node.operate"] },
    { key: "admin", all: ["node.settings", "users.manage"] }
  ];

  window.opentagMixins = window.opentagMixins || {};

  window.opentagMixins.roles = function (ui) {
    var tr = ui.tr, hasText = ui.hasText, call = ui.call;

    function path(name) { return "/api/v1/roles/" + ui.enc(name); }
    function mine() { return Alpine.store("app").may; }
    function has(role, permission) { return role.permissions.indexOf(permission) !== -1; }
    // the words of the write path have a place of their own in the table of texts
    function ofWrites(p) { return /^(plc|writes)\./.test(p); }
    function groupText(g) { return g.key === "plc" ? tr("writes.roles_group") : tr("roles.group_" + g.key); }
    function blank() { return { open: false, what: "", name: "", description: "", on: {}, busy: false, error: "" }; }

    return {
      list: null, why: "", loadError: "", dlg: blank(),

      init: function () {
        var self = this;
        ui.routed(this, this.load);
        this._stop = ui.poll(function () { return self.load(); }, REFRESH_MS);
        this.load();
      },
      destroy: function () { ui.unrouted(this); },
      load: function () {
        var self = this;
        if (!ui.may("users.manage")) { this.list = null; this.loadError = ""; this.close(); return Promise.resolve(); }
        return Promise.all([call("GET", "/api/v1/roles"), call("GET", "/api/v1/users")]).then(function (r) {
          self.list = r[0].roles; self.loadError = "";
          self.why = r[1].writable ? "" : hasText("users.refused_" + r[1].reason) ? tr("users.refused_" + r[1].reason, { reason: r[1].writable_reason }) : r[1].writable_reason;
        }).catch(function (e) { self.loadError = ui.may("users.manage") ? e.message : ""; });
      },
      isLoaded: function () { return ui.may("users.manage") && this.list !== null; },
      isAsking: function () { return ui.may("users.manage") && this.dlg.open; },
      inPair: function () { return !!Alpine.store("app").pair; },

      // --- the table: a row for each permission below the name of its group
      roles: function () { return this.list || []; },
      own: function () { return this.roles().filter(function (r) { return !r.built_in; }); },
      rows: function () {
        var out = [];
        GROUPS.forEach(function (g) {
          out.push({ key: "group-" + g.key, group: groupText(g) });
          g.all.forEach(function (p) { out.push({ key: p, permission: p }); });
        });
        return out;
      },
      permText: function (p) { var k = (p || "").replace(".", "_"); return !k ? "" : ofWrites(p) ? tr("writes.may_" + k) : tr("roles.may_" + k); },
      permHint: function (p) { var k = (p || "").replace(".", "_"); return !k ? "" : ofWrites(p) ? tr("writes.hint_" + k) : tr("roles.hint_" + k); },
      cell: function (role, p) { return has(role, p) ? "✓" : "–"; },
      cellClass: function (role, p) { return has(role, p) ? "yes" : "no"; },
      cellText: function (role, p) { return tr(has(role, p) ? "roles.yes" : "roles.no"); },
      countText: function (role) { return tr("roles.accounts", { n: role.accounts }); },
      isMine: function (role) { return role.name === Alpine.store("app").role; },
      // what stands in the way of changing this role, "" when nothing does
      fixed: function (role) {
        if (role.built_in) return tr("roles.built_in");
        if (this.isMine(role)) return tr("roles.own");
        var lacks = role.permissions.filter(function (p) { return mine().indexOf(p) === -1; });
        return lacks.length ? tr("roles.beyond") : "";
      },
      canChange: function (role) { return !this.why && !this.fixed(role); },
      canDelete: function (role) { return this.canChange(role) && !role.accounts; },

      // --- the dialog
      is: function (what) { return this.dlg.what === what; },
      ask: function (what, role) {
        var on = {};
        GROUPS.forEach(function (g) { g.all.forEach(function (p) { on[p] = p === "read" || (!!role && has(role, p)); }); });
        var isNew = what === "add";
        this.dlg = { open: true, what: what, name: role && !isNew ? role.name : "", description: role && !isNew ? role.description : "", on: on, busy: false, error: "" };
        ui.focusDialog("roles-dlg");
      },
      close: function () { this.dlg = blank(); },
      title: function () { return this.dlg.what ? tr("roles.title_" + this.dlg.what, { name: this.dlg.name }) : ""; },
      buttonText: function () { return this.dlg.what ? tr("roles.do_" + this.dlg.what) : ""; },
      groups: function () { return GROUPS; },
      groupText: groupText,
      isLocked: function (p) { return p === "read" || mine().indexOf(p) === -1; },
      lockText: function (p) { 
        if (!this.isLocked(p)) return "";
        if (p === "read") return tr("roles.always");
        return p === SWITCH ? tr("writes.lacks_switch") : tr("roles.lacks");
      },
      chosen: function () { var on = this.dlg.on; return Object.keys(on).filter(function (p) { return on[p]; }); },
      submit: function () {
        var self = this, d = this.dlg, name = d.name.trim(), body = { description: d.description.trim(), permissions: this.chosen() }, send;
        if (d.busy) return;
        d.error = ""; d.busy = true;
        if (d.what === "add") send = call("POST", "/api/v1/roles", { body: Object.assign({ name: name }, body) });
        else if (d.what === "delete") send = call("DELETE", path(name));
        else send = call("PUT", path(name), { body: body });
        send.then(function () {
          self.close();
          ui.shellFlash(tr("roles.done_" + d.what, { name: name }), "ok");
        }).catch(function (e) { d.error = self.refused(e, name); }).then(function () { d.busy = false; return self.load(); });
      },
      refused: function (e, name) {
        if (e.status === undefined) return tr("login.no_answer");
        return hasText("roles.refused_" + e.reason) ? tr("roles.refused_" + e.reason, { name: name }) : e.message;
      }
    };
  };
})();
