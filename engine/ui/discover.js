// Discover devices (D-755): the dialog that looks for devices in a range of addresses and adds the ticked ones to a channel. A mixin
// of the project tree page (`treeView` in app.js); `ui` is the little of app.js it needs.
//
// The engine searches and keeps what it found. The dialog starts a search, asks every second how far it is and, when it is opened,
// shows the last search of the channel, whoever started it. Closing the dialog ends nothing. What a device says about itself is
// text from the network: it is shown as text and never as HTML.
(function () {
  "use strict";
  var LOOK_MS = 1000;
  // What a search takes at most: in each of the two rounds a pause after every question, and a wait for the last answers. The wait of
  // a search that somebody else started is not known here; the engine allows no longer one than LONGEST_WAIT_MS.
  var ROUNDS = 2, PAUSE_MS = 300, WAIT_MS = 2500, LONGEST_WAIT_MS = 5000;

  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.discover = function (ui) {
    var call = ui.call, tr = ui.tr, enc = ui.enc;

    // `run` is the last answer of the engine. Its state is "" until there is one, and "lost" when the engine knows the search no longer.
    // `turn` counts what was started and ended here: the answer to a question that is older than that says nothing any more.
    // `none`: the tick in the head was taken away, so what is found later is not ticked either.
    function blank() {
      return { open: false, channel: "", driver: "", range: "", rangeError: "", error: "", trouble: "", run: { state: "" }, wait: 0,
               rows: [], none: false, busy: false, turn: 0, adding: false, added: 0 };
    }
    function url(b) { return "/api/v1/channels/" + enc(b.channel) + "/discover"; }

    return {
      ds: blank(), _dsStop: null,

      // ---- the entry of the menus: for an admin, in a build with a driver that can look for devices
      dsDrivers: function () { return this.driverCat.filter(function (d) { return d.supports_discovery; }); },
      dsItems: function () {
        var why = this.writeBlocked("new_device");
        return ui.mayAll("devices.probe") && this.dsDrivers().length ? [{ key: "discover", label: tr("disc.menu"), disabled: !!why, title: why }] : [];
      },

      openDiscover: function () {
        var self = this, channel = this.newDeviceChannel(), b;
        if (!ui.mayAll("devices.probe") || !channel) return;
        this.closeDiscover();
        this.ds = Object.assign(blank(), { open: true, channel: channel, driver: this.dsDrivers()[0].name });
        b = this.ds;
        // The keyboard goes to an empty range. When the range of the last search stands there it goes to the dialog, because Enter
        // held too long on the menu entry would start that search again.
        this.dsLook().then(function () {
          if (self.ds === b && !document.getElementById("ws-dsdlg").contains(document.activeElement)) ui.focusWhenShown(b.range ? "#ws-dsdlg" : "#ds-range");
        });
        this._dsStop = ui.poll(function () {
          var state = self.ds.run.state;
          return !self.ds.busy && (!state || state === "running") ? self.dsLook() : null;
        }, LOOK_MS);
      },
      closeDiscover: function () {
        if (this._dsStop) this._dsStop();
        this._dsStop = null;
        this.ds = blank();
      },

      // ---- the search
      dsRunning: function () { return this.ds.run.state === "running"; },
      dsLook: function () {
        var self = this, b = this.ds, turn = b.turn;
        return call("GET", url(b)).then(function (r) {
          if (self.ds === b && b.turn === turn) self.dsTake(r, false);
        }, function (e) {
          if (self.ds !== b || b.turn !== turn) return;
          b.trouble = e.status === undefined ? tr("login.no_answer_wait") : self.dsRefusal(e);
          // Refused, and it would be again. Only the search of a channel that has been deleted goes on, and Cancel can end it.
          if (e.status < 500) { if (e.status !== 404 || !self.dsRunning()) b.run.state = "lost"; }
          // ask until there is an answer
          else if (!self.dsRunning()) b.run.state = "";
        });
      },
      dsTake: function (r, started) {
        var b = this.ds, was = b.run, rows = {}, self = this;
        b.trouble = "";
        // what was said about a search, or about a start that got no answer, is over when one has begun or ended
        if (this.dsRunning() !== (r.state === "running")) b.error = "";
        if (r.error) b.error = tr("disc.failed", { error: r.error });
        if (r.warning) b.error = r.warning;
        if (r.state === "idle" && was.started_at) { was.state = "lost"; return; }
        if (started || r.started_at !== was.started_at) { b.rows = []; b.none = false; b.wait = started ? WAIT_MS : LONGEST_WAIT_MS; }
        // the form says what is searched, unless somebody has typed the next range already
        if (r.range && (!b.range || r.state === "running")) { b.driver = r.driver; b.range = r.range; }
        b.run = r;
        // a row stays as the person left it; new ones come at the end
        b.rows.forEach(function (row) { rows[row.host] = row; });
        r.devices.forEach(function (d) {
          var row = rows[d.host];
          if (!row) b.rows.push(self.dsRow(d));
          else if (!row.added && row.present !== d.present) { row.present = d.present; row.tick = row.tick && !d.present; }
        });
      },
      dsRow: function (d) {
        var is = d.identity || {}, product = (is.product_name || "").trim(), missing = !this.driverCat.some(function (x) { return x.name === d.driver; });
        return { host: d.host, port: d.port, driver: d.driver, name: d.name, params: d.params, hint: d.hint, present: d.present, missing: missing,
                 what: (product || is.vendor || "—") + (is.revision ? " (" + is.revision + ")" : ""),
                 tick: !d.present && !missing && !this.ds.none, added: false, error: "", bad: false };
      },
      dsSearch: function () {
        var b = this.ds, range = b.range.trim();
        if (b.busy || b.adding || this.dsRunning()) return;
        if (range) this.dsSend("POST", { driver: b.driver, range: range, timeout_ms: WAIT_MS }); else b.rangeError = tr("ws.field_required");
      },
      dsCancel: function () { if (!this.ds.busy && this.dsRunning()) this.dsSend("DELETE"); },
      dsSend: function (method, body) {
        var self = this, b = this.ds;
        b.busy = true; b.turn += 1; b.error = b.rangeError = "";
        call(method, url(b), { body: body }).then(function (r) { if (self.ds === b) self.dsTake(r, !!body); }, function (e) {
          if (self.ds !== b) return;
          var d = e.data && e.data.detail, text = self.dsRefusal(e);
          if (Array.isArray(d) && d.length && d[0].loc.indexOf("range") !== -1) b.rangeError = text; else b.error = text;
          // Somebody else may have started one in this channel. And without an answer nobody knows whether this one has begun or ended.
          if (e.status === 409 || !(e.status < 500)) return self.dsLook().then(function () { if (e.status === 409) b.error = text; });
        }).then(function () { b.busy = false; });
      },
      // why the engine refused, in its own words
      dsRefusal: function (e) {
        if (e.status === undefined) return tr("login.no_answer");
        if (e.status === 422 && Array.isArray(e.data.detail)) return this.clean(e.data.detail.map(function (d) { return d.msg; }).join(" "));
        return this.failText(e);
      },

      // ---- what is said about it
      dsTitle: function () { return tr("disc.title", { channel: this.ds.channel }); },
      dsAsked: function () {
        var r = this.ds.run, s = Math.ceil(ROUNDS * (r.addresses * PAUSE_MS + this.ds.wait) / 1000);
        if (!this.dsRunning()) return "";
        return tr(r.asked < r.addresses ? "disc.asked" : "disc.asked_all", { asked: r.asked, addresses: r.addresses,
                                  time: s < 60 ? tr("tree.dur_s", { s: s }) : tr("tree.dur_m", { m: Math.floor(s / 60), s: s % 60 }) });
      },
      // read out when it changes, so it has no number that changes with every question
      dsStatus: function () {
        var r = this.ds.run, n = this.ds.rows.length;
        if (r.state === "running") return tr("disc.found", { n: n });
        if (r.state === "done") return tr("disc.done", { addresses: r.asked, n: n });
        if (r.state === "cancelled") return tr("disc.cancelled", { asked: r.asked, addresses: r.addresses, n: n });
        return r.state === "lost" && !this.ds.trouble ? tr("disc.lost") : "";
      },
      dsNotes: function () {
        var r = this.ds.run, notes = [];
        if (r.limit_reached) notes.push(tr("disc.limit", { n: r.addresses }));
        if (this.dsRunning()) notes.push(tr("disc.goes_on"));
        if (r.state === "done" && r.asked < r.addresses) notes.push(tr("disc.not_asked", { n: r.addresses - r.asked }));
        if (r.state === "done") notes.push(tr("disc.no_proof"));
        return notes;
      },
      dsNote: function (row) {
        if (row.added) return tr("disc.row_added");
        if (row.missing) return tr("disc.row_missing", { driver: row.driver });
        var notes = [];
        if (row.present) notes.push(tr("disc.row_present", { id: row.present }));
        if (row.hint === "slot") notes.push(tr("disc.row_slot"));
        return notes.join(" ");
      },
      dsTickLabel: function (row) { return tr("disc.tick", { host: row.host }); },
      dsNameLabel: function (row) { return tr("disc.name", { host: row.host }); },

      // ---- the devices to add: those the project does not have are ticked by themselves
      dsFixed: function (row) { return row.added || row.missing || this.ds.adding; },
      dsNew: function () { return this.ds.rows.filter(function (row) { return !row.added && !row.missing && !row.present; }); },
      dsAll: function () { var rows = this.dsNew(); return rows.length > 0 && rows.every(function (row) { return row.tick; }); },
      dsTickAll: function () { var on = !this.dsAll(); this.ds.none = !on; this.dsNew().forEach(function (row) { row.tick = on; }); },
      dsPicked: function () { return this.ds.rows.filter(function (row) { return row.tick && !row.added; }); },
      dsCannotAdd: function () { return this.ds.adding || !this.dsPicked().length; },
      dsAddText: function () { return tr("disc.add_n", { n: this.dsPicked().length }); },
      dsAddedText: function () { return this.ds.added ? tr("disc.added", { n: this.ds.added }) : ""; },
      // One after the other through the route of every new device, each over the revision that the one before led to. The first refusal
      // ends it. It goes on when the dialog is closed; the status bar then says how it ended.
      dsAdd: function () {
        var self = this, b = this.ds, rows = this.dsPicked(), rev = this.cfgRevision, n = 0;
        if (this.dsCannotAdd()) return;
        b.adding = true;
        b.rows.forEach(function (row) { row.error = ""; row.bad = false; });
        function end(why) {
          b.adding = false; b.added += n;
          if (n) { ui.changed(); self.atRevision(rev); self.cfg = {}; self.cfgTags = {}; }
          self.refreshAll();
          if (self.ds !== b) self.say((n ? tr("disc.added", { n: n }) + " " : "") + why);
        }
        // The reason stands below the field, and x-show shows it in a timer of its own: before that there is nothing to scroll to.
        function toTheReason(tries) {
          var field = self.ds === b && document.querySelector("#ds-list [aria-invalid=true]"), line = field && field.closest("tr");
          if (line && line.querySelector(".field-error").getClientRects().length) { field.focus(); line.scrollIntoView({ block: "nearest" }); }
          else if (tries) setTimeout(function () { toTheReason(tries - 1); }, 20);
        }
        (function next() {
          var row = rows[n];
          if (!row) { end(""); return; }
          var device = { name: row.name.trim(), driver: row.driver, host: row.host, port: row.port, params: row.params, tags: [] };
          call("POST", "/api/v1/channels/" + enc(b.channel) + "/devices", { body: device, rev: rev }).then(function (r) {
            row.added = true; rev = r.revision; n += 1; next();
          }, function (e) {
            row.error = self.dsRefusal(e); row.bad = e.status === 409 || e.status === 422;
            end(row.error);
            if (row.bad) toTheReason(50);
          });
        })();
      }
    };
  };
})();
