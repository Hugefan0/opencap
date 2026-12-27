// The page Users (RFC 0005): the accounts of this node, for whoever may manage them. The accounts are a file of the node, not of the project, so a
// change is in force at once and needs no reload. This file is a mixin: app.js calls `window.opentagMixins.users(ui)`. `ui` is the
// little of app.js it needs.
//
// What the engine would refuse is not offered: one's own account (another admin has to do that; one's own password is in the menu at
// the name), the only admin that is enabled, and everything while the accounts cannot be changed here.
(function () {
  "use strict";
  var REFRESH_MS = 10000, ROWS = 200, LOGINS = 1000;

  window.opentagMixins = window.opentagMixins || {};

  window.opentagMixins.users = function (ui) {
    var tr = ui.tr, hasText = ui.hasText, call = ui.call;

    function path(name) { return "/api/v1/users/" + ui.enc(name); }
    // why the engine refuses a change; `text` is its own English
    function refusal(reason, text, name) {
      var key = "users.refused_" + reason;
      return hasText(key) ? tr("users.refused_" + reason, { reason: text, name: name }) : text;
    }
    // every role there is, by name, as the engine told the last time
    var roles = {};
    function lacks(role) { return ((roles[role] || {}).permissions || []).some(function (p) { return !ui.mayAll(p); }); }
    // what access to some stations is made of, and what somebody has to be able to do everywhere to give it
    var RIGHTS = ["read", "write", "edit"], ALL = "*";
    var GIVES = { read: ["read"], write: ["alarms.ack", "plc.write", "plc.approve"], edit: ["project.edit", "devices.probe", "node.operate"] };
    function mayGive(right) { return GIVES[right].every(ui.mayAll); }
    function isBeyond(u) {
      return u.stations ? Object.keys(u.stations).some(function (name) { return !u.stations[name].every(mayGive); }) : lacks(u.role);
    }
    // a role that may do all that an admin can
    function isAdmin(role) {
      var may = (roles[role] || {}).permissions || [], all = (roles.admin || {}).permissions || [];
      return role === "admin" || (all.length > 0 && all.every(function (p) { return may.indexOf(p) !== -1; }));
    }
    function isEnabledAdmin(u) { return u.enabled && isAdmin(u.role); }

    return Object.assign(window.opentagMixins.newPassword(ui), {
      list: null, writable: false, why: "", whyText: "", logins: {}, q: "", loadError: "",
      // the dialog: what it does (`add`, `role`, `password`, `disable`, `enable`, `delete`) and to whom
      dlg: { open: false, what: "", name: "", role: "stations", ticks: {}, change: true, busy: false, error: "" },
      // the names of the channels of the project
      channels: [],

      init: function () {
        var self = this;
        ui.routed(this, this.load);
        this._stop = ui.poll(function () { return self.load(); }, REFRESH_MS);
        this.load();
        this.loadLogins();
      },
      destroy: function () { ui.unrouted(this); },

      load: function () {
        var self = this;
        if (!ui.may("users.manage")) { this.list = null; this.loadError = ""; this.close(); return Promise.resolve(); }
        return Promise.all([call("GET", "/api/v1/users"), call("GET", "/api/v1/roles")]).then(function (both) {
          var r = both[0];
          roles = {};
          both[1].roles.forEach(function (x) { roles[x.name] = x; });
          self.loadChannels();
          self.list = r.users; self.writable = r.writable; self.why = r.reason || ""; self.whyText = r.writable_reason || ""; self.loadError = "";
        }).catch(function (e) { self.loadError = ui.may("users.manage") ? e.message : ""; });
      },
      loadChannels: function () {
        var self = this;
        call("GET", "/api/v1/channels").then(function (r) { self.channels = r.channels.map(function (c) { return c.name; }); }).catch(function () { /* the names stay as they were */ });
      },
      // The accounts do not say when they were used: the audit log does, once an hour for the same account and address.
      loadLogins: function () {
        var self = this;
        if (!ui.may("users.manage")) return;
        call("GET", "/api/v1/audit?action=session.login&limit=" + LOGINS).then(function (r) {
          var last = {};
          r.entries.forEach(function (e) { var name = e.target.toLowerCase(); if (!last[name] || last[name] < e.ts) last[name] = e.ts; });
          self.logins = last;
        }).catch(function () { self.logins = {}; });
      },
      lastLogin: function (u) { return this.logins[u.name.toLowerCase()] || ""; },
      lastLoginText: function (u) { var ts = this.lastLogin(u); return ts ? this.ago(ts) : tr("users.no_login"); },

      // --- the table
      found: function () {
        var q = this.q.trim().toLowerCase();
        return (this.list || []).filter(function (u) { return u.name.toLowerCase().indexOf(q) !== -1 || u.role.indexOf(q) === 0 || (u.stations && ui.accessText(u.stations).toLowerCase().indexOf(q) !== -1); });
      },
      rows: function () { return this.found().slice(0, ROWS); },
      moreRows: function () { return Math.max(0, this.found().length - ROWS); },
      // An admin may become something else while the page is open: the accounts, and a dialog about one, are not for them any more.
      isLoaded: function () { return ui.may("users.manage") && this.list !== null; },
      isAsking: function () { return ui.may("users.manage") && this.dlg.open; },
      nobody: function () { return this.isLoaded() && !this.list.length; },
      isOwn: function (u) { return u.name === Alpine.store("app").name; },
      // the desktop app is an admin without an account: there may be none among the accounts, and then the first change makes one
      noAdmin: function () { return this.isLoaded() && !this.list.some(isEnabledAdmin); },
      isLastAdmin: function (u) { return isEnabledAdmin(u) && this.list.filter(isEnabledAdmin).length === 1; },
      can: function (what, u) {
        if (!this.writable) return false;
        if (what === "add") return true;
        if (this.isOwn(u)) return false;
        if (this.noAdmin()) return what === "role" ? u.enabled : what === "enable" && isAdmin(u.role);
        // nobody changes the account of somebody who may do more; locking it out is always possible
        if (isBeyond(u)) return what === "disable" && u.enabled && !this.isLastAdmin(u);
        if (what === "password") return true;
        return !this.isLastAdmin(u) && (what === "enable" ? !u.enabled : what === "disable" ? u.enabled : true);
      },
      rowNote: function (u) {
        return this.isOwn(u) ? tr("users.own_note") : this.isLastAdmin(u) ? tr("users.last_admin_note") : isBeyond(u) ? tr("users.beyond") : "";
      },
      roleText: function (role) { return hasText("users.role_" + role) ? tr("users.role_" + role) : (roles[role] || {}).description || ""; },
      accessOf: function (u) { return u.stations ? ui.accessText(u.stations) : u.role; },
      stateBadge: function (u) { return "badge state-" + (u.enabled ? "ok" : "disabled"); },
      enabledText: function (u) { return tr(u.enabled ? "users.enabled" : "users.disabled"); },
      blockedText: function () {
        if (!this.isLoaded() || this.writable) return "";
        return refusal(this.why, this.whyText);
      },
      inPair: function () { return !!Alpine.store("app").pair; },

      // --- the dialog
      is: function (what) { return what.split(" ").indexOf(this.dlg.what) !== -1; },
      ask: function (what, u) {
        var role = u ? u.role : "stations", ticks = {}, had = (u && u.stations) || (u ? {} : { "*": ["read"] });
        Object.keys(had).forEach(function (name) { ticks[name] = {}; had[name].forEach(function (right) { ticks[name][right] = true; }); });
        this.dlg = { open: true, what: what, name: u ? u.name : "", role: this.noAdmin() ? "admin" : role, ticks: ticks, change: true, busy: false, error: "" };
        this.password = ""; this.again = ""; this.reveal = false; this.errors = {};
        ui.focusDialog("users-dlg");
      },
      close: function () { this.dlg.open = false; this.password = ""; this.again = ""; },
      title: function () { return this.dlg.what ? tr("users.title_" + this.dlg.what, { name: this.dlg.name }) : ""; },
      buttonText: function () { return this.dlg.what ? tr("users.do_" + this.dlg.what) : ""; },
      effectText: function () { return this.dlg.what ? tr("users.effect_" + this.dlg.what, { name: this.dlg.name }) : ""; },
      roles: function () { var all = Object.keys(roles).filter(function (r) { return !lacks(r); }); return this.noAdmin() ? all.filter(isAdmin) : all; },
      allRoles: function () { return this.list ? Object.keys(roles) : []; },
      // --- the stations of the dialog: a row for all of them, and one for each
      isByStation: function () { return this.is("add role") && this.dlg.role === "stations"; },
      rights: function () { return RIGHTS; },
      rightText: function (right) { return tr("users.right_" + right); },
      rightHint: function (right) { return tr("users.hint_" + right); },
      stationRows: function () {
        var there = this.channels, gone = Object.keys(this.dlg.ticks).filter(function (name) { return name !== ALL && there.indexOf(name) === -1; });
        return [ALL].concat(there, gone);
      },
      isEverywhere: function (name) { return name === ALL; },
      isGone: function (name) { return name !== ALL && this.channels.indexOf(name) === -1; },
      tickLabel: function (name, right) { return tr("users.right_at", { right: this.rightText(right), station: name === ALL ? tr("users.all_stations") : name }); },
      isGiven: function (name, right) { return !!(this.dlg.ticks[name] || {})[right]; },
      // whoever writes or edits somewhere reads there, and what holds everywhere holds here
      isImplied: function (name, right) {
        var reads = right === "read" && (this.isGiven(name, "write") || this.isGiven(name, "edit"));
        return reads || (name !== ALL && (this.isGiven(ALL, right) || this.isImplied(ALL, right)));
      },
      isTicked: function (name, right) { return this.isGiven(name, right) || this.isImplied(name, right); },
      isFixed: function (name, right) { return this.isImplied(name, right) || !mayGive(right); },
      tick: function (name, right, ev) {
        var row = Object.assign({}, this.dlg.ticks[name]), ticks = Object.assign({}, this.dlg.ticks);
        row[right] = ev.target.checked; ticks[name] = row;
        this.dlg.ticks = ticks;
        delete this.errors.stations;
      },
      // `{role}`, or `{stations}` without what says nothing
      access: function () {
        if (this.dlg.role !== "stations") return { role: this.dlg.role };
        var self = this, out = {};
        Object.keys(this.dlg.ticks).forEach(function (name) {
          var given = RIGHTS.filter(function (right) { return self.isGiven(name, right); });
          if (given.length) out[name] = given;
        });
        return { stations: out };
      },
      isDanger: function () { return this.is("disable delete"); },
      submit: function () {
        var self = this, d = this.dlg, name = d.name.trim(), send;
        if (d.busy) return;
        d.error = "";
        this.errors = this.is("add password") ? this.passwordErrors(name) : {};
        if (this.isByStation() && !Object.keys(this.access().stations).length) this.errors.stations = tr("users.pick_station");
        if (Object.keys(this.errors).length) { this.focusError("users-dlg"); return; }
        if (d.what === "add") send = ["POST", "/api/v1/users", Object.assign({ name: name, password: this.password, change_password: d.change }, this.access())];
        else if (d.what === "delete") send = ["DELETE", path(name)];
        else send = ["PATCH", path(name), d.what === "role" ? this.access() : d.what === "password" ? { password: this.password, change_password: d.change } : { enabled: d.what === "enable" }];
        d.busy = true;
        call(send[0], send[1], { body: send[2] }).then(function () {
          self.close();
          ui.shellFlash(tr("users.done_" + d.what, { name: name }), "ok");
        }).catch(function (e) { self.refused(e, name); }).then(function () { d.busy = false; return self.load(); });
      },
      // Somebody else changed the accounts meanwhile, or their file or the audit log cannot be written.
      refused: function (e, name) {
        this.errors = this.refusedFields(e) || (e.reason === "name_taken" ? { name: refusal(e.reason, e.message, name) } : {});
        if (Object.keys(this.errors).length) this.focusError("users-dlg");
        else this.dlg.error = e.status === undefined ? tr("login.no_answer") : refusal(e.reason, e.message, name);
      },
    });
  };
})();
