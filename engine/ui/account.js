// The account of whoever is signed in (RFC 0005): the menu at their name, and the dialog for their own password. That dialog also
// comes up by itself when somebody else chose the password, and then there is no way around it. This file holds mixins: app.js calls
// `window.opentagMixins.<name>(ui)`. `ui` is the little of app.js they need.
(function () {
  "use strict";
  var SHORTEST = 10;                    // characters of a password that is new
  var SIGN_OUT_MS = 2000;               // how long the engine may take to hear of a sign-out

  window.opentagMixins = window.opentagMixins || {};

  // A new password, typed twice. For each form that sets one: here, the first login and the page Users.
  window.opentagMixins.newPassword = function (ui) {
    var tr = ui.tr;
    return {
      password: "", again: "", reveal: false, errors: {},
      passwordType: function () { return this.reveal ? "text" : "password"; },
      // What the page can see that is wrong with it. The engine knows more: `refusedFields`.
      passwordErrors: function (name) {
        var errors = {}, length = Array.from(this.password).length;
        if (length < SHORTEST) errors.password = tr("password.too_short", { n: SHORTEST });
        else if (this.password.toLowerCase() === name.trim().toLowerCase()) errors.password = tr("password.is_name");
        else if (this.password !== this.again) errors.again = tr("password.differs");
        return errors;
      },
      // The answer 422 of the account routes has a list with `loc: ["body", <field>]`. Nothing when it is another answer.
      refusedFields: function (e) {
        var list = e.data && e.data.detail, errors = {};
        if (e.status !== 422 || !Array.isArray(list)) return null;
        list.forEach(function (d) { errors[d.loc[1] === "new" ? "password" : d.loc[1]] = d.msg; });
        return errors;
      },
      // to the first field with an error, once it is marked
      focusError: function (id) {
        this.$nextTick(function () { ui.focusWhenShown("#" + id + " [aria-invalid=true]"); });
      },
      invalid: function (name) { return this.errors[name] ? "true" : null; },
    };
  };

  function signOut(ui) {
    var heard = ui.call("POST", "/api/v1/logout", { session: ui.readSession() }).catch(function () { /* it forgets the session by itself */ });
    var late = new Promise(function (done) { setTimeout(done, SIGN_OUT_MS); });
    return Promise.race([heard, late]).then(function () {
      ui.writeSession(""); ui.writeStaged("");
      // a new page: nothing that was fetched for this account is left in it
      location.hash = "#/login";
      location.reload();
    });
  }

  // ---- the menu at the name
  window.opentagMixins.accountMenu = function (ui) {
    var tr = ui.tr;
    function app() { return Alpine.store("app"); }
    return {
      open: false,
      userText: function () { return app().open ? tr("account.nobody") : app().name + " · " + app().role; },
      // The desktop app is signed in to the engine it brings along: there is no password and no signing out. Nor without accounts.
      hasMenu: function () { return !app().open && app().name !== "desktop"; },
      roleText: function () { var role = app().role; return app().stations ? tr("account.stations", { list: ui.accessText(app().stations) }) : !role ? "" : ui.hasText("users.role_" + role) ? tr("users.role_" + role) : tr("account.role", { role: role }); },
      items: function () { return Array.prototype.slice.call(this.$root.querySelectorAll("[role=menuitem]")); },
      toggle: function () { this.open = !this.open; },
      close: function () { this.open = false; },
      show: function (last) {
        this.open = true;
        ui.focusWhenShown("#who-menu li:" + (last ? "last" : "first") + "-child button");
      },
      // on the button
      buttonKey: function (ev) {
        if (ev.key === "ArrowDown" || ev.key === "ArrowUp") { ev.preventDefault(); this.show(ev.key === "ArrowUp"); }
        else if (ev.key === "Escape" && this.open) { ev.stopPropagation(); this.close(); }
      },
      // in the menu
      menuKey: function (ev) {
        var all = this.items(), at = all.indexOf(document.activeElement);
        var to = { ArrowDown: (at + 1) % all.length, ArrowUp: (at - 1 + all.length) % all.length, Home: 0, End: all.length - 1 }[ev.key];
        ev.stopPropagation();                                  // the page behind has keys of its own
        if (to !== undefined) { ev.preventDefault(); all[to].focus(); }
        else if (ev.key === "Escape") { this.close(); this.$root.querySelector("button").focus(); }
        else if (ev.key === "Tab") this.close();
      },
      changePassword: function () { this.close(); this.$root.querySelector("button").focus(); window.dispatchEvent(new Event("opentag:password")); },
      signOut: function () { this.close(); return signOut(ui); },
    };
  };

  // ---- the dialog for one's own password. The event `opentag:password` opens it, with `{current, session, done, failed}` when it is
  // part of a sign-in: the password that was typed there, the session it gave, and who waits for the end.
  window.opentagMixins.ownPassword = function (ui) {
    var tr = ui.tr, part = {};
    var empty = { password: "", again: "", current: "", reveal: false, errors: {}, error: "", busy: false };
    return Object.assign(window.opentagMixins.newPassword(ui), {
      open: false, forced: false, name: "", current: "", askCurrent: true, error: "", busy: false,
      init: function () {
        var self = this;
        window.addEventListener("opentag:password", function (ev) {
          var detail = ev.detail || {};
          if (!self.open) { self.show(detail); return; }
          // The session ended under this dialog, and somebody else had chosen a password meanwhile: it begins again as part of the sign-in.
          // The keyboard may be in the field for the current password, which goes away with that.
          if (detail.done) { self.show(detail); self.$root.querySelector("input[name=new-password]").focus(); }
        });
      },
      show: function (detail) {
        var s = Alpine.store("app");
        part = detail;
        Object.assign(this, empty, { open: true, forced: s.changePassword, name: s.name, current: part.current || "", askCurrent: !part.current });
        ui.cover("own-password");
      },
      close: function () {
        if (this.forced && Alpine.store("app").changePassword) return;
        part = {};
        Object.assign(this, empty, { open: false });
        ui.uncover("own-password");
      },
      title: function () { return tr(this.forced ? "password.title_forced" : "password.title"); },
      inPair: function () { return !!Alpine.store("app").pair; },
      submit: function () {
        var self = this, mine = part, session = part.session || ui.readSession(), opts = { session: session, body: { current: this.current, new: this.password } };
        if (this.busy) return;
        this.error = "";
        this.errors = this.passwordErrors(this.name);
        if (!this.errors.password && this.password === this.current) this.errors = { password: tr("password.is_current") };
        if (Object.keys(this.errors).length) { this.focusError("own-password"); return; }
        this.busy = true;
        return ui.call("PUT", "/api/v1/account/password", opts).then(function () {
          return ui.call("GET", "/api/v1/whoami", { session: session });
        }).then(function (me) {
          var forced = self.forced, done = mine.done;
          ui.enter(me);
          self.close();
          ui.shellFlash(tr("password.changed") + (self.inPair() ? " " + tr("password.changed_pair") : ""), "ok");
          if (done) done(me); else if (forced) ui.entered();
        }).catch(function (e) {
          if (e.reason !== "session_ended" || mine.failed) throw e;
          // This asks for the password over the dialog. Then the change is made, unless the dialog has begun again: with that password.
          return ui.call("GET", "/api/v1/whoami").then(function () {
            if (mine !== part) return;
            self.busy = false;
            return self.submit();
          });
        }).catch(function (e) { if (mine === part) self.refused(e); }).then(function () { if (mine === part) self.busy = false; });
      },
      refused: function (e) {
        var fields = this.refusedFields(e), failed = part.failed;
        if (e.reason === "session_ended" && failed) { this.forced = false; this.close(); failed(); return; }
        if (e.reason === "wrong_current") { this.askCurrent = true; this.errors = { current: tr("password.wrong_current") }; }
        else if (fields) this.errors = fields;
        else if (e.reason === "try_later") this.error = tr("login.too_many") + " " + tr("login.wait", { n: e.retryAfter });
        else this.error = e.status === undefined ? tr("login.no_answer") : e.message;
        this.focusError("own-password");
      },
      signOut: function () { return signOut(ui); },
    });
  };
})();
