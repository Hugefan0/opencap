// Connections (RFC 0006 section 10.3): where the streams of this node send to. A broker, a web service, a database or a folder
// has its address and its login here under a name, and a stream says only the name. This file has two mixins: `connections` is
// the list on the Streams page, `connectionDialog` the dialog that makes or changes one. The dialog is a component of its
// own beside the pages, so it opens over the stream editor too and nothing that was typed there is lost.
// `ui` is the little of app.js they need.
//
// Secrets go in and never come out: the engine says only whether one is set, and a field that is left empty keeps it.
(function () {
  "use strict";
  var NAME = /^[a-z0-9][a-z0-9-]{0,39}$/;
  var ROWS = 100;                 // the list draws no more
  var FILTER_FROM = 10;           // and has a filter when there are more than this

  // ---- the fields of each kind, in the order of the form. `need`: not without it; `more`: behind "More settings"
  var USERNAME = { key: "username", control: "text" };
  var USER = { key: "user", control: "text", secret: true, need: true };
  var TOKEN = { key: "token", control: "password", secret: true, need: true };
  var PASSWORD = { key: "password", control: "password", secret: true, need: true };
  var PASSWORD_IF_ANY = { key: "password", control: "password", secret: true };
  var CA_FILE = { key: "ca_file", control: "text", more: true };
  var TRUST = { key: "trust_server_certificate", control: "check", value: false, more: true };
  // the files are on the node; what is in them never comes here
  var CREDS_FILE = { key: "creds_file", control: "text", need: true };
  var NKEY = { key: "nkey", control: "password", secret: true, need: true };
  var CERTIFICATES = [CA_FILE, TRUST, { key: "certificate", control: "text", more: true }, { key: "private_key", control: "text", more: true }];
  function text(key) { return { key: key, control: "text", need: true }; }
  function lines(key) { return { key: key, control: "lines", need: true }; }
  function port(number) { return { key: "port", control: "number", value: String(number), lo: 1, hi: 65535 }; }
  function wait(key, ms) { return { key: key, control: "number", value: String(ms), lo: 100, hi: 600000, more: true }; }
  function tls(on) { return { key: "tls", control: "check", value: on }; }
  function choice(key, options) { return { key: key, control: "select", value: "none", options: options }; }
  function database(number, more) {
    return [text("host"), port(number), text("database"), tls(true), USER, PASSWORD_IF_ANY, CA_FILE].concat(more, wait("statement_timeout_ms", 30000));
  }
  var KINDS = {
    mqtt: [text("host"), port(1883), tls(false), USERNAME, PASSWORD_IF_ANY, { key: "client_id", control: "text", more: true }],
    http: [text("base_url"), choice("auth", ["none", "bearer_env", "basic_env"]), Object.assign({ need: true }, USERNAME), TOKEN, PASSWORD].concat(CERTIFICATES, wait("timeout_ms", 5000)),
    postgres: database(5432, []),
    mysql: database(3306, [TRUST]),
    sqlserver: database(1433, [TRUST]),
    kafka: [lines("brokers"), tls(false), choice("sasl", ["none", "plain", "scram_sha_256", "scram_sha_512"]), USER, PASSWORD, CA_FILE, wait("timeout_ms", 10000)],
    nats: [lines("servers"), tls(false), choice("auth", ["none", "token_env", "user_env", "creds_file", "nkey_env"]), TOKEN, USER, PASSWORD, CREDS_FILE, NKEY].concat(CERTIFICATES, wait("timeout_ms", 5000)),
    file: [text("directory")],
  };
  // the login a choice of `auth` or `sasl` asks for; a kind without such a choice shows all it has
  var LOGIN = { none: [], bearer_env: ["token"], token_env: ["token"], basic_env: ["username", "password"], user_env: ["user", "password"], creds_file: ["creds_file"], nkey_env: ["nkey"] };
  var LOGINS = ["token", "user", "username", "password", "creds_file", "nkey"];
  var PORTS = { plain: "1883", tls: "8883" };
  var DATABASES = ["postgres", "mysql", "sqlserver"];         // they have the same hints

  function encrypted(v) { return !!v.tls || /tls:\/\//.test(v.servers || "") || /^\s*https:/.test(v.base_url || ""); }
  // Has the field a meaning with the values `v` of the others?
  function applies(key, v) {
    if (LOGINS.indexOf(key) !== -1) {
      var by = v.sasl || v.auth;
      return !by || (LOGIN[by] || LOGIN.user_env).indexOf(key) !== -1;
    }
    if (key === "trust_server_certificate" || key === "certificate" || key === "private_key") return encrypted(v);
    if (key === "ca_file") return encrypted(v) && !v.trust_server_certificate;
    return true;
  }
  function rowsOf(d) { return d.parts[0].rows.concat(d.parts[1].rows); }
  function valuesOf(d) { var v = {}; rowsOf(d).forEach(function (r) { v[r.key] = r.value; }); return v; }
  function split(value) { return String(value).split(/[\n,]/).map(function (l) { return l.trim(); }).filter(Boolean); }

  // The keyboard to the first of `selector` that is shown, as soon as there is one: Alpine draws a moment later. A person who was
  // faster, and is in another field by then, keeps it there. The dialog itself has the keyboard until its form is there.
  function focusOn(selector) {
    var tries = 0, was = document.activeElement;
    (function again() {
      var now = document.activeElement;
      if (now !== was && now !== document.body && now.id !== "cn-dlg") return;
      var found = Array.prototype.filter.call(document.querySelectorAll(selector), function (e) { return e.getClientRects().length > 0; })[0];
      if (found) found.focus(); else if ((tries += 1) < 50) setTimeout(again, 20);
    })();
  }

  window.opentagMixins = window.opentagMixins || {};

  // ------------------------------------------------------------------------------------------------ the list
  window.opentagMixins.connections = function (ui) {
    var tr = ui.tr, call = ui.call, enc = ui.enc;

    // Does it run with other settings than the list shows, until a reload?
    function waits(name) { return ((Alpine.store("app").pending || {}).connections_changed || []).indexOf(name) !== -1; }

    // the running link of a connection as a colour and a word. Only MQTT has a session: the other kinds are known to work once
    // something went through. `page` is the Streams page: its `list`, and in `run` and `runById` what the engine has loaded
    function stateOf(c, link, page) {
      if (link && waits(c.name)) return ["unknown", "changed"];
      if (link) return link.connected === false ? ["no", "down"] : link.delivered === 0 ? ["unknown", "ready"] : ["yes", "up"];
      if (!c.used_by.length) return ["unknown", "unused"];
      var on = page.list.filter(function (s) { return s.enabled !== false && c.used_by.indexOf(s.id) !== -1; });
      if (!on.length) return ["unknown", "off"];
      if (!page.run) return ["unknown", "not_known"];             // no answer yet, or none any more
      var loaded = on.some(function (s) { var r = page.runById[s.id]; return r && r.state !== "disabled"; });
      return ["unknown", loaded && page.run.running === false ? "stopped" : "reload"];
    }

    return {
      cn: { list: [], loaded: false, revision: "", loadError: "", error: "", ask: "", busy: false, q: "" }, _cnAsked: null,

      // the tab of the page is in its address: #/streams/connections
      cnTab: function () { return Alpine.store("app").route.arg === "connections"; },
      cnMayEdit: function () { return ui.may("node.settings"); },

      cnLoad: function () {
        var self = this;
        return call("GET", "/api/v1/connections").then(function (r) {
          self.cn.list = r.connections || []; self.cn.revision = r.revision || ""; self.cn.loaded = true; self.cn.loadError = "";
          var pending = Alpine.store("app").pending;             // somebody else changed something: what waits for a reload is another
          if (pending && pending.revision !== self.cn.revision) ui.changed();
        }).catch(function (e) { self.cn.loaded = true; self.cn.loadError = e.message; });
      },

      cnFound: function () {
        var q = this.cn.q.trim().toLowerCase();
        return this.cn.list.filter(function (c) {
          return !q || [c.name, tr("connections.kind_" + c.type), c.address].concat(c.used_by).join("\n").toLowerCase().indexOf(q) !== -1;
        });
      },
      cnRows: function () {
        var self = this, links = {};
        ((this.run && this.run.connections) || []).forEach(function (l) { links[l.name] = l; });
        return this.cnFound().slice(0, ROWS).map(function (c) {
          var link = links[c.name], state = stateOf(c, link, self);
          return { name: c.name, kind: tr("connections.kind_" + c.type), place: c.address, unused: !c.used_by.length,
                   users: c.used_by.map(function (id) { return { id: id, href: ui.href("stream", id) }; }),
                   dot: "dl-dot dl-dot-" + state[0], state: tr("connections.state_" + state[1]), error: (state[1] !== "changed" && link && link.last_error) || "" };
        });
      },
      cnMore: function () { var n = this.cnFound().length - ROWS; return n > 0 ? tr("connections.more_rows", { n: n }) : ""; },
      cnHasFilter: function () { return this.cn.list.length > FILTER_FROM; },
      cnNone: function () { return this.cn.loaded && !this.cn.loadError && !this.cn.list.length; },
      cnNoneFound: function () { return this.cn.list.length > 0 && !this.cnFound().length; },
      cnError: function () { return this.cn.error || this.cn.loadError; },

      cnNew: function () { this.cnEdit(""); },
      cnEdit: function (name) {
        var self = this;
        this.cn.error = ""; this.cn.ask = "";
        ui.openConnection({ name: name, done: function () {
          self.cnLoad().then(function () {                       // the button of the empty list goes with the first connection
            if (document.activeElement === document.body || document.activeElement.id === "connections-first") focusOn("#connections-new");
          });
        } });
      },

      // ---- delete, with a question; one that a stream sends over is not deleted, and the page says so before the engine does
      cnAskDelete: function (name) { this._cnAsked = document.activeElement; this.cn.error = ""; this.cn.ask = name; ui.focusDialog("connections-confirm"); },
      cnKeep: function () { this.cn.ask = ""; this.cnBack(); },
      // the keyboard goes back to the button that asked, or to the one for a new connection when that one went with its row. The
      // list says which one that is: the other one is drawn a moment longer
      cnBack: function () {
        if (this._cnAsked && this._cnAsked.isConnected) this._cnAsked.focus(); else focusOn(this.cn.list.length ? "#connections-new" : "#connections-first");
      },
      cnAsked: function () { var ask = this.cn.ask; return this.cn.list.filter(function (c) { return c.name === ask; })[0] || { used_by: [] }; },
      cnInUse: function () { return this.cnAsked().used_by.length > 0; },
      cnAskText: function () {
        return this.cnInUse() ? tr("connections.in_use", { name: this.cn.ask, streams: this.cnAsked().used_by.join(", ") }) : tr("connections.confirm_delete", { name: this.cn.ask });
      },
      cnDelete: function () {
        var self = this, name = this.cn.ask;
        this.cn.busy = true; this.cn.error = "";
        call("DELETE", "/api/v1/connections/" + enc(name), { rev: this.cn.revision }).then(function () {
          ui.shellFlash(tr("connections.deleted", { name: name }), "ok"); ui.changed();
        }).catch(function (e) {
          self.cn.error = e.status === 412 || e.status === 428 ? tr("connections.changed_meanwhile") : e.message;
        }).then(function () { self.cn.busy = false; self.cn.ask = ""; return self.cnLoad(); }).then(function () { self.$nextTick(function () { self.cnBack(); }); });
      },
    };
  };

  // ------------------------------------------------------------------------------------------------ the dialog
  window.opentagMixins.connectionDialog = function (ui) {
    var tr = ui.tr, call = ui.call, enc = ui.enc;

    function blank() {
      return { open: false, ready: false, isNew: true, name: "", nameError: "", names: [], types: [], kind: "", revision: "", dirs: [], more: false,
               parts: [{ id: "main", rows: [] }, { id: "more", rows: [] }], general: [], busy: false, test: { busy: false, css: "", text: "" }, done: null };
    }
    // the rows of the form for `kind`, `was` being the value the engine has, filled with the settings `s` and with what is known of the secrets
    function partsOf(kind, s, secrets) {
      var rows = KINDS[kind].map(function (field) {
        var value = s[field.key], first = field.value === undefined ? "" : field.value;
        if (value === undefined || value === null) value = first;
        else if (field.control === "lines") value = value.join("\n");
        else if (field.control !== "check") value = String(value);
        var secret = (field.secret && secrets[field.key]) || {};
        return Object.assign({}, field, { value: value, was: value, first: first, isSet: !!secret.set, keptBy: secret.kept_by || "", error: "", css: field.control === "check" ? "field check" : "field" });
      });
      return [{ id: "main", rows: rows.filter(function (r) { return !r.more; }) }, { id: "more", rows: rows.filter(function (r) { return r.more; }) }];
    }

    return {
      cd: blank(), _onAsk: null, _onRoute: null, _asked: null, _tests: 0, _opened: 0,

      init: function () {
        var self = this;
        this._onAsk = function (ev) { self.cdOpen(ev.detail || {}); };
        window.addEventListener("opentag:connection", this._onAsk);
        ui.routed(this, function () { if (this.cd.open) this.cdClose(); });       // the page below it is another one
      },
      destroy: function () { window.removeEventListener("opentag:connection", this._onAsk); ui.unrouted(this); },

      // `name`: the connection to change, or empty for a new one; `types`: the kinds to choose from; `done(saved)`: after a save,
      // `saved.open` being whether the dialog was still there
      cdOpen: function (what) {
        var self = this, d = blank(), mine = ++this._opened;      // an answer that comes after the dialog was closed is not used
        d.open = true; d.isNew = !what.name; d.name = what.name || ""; d.types = what.types || Object.keys(KINDS); d.done = what.done || null;
        this._asked = document.activeElement; this._tests += 1;
        this.cd = d; ui.focusDialog("cn-dlg");
        var asked = [call("GET", "/api/v1/connections")];
        if (what.name) asked.push(call("GET", "/api/v1/connections/" + enc(what.name)));
        Promise.all(asked).then(function (r) {
          if (mine !== self._opened) return;
          var all = r[0], one = r[1];
          self.cd.revision = all.revision || ""; self.cd.dirs = all.file_dirs || [];
          self.cd.names = (all.connections || []).map(function (c) { return c.name; });
          if (one) { self.cd.revision = one.revision || ""; self.cdFill(one.type, one.settings || {}, one.secrets || {}); }
          else if (d.types.length === 1) self.cdFillNew(d.types[0]);
        }).catch(function (e) { if (mine === self._opened) self.cd.general = [e.message]; }).then(function () {
          if (mine !== self._opened) return;
          self.cd.ready = true;
          var box = document.getElementById("cn-dlg");
          if (self.cd.kind && (document.activeElement === box || !box.contains(document.activeElement))) focusOn("#cn-form input, #cn-form textarea");
        });
      },
      // the keyboard goes back to the button that opened the dialog
      cdClose: function () {
        this.cd = blank(); this._tests += 1; this._opened += 1;
        if (this._asked && this._asked.isConnected) this._asked.focus();
      },

      // ---- the kind first, then the fields of it
      cdKind: function (kind) { return tr("connections.kind_" + kind); },
      cdAbout: function (kind) { return tr("connections.about_" + kind); },
      cdPicking: function () { return this.cd.ready && !this.cd.kind && !this.cd.general.length; },
      cdEditing: function () { return !!this.cd.kind; },
      cdMayPick: function () { return this.cd.isNew && this.cd.types.length > 1; },
      cdPick: function (kind) {
        this.cdFillNew(kind);
        focusOn("#cn-dlg input[name=cn-name]");
      },
      cdPickAgain: function () {
        this.cd.kind = ""; this.cd.general = []; this.cd.nameError = ""; this.cdTouched();
        focusOn("#cn-kinds button");
      },
      // a folder that is allowed is there already
      cdFillNew: function (kind) { this.cdFill(kind, { directory: this.cd.dirs[0] }, {}); },
      cdFill: function (kind, settings, secrets) {
        this.cd.kind = kind; this.cd.parts = partsOf(kind, settings, secrets);
        this.cd.more = this.cd.parts[1].rows.some(function (r) { return r.value !== r.first; });
      },
      cdTitle: function () {
        var d = this.cd;
        if (!d.isNew) return tr("connections.edit_title", { name: d.name, kind: d.kind ? this.cdKind(d.kind) : "" });
        return d.kind ? tr("connections.new_title_kind", { kind: this.cdKind(d.kind) }) : tr("connections.new_title");
      },

      // ---- one field
      cdShows: function (r) { return applies(r.key, valuesOf(this.cd)); },
      cdHasMore: function (part) { var self = this; return part.id === "more" && part.rows.some(function (r) { return self.cdShows(r); }); },
      cdPartOpen: function (part) { return part.id === "main" || this.cd.more; },
      cdMoreOpen: function () { return this.cd.more ? "true" : "false"; },
      cdToggleMore: function () { this.cd.more = !this.cd.more; },
      cdLabel: function (r) { return tr("connections.f_" + r.key); },
      cdOption: function (r, option) { return tr("connections." + r.key + "_" + option); },
      cdIsSet: function (r) { return r.isSet ? tr("connections.is_set") : ""; },
      cdHint: function (r) {
        if (r.isSet && r.key === "password" && this.cd.kind === "mqtt" && !valuesOf(this.cd).username.trim()) return tr("connections.password_goes");
        if (r.isSet) return r.error ? "" : tr(r.keptBy === "environment" ? "connections.kept_environment" : "connections.kept");
        var of = (DATABASES.indexOf(this.cd.kind) !== -1 ? "sql" : this.cd.kind) + "_" + r.key;
        if (r.key === "directory" && !this.cd.dirs.length) return tr("connections.no_dirs");
        if (ui.hasText("connections.hint_" + of)) return tr("connections.hint_" + of, { dirs: this.cd.dirs.join(", ") });
        return ui.hasText("connections.hint_" + r.key) ? tr("connections.hint_" + r.key) : "";
      },
      cdInvalid: function (r) { return r.error ? "true" : null; },
      // a broker has another port for TLS: the usual one follows the box, a port of your own stays
      cdSwitched: function (r) {
        if (r.key !== "tls" || this.cd.kind !== "mqtt") return;
        var other = r.value ? PORTS.plain : PORTS.tls, usual = r.value ? PORTS.tls : PORTS.plain;
        rowsOf(this.cd).forEach(function (p) { if (p.key === "port" && p.value === other) p.value = usual; });
      },
      // the answer of a test is about what was in the form then
      cdTouched: function () { this._tests += 1; this.cd.test = { busy: false, css: "", text: "" }; },

      // ---- the form as a body of a request, or null with the errors at their fields
      cdBody: function () {
        var d = this.cd, v = valuesOf(d), body = { type: d.kind }, bad = false;
        var wrong = function (r, why) { r.error = why; bad = true; };
        d.general = []; d.nameError = "";
        rowsOf(d).forEach(function (r) {
          r.error = "";
          if (!applies(r.key, v)) return;
          if (r.control === "check") { body[r.key] = !!r.value; return; }
          var value = r.control === "password" ? String(r.value) : String(r.value).trim(), number = Number(value);
          if (r.more && value === r.first) return;               // as it is without
          if (r.control === "number" && !(value && Math.floor(number) === number && number >= r.lo && number <= r.hi)) return wrong(r, tr("connections.need_number", { lo: r.lo, hi: r.hi }));
          if (value) body[r.key] = r.control === "number" ? number : r.control === "lines" ? split(value) : value;
          else if (r.need && !r.isSet) wrong(r, tr("connections.need"));
        });
        if (d.kind === "mqtt" && body.password && !body.username) {
          rowsOf(d).forEach(function (r) { if (r.key === "username") wrong(r, tr("connections.need_username")); });
        }
        if (!body.certificate !== !body.private_key) {           // one is of no use without the other
          rowsOf(d).forEach(function (r) { if ((r.key === "certificate" || r.key === "private_key") && !body[r.key]) wrong(r, tr("connections.need")); });
        }
        return bad ? null : body;
      },
      // an error of the engine goes to its field; the others are listed above the form
      cdTakeErrors: function (e) {
        var d = this.cd, v = valuesOf(d), rows = rowsOf(d), detail = e && e.data && e.data.detail;
        if (!Array.isArray(detail)) { d.general = [e && e.message ? e.message : String(e)]; return; }
        detail.forEach(function (x) {
          var key = x.loc && x.loc[0] === "body" ? String(x.loc[1] || "") : "", msg = String(x.msg || "");
          var row = rows.filter(function (r) { return r.key === key && applies(key, v); })[0];
          if (key && msg.indexOf(key + ": ") === 0) msg = msg.slice(key.length + 2);
          // "brokers[1]: must be host or host:port": people count from one, and the field has a name here
          msg = msg.replace(/^(brokers|servers)\[(\d+)\]: /, function (_, of, i) { return tr("connections.nth_server", { n: Number(i) + 1 }) + ": "; });
          // "type the token again: base_url has changed": the field by the name it has here
          msg = msg.replace(/^(type the .*? again: )(\w+)/, function (_, asks, field) { return asks + (ui.hasText("connections.f_" + field) ? tr("connections.f_" + field) : field); });
          if (row) row.error = msg; else if (key === "name") d.nameError = msg; else d.general.push(msg);
        });
      },
      // the first field with an error gets the keyboard, also one that was behind "More settings"
      cdShowErrors: function () {
        if (this.cd.parts[1].rows.some(function (r) { return r.error; })) this.cd.more = true;
        this.$nextTick(function () { focusOn("#cn-dlg [aria-invalid=true]"); });
      },

      // ---- try it: what is in the form, saved or not
      cdTest: function () {
        if (this.cd.test.busy) return;
        var self = this, body = this.cdBody(), mine = ++this._tests;
        var say = function (css, text) { self.cd.test = { busy: false, css: css, text: text }; };
        if (!body) { say("wz-test error", tr("connections.fix_fields")); this.cdShowErrors(); return; }
        if (!this.cd.isNew) body.name = this.cd.name;            // the secrets that are not in the form are those of it
        this.cd.test = { busy: true, css: "wz-test muted", text: tr("ws.testing") };
        call("POST", "/api/v1/connections/_test", { body: body }).then(function (r) {
          if (mine === self._tests) say(r.ok ? "wz-test ok" : "wz-test error", tr(r.ok ? "connections.test_ok" : "connections.test_failed", { message: r.message, ms: r.elapsed_ms }));
        }).catch(function (e) {
          if (mine !== self._tests) return;
          if (e.status !== 422) { say("wz-test error", e.message); return; }
          self.cdTakeErrors(e); self.cdShowErrors(); say("wz-test error", tr("connections.fix_fields"));
        });
      },

      // ---- save
      cdNameProblem: function () {
        var d = this.cd;
        if (!d.isNew) return "";
        d.name = d.name.trim();
        if (!NAME.test(d.name)) return tr(d.name ? "streams.bad_id" : "connections.need_name");
        return d.names.indexOf(d.name) !== -1 ? tr("connections.name_taken", { name: d.name }) : "";
      },
      cdSaveText: function () { return tr(this.cd.busy ? "connections.saving" : "ws.save"); },
      cdSave: function () { if (!this.cd.busy) this.cdSend(true); },
      // `first`: when something else of the configuration changed meanwhile, and not this connection, it is sent once more
      cdSend: function (first) {
        var self = this, d = this.cd, mine = this._opened;
        var body = this.cdBody();
        d.nameError = this.cdNameProblem();
        if (!body || d.nameError) { this.cdShowErrors(); return; }
        body.name = d.name; d.busy = true;
        var over = d.revision, req = d.isNew ? call("POST", "/api/v1/connections", { body: body, rev: over }) : call("PUT", "/api/v1/connections/" + enc(d.name), { body: body, rev: over });
        req.then(function (r) {
          var said = tr(d.isNew ? "connections.created" : "connections.saved", { name: d.name });
          if (r.comments_lost && r.comments_lost.length) said += " " + tr("connections.comments_lost");
          var open = mine === self._opened;                      // who closed it before the answer has gone on with something else
          if (open) self.cdClose();
          ui.shellFlash(said, "ok"); ui.changed();
          if (d.done) d.done({ name: d.name, over: over, revision: r.revision, open: open });
        }).catch(function (e) {
          if (mine !== self._opened) { ui.shellFlash(e.message, "error"); return; }
          self.cd.busy = false;
          if (e.status === 412 || e.status === 428) return self.cdReread(first);
          self.cdTakeErrors(e); self.cdShowErrors();
        });
      },
      // Somebody else changed the configuration. What they changed of this connection comes into the form beside what was typed, and
      // the person looks at it before the next save, which would undo it otherwise.
      cdReread: function (first) {
        var self = this, d = this.cd, mine = this._opened, asked = [call("GET", "/api/v1/connections")];
        if (!d.isNew) asked.push(call("GET", "/api/v1/connections/" + enc(d.name)));
        return Promise.all(asked).then(function (r) {
          if (mine !== self._opened) return;
          var all = r[0], one = r[1];
          d.names = (all.connections || []).map(function (c) { return c.name; });
          d.nameError = self.cdNameProblem();
          if (d.nameError) { self.cdShowErrors(); return; }
          d.general = one ? self.cdMerge(one) : [];
          d.revision = (one || all).revision || "";
          if (d.general.length) return;
          if (first) self.cdSend(false); else d.general = [tr("connections.changed_meanwhile")];
        }).catch(function (e) {
          if (mine === self._opened) d.general = [e.status === 404 ? tr("connections.gone", { name: d.name }) : e.message];
        });
      },
      // Takes over what somebody else saved, but not where something else was typed; says which fields those are.
      cdMerge: function (one) {
        var d = this.cd, self = this, theirs = [], both = [], now = {};
        if (one.type !== d.kind) { this.cdFill(one.type, one.settings || {}, one.secrets || {}); return [tr("connections.changed_by_other", { fields: tr("connections.col_kind") })]; }
        partsOf(one.type, one.settings || {}, one.secrets || {}).forEach(function (part) { part.rows.forEach(function (r) { now[r.key] = r; }); });
        rowsOf(d).forEach(function (r) {
          var n = now[r.key], typed = r.value !== r.was, changed = n.was !== r.was || n.isSet !== r.isSet;
          if (changed && !(typed && r.value === n.value)) (typed ? both : theirs).push(self.cdLabel(r));
          if (changed && r.more) d.more = true;
          if (!typed) r.value = n.value;
          r.was = n.was; r.isSet = n.isSet; r.keptBy = n.keptBy;
        });
        var said = theirs.length ? [tr("connections.changed_by_other", { fields: theirs.join(", ") })] : [];
        return both.length ? said.concat(tr("connections.changed_by_both", { fields: both.join(", ") })) : said;
      },
    };
  };
})();
