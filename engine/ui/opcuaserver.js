// OPC UA Server (docs/northbound/opcua-server/index.md), the page in the manner of the KEPServerEX Project Properties "OPC UA"
// group: what the server is doing against its limits (sessions, subscriptions, monitored items), the limits themselves, the
// security settings and the trusted client certificates ("Trusted Clients"). This file is a mixin: app.js calls
// `window.opentagMixins.opcua(ui)` for the page. `ui` is the little of app.js it needs.
//
// Limits are written to node.yaml (PUT /api/v1/opcua-server/limits) and apply at the next reload. The security settings are
// a node setting, shown here and not changed here; secrets (user names and passwords) are never shown, only how many users.
(function () {
  "use strict";
  var REFRESH_MS = 2000;
  // the limit keys in the order of the form: [key, smallest, largest]
  var LIMITS = [
    ["max_sessions", 1, 100000], ["max_subscriptions_per_session", 1, 100000], ["max_monitored_items", 1, 10000000],
    ["max_monitored_items_per_subscription", 1, 10000000], ["min_publishing_interval_ms", 10, 3600000],
    ["min_sampling_interval_ms", 0, 3600000], ["max_queue_size", 1, 100], ["max_notifications_per_publish", 1, 65536],
    ["max_queued_notifications", 1, 100000], ["max_session_timeout_s", 1, 86400], ["max_references_per_browse", 1, 100000],
  ];
  var SHORT = /^[0-9a-f]{40}$/;

  function pad(n) { return n < 10 ? "0" + n : String(n); }
  function day(iso) {
    if (!iso) return "—";
    var d = new Date(iso);
    return isNaN(d.getTime()) ? iso : d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate());
  }
  // "ab12…" groups of two, as KEPServerEX shows a thumbprint
  function grouped(t) { return SHORT.test(t || "") ? t.toUpperCase().replace(/(..)(?=.)/g, "$1 ") : String(t || "—"); }

  window.opentagMixins = window.opentagMixins || {};

  window.opentagMixins.opcua = function (ui) {
    var tr = ui.tr, call = ui.call;

    function blank() { return LIMITS.map(function (l) { return { key: l[0], lo: l[1], hi: l[2], value: "", error: "" }; }); }

    return {
      tab: "general",
      ua: { loaded: false, supported: true, revision: "", settings: {}, defaults: {}, status: null, error: "" },
      cf: { loaded: false, pki: "", own: null, trusted: [], rejected: [], error: "" },
      rows: blank(), general: [], busy: false, dirty: false, note: "", noteClass: "muted small",

      init: function () {
        var self = this;
        ui.routed(this, this.uaRoute);
        this._stop = ui.poll(function () { return self.uaRefresh(); }, REFRESH_MS);
        this.uaRoute();
      },
      destroy: function () { ui.unrouted(this); },

      uaRoute: function () {
        var r = Alpine.store("app").route;
        if (r.name !== "opcua") return;
        var what = (r.arg || "").split("/")[0];
        this.tab = what === "security" || what === "clients" ? what : "general";
        this.uaLoad();
        if (this.tab === "clients") this.uaCerts();
      },
      uaSelected: function (name) { return this.tab === name ? "page" : null; },
      uaTab: function (name) { return this.tab === name; },

      // ---- who may do what
      uaMayEdit: function () { return ui.may("node.settings") && this.ua.supported; },
      uaMayTrust: function () { return ui.may("node.settings") && !this.uaManaged(); },
      // a folder of trusted certificates kept by other means (trusted_certs_dir) is not edited from here
      uaManaged: function () { var sec = (this.ua.status && this.ua.status.security) || {}; return !!sec.trusted_certs_dir; },

      // ---- loading
      uaLoad: function () {
        var self = this;
        return call("GET", "/api/v1/opcua-server").then(function (r) {
          self.ua.revision = r.revision || ""; self.ua.settings = r.settings || {}; self.ua.defaults = r.defaults || {};
          self.ua.status = r.status || null; self.ua.loaded = true; self.ua.error = "";
          if (!self.dirty) self.uaFill();
        }).catch(function (e) {
          if (e && e.status === 404) self.ua.supported = false; else self.ua.error = e && e.message ? e.message : String(e);
          self.ua.loaded = true;
        });
      },
      uaRefresh: function () {
        var self = this;
        if (Alpine.store("app").route.name !== "opcua") return Promise.resolve();
        return call("GET", "/api/v1/opcua-server/status").then(function (s) {
          self.ua.status = s;
          if (self.tab === "clients") return self.uaCerts();
        }).catch(function () { /* the next tick tries again */ });
      },
      uaFill: function () {
        var self = this;
        this.rows.forEach(function (r) { r.value = String(self.ua.settings[r.key]); r.error = ""; });
      },
      uaCerts: function () {
        var self = this, sec = (this.ua.status && this.ua.status.security) || null;
        // a server that offers only the None policy has no certificates: say so without asking (the API answers 409)
        if (sec && Array.isArray(sec.policies) && !sec.policies.some(function (p) { return p !== "None"; })) {
          this.cf.loaded = true; this.cf.own = null; this.cf.trusted = []; this.cf.rejected = [];
          this.cf.error = tr("opcua.certs_none_secure");
          return Promise.resolve();
        }
        return call("GET", "/api/v1/opcua-server/certificates").then(function (r) {
          self.cf.pki = r.pki_dir || ""; self.cf.own = r.own || null; self.cf.trusted = r.trusted || []; self.cf.rejected = r.rejected || [];
          self.cf.error = ""; self.cf.loaded = true;
        }).catch(function (e) {
          self.cf.loaded = true;
          self.cf.error = e && e.data && e.data.detail ? String(e.data.detail) : (e && e.message ? e.message : String(e));
        });
      },

      // ---- status (against the limits)
      uaState: function () {
        var s = this.ua.status;
        if (!s) return "—";
        if (!s.enabled) return tr("opcua.state_disabled");
        return tr(s.running ? "opcua.state_running" : "opcua.state_stopped");
      },
      uaLastError: function () { var s = this.ua.status; return s && s.last_error ? s.last_error : ""; },
      uaEndpoint: function () { var s = this.ua.status; return s && s.endpoint ? s.endpoint : "—"; },
      // [id, label, now, limit] for the counters that have a limit
      uaCounters: function () {
        var s = this.ua.status;
        if (!s || !s.sessions || !s.subscriptions || !s.monitored_items) return [];       // the counters exist only while the server runs
        var one = function (id, now, max) { return { id: id, label: tr("opcua.cnt_" + id), now: now, max: max === undefined || max === null ? "—" : max }; };
        return [
          one("sessions", s.sessions.current, s.sessions.max),
          one("subscriptions", s.subscriptions.current, s.subscriptions.max_per_session),
          one("items", s.monitored_items.current, s.monitored_items.max),
        ];
      },
      uaFacts: function () {
        var s = this.ua.status;
        if (!s || !s.monitored_items) return [];
        return [
          { id: "refused", label: tr("opcua.fact_refused"), value: s.monitored_items.refused },
          { id: "dynamic", label: tr("opcua.fact_dynamic"), value: s.dynamic_tags ? s.dynamic_tags.current : 0 },
          { id: "dynamic-refused", label: tr("opcua.fact_dynamic_refused"), value: s.dynamic_tags ? Object.values(s.dynamic_tags.refused || {}).reduce(function (a, b) { return a + b; }, 0) : 0 },
          { id: "auth", label: tr("opcua.fact_auth"), value: s.auth_failures },
          { id: "rejected", label: tr("opcua.fact_rejected"), value: s.rejected_requests },
          { id: "security", label: tr("opcua.fact_security"), value: s.security_rejected_requests },
        ];
      },
      uaLabel: function (r) { return tr("opcua.lim_" + r.key); },
      uaDefault: function (r) { var d = this.ua.defaults[r.key]; return d === undefined || d === null ? "" : tr("opcua.default", { value: String(d) }); },
      uaRange: function (r) { return tr("opcua.range", { lo: r.lo, hi: r.hi }); },
      uaNoteText: function () { return this.note; },

      // ---- security (read only)
      uaSecurity: function () {
        var sec = (this.ua.status && this.ua.status.security) || {};
        var yn = function (b) { return tr(b ? "common.yes" : "common.no"); };
        var policies = (sec.policies || []).join(", ") || "—";
        return [
          { id: "policies", label: tr("opcua.sec_policies"), value: policies },
          { id: "none", label: tr("opcua.sec_none"), value: yn(sec.none_offered) },
          { id: "anonymous", label: tr("opcua.sec_anonymous"), value: yn(sec.anonymous) },
          { id: "dynamic-anonymous", label: tr("opcua.sec_dynamic_anonymous"), value: yn(sec.dynamic_tags_anonymous) },
          { id: "users", label: tr("opcua.sec_users"), value: String(sec.users === undefined ? "—" : sec.users) },
          { id: "x509", label: tr("opcua.sec_x509"), value: yn(sec.x509_users) },
          { id: "writers", label: tr("opcua.sec_writers"), value: sec.writers ? String(sec.writers) : tr("opcua.sec_writers_none") },
          { id: "remote", label: tr("opcua.sec_remote"), value: yn(sec.allow_insecure_remote) },
          { id: "trust", label: tr("opcua.sec_trust"), value: yn(sec.trust_required) },
          { id: "pki", label: tr("opcua.sec_pki"), value: sec.pki_dir || sec.trusted_certs_dir || tr("opcua.sec_pki_default") },
        ];
      },
      uaNoneWarning: function () { var sec = (this.ua.status && this.ua.status.security) || {}; return !!sec.none_offered; },

      // ---- the limits form
      uaEdited: function () { this.dirty = true; this.note = ""; },
      uaToBody: function () {
        var body = {}, bad = false, self = this;
        this.rows.forEach(function (r) {
          var text = String(r.value).trim(), n = Number(text);
          r.error = "";
          if (!text || !isFinite(n) || Math.floor(n) !== n || n < r.lo || n > r.hi) { r.error = tr("opcua.bad_number", { lo: r.lo, hi: r.hi }); bad = true; return; }
          if (n !== self.ua.settings[r.key]) body[r.key] = n;
        });
        return bad ? null : body;
      },
      uaSave: function () {
        var self = this, body = this.uaToBody();
        this.general = [];
        if (!body) return;
        if (!Object.keys(body).length) { this.note = tr("opcua.nothing_changed"); this.noteClass = "muted small"; return; }
        this.busy = true;
        call("PUT", "/api/v1/opcua-server/limits", { body: body, rev: this.ua.revision }).then(function () {
          self.dirty = false;
          ui.shellFlash(tr("opcua.saved"));
          ui.changed();
          return self.uaLoad();
        }).catch(function (e) {
          if (e && (e.status === 412 || e.status === 428)) { self.general = [tr("opcua.changed_meanwhile")]; self.dirty = false; return self.uaLoad(); }
          var detail = e && e.data && e.data.detail;
          self.general = Array.isArray(detail) ? detail.map(function (x) { return x.msg || String(x); }) : [detail ? String(detail) : (e && e.message ? e.message : String(e))];
        }).then(function () { self.busy = false; });
      },
      uaSaveText: function () { return tr(this.busy ? "opcua.saving" : "opcua.save"); },
      uaRevert: function () { this.dirty = false; this.general = []; this.uaFill(); },

      // ---- trusted clients
      uaCertRows: function (state) { return state === "trusted" ? this.cf.trusted : this.cf.rejected; },
      uaDay: day,
      uaThumb: grouped,
      uaCertName: function (c) { return c.common_name || c.file || "—"; },
      uaCertState: function (c) {
        if (c.error) return tr("opcua.cert_unreadable");
        if (c.expired) return tr("opcua.cert_expired");
        if (c.not_yet_valid) return tr("opcua.cert_not_yet");
        return tr("opcua.cert_valid");
      },
      uaCertAct: function (c, action) {
        var self = this, tp = c.thumbprint;
        if (!tp) return;
        var path = "/api/v1/opcua-server/certificates/" + tp;
        var run = action === "delete" ? call("DELETE", path) : call("POST", path + "/" + action);
        run.then(function () {
          ui.shellFlash(tr("opcua.cert_" + action + "_done", { name: self.uaCertName(c) }));
          return self.uaCerts();
        }).catch(function (e) {
          self.cf.error = e && e.data && e.data.detail ? String(e.data.detail) : (e && e.message ? e.message : String(e));
        });
      },
    };
  };
})();
