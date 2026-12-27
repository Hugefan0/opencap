// The pages Settings and History (ADR-0024). Settings: those of the node, one by one with what each may be, or as the text they are
// written in. History: who changed the configuration, what a version changed, and going back to one. What a page may not change is
// shown with the reason. This file is two mixins: app.js calls `window.opentagMixins.settings(ui)` and `.history(ui)`.
(function () {
  "use strict";
  var PAGE = 50;

  window.opentagMixins = window.opentagMixins || {};

  function isSame(a, b) { return JSON.stringify(a) === JSON.stringify(b); }

  window.opentagMixins.settings = function (ui) {
    var tr = ui.tr, hasText = ui.hasText, call = ui.call, PATH = "/api/v1/node/settings";

    // a value as the field shows it; "" is the default
    function shown(value) { return value === null || value === undefined ? "" : Array.isArray(value) ? value.join("\n") : String(value); }
    function isNumber(kind) { return kind === "integer" || kind === "number" || kind === "list of integer"; }
    // what was typed, as the API takes it; what is no number goes as it is, and the engine says what is wrong
    function typed(kind, text) {
      var one = function (t) { return isNumber(kind) && t !== "" && isFinite(Number(t)) ? Number(t) : t; };
      if (kind.indexOf("list of ") === 0) {
        var list = text.split(/[\n,]/).map(function (t) { return t.trim(); }).filter(Boolean).map(one);
        return list.length ? list : null;
      }
      var t = text.trim();
      return t === "" ? null : kind === "boolean" ? t === "true" : one(t);
    }

    return {
      revision: "", settings: null, text: "", problem: "", loadError: "", q: "", asText: false,
      // what was typed: by path, and the whole text
      edits: {}, newText: "", errors: {}, error: "", busy: false,

      init: function () { ui.routed(this, this.load); this.load(); },
      destroy: function () { ui.unrouted(this); },
      load: function () {
        var self = this;
        if (!ui.may("node.settings")) { this.settings = null; return Promise.resolve(); }
        return call("GET", PATH).then(function (r) {
          var hadText = self.newText !== self.text;
          self.revision = r.revision; self.settings = r.settings; self.text = r.text; self.problem = r.problem || ""; self.loadError = "";
          if (!hadText) self.newText = r.text;
        }).catch(function (e) { self.loadError = e.message; });
      },
      isLoaded: function () { return ui.may("node.settings") && this.settings !== null; },

      // --- the form
      blocks: function () {
        var q = this.q.trim().toLowerCase(), out = [], by = {}, self = this;
        (this.settings || []).forEach(function (s) {
          if (q && (s.path + " " + (s.title || "") + " " + (s.about || "")).toLowerCase().indexOf(q) === -1) return;
          var key = s.path.indexOf(".") === -1 ? "node" : s.path.split(".")[0];
          if (!by[key]) { by[key] = { key: key, settings: [] }; out.push(by[key]); }
          by[key].settings.push(s);
        });
        out.sort(function (a, b) { return (b.key === "node") - (a.key === "node"); });
        out.forEach(function (b) { b.open = !!q || b.settings.some(function (s) { return self.isEdited(s); }); });
        return out;
      },
      blockText: function (b) { return hasText("settings.block_" + b.key) ? tr("settings.block_" + b.key) : b.key; },
      changedIn: function (b) {
        var n = b.settings.filter(function (s) { return s.value !== null; }).length;
        return n ? tr("settings.set_n", { n: n }) : "";
      },
      name: function (s) { return s.title || s.path; },
      id: function (s) { return "set-" + s.path.replace(/\./g, "-"); },
      lock: function (s) {
        if (s.locked && s.path.indexOf("writes.") === 0) return tr("writes.locked_" + s.locked);
        if (s.locked) return hasText("settings.locked_" + s.locked) ? tr("settings.locked_" + s.locked) : s.locked;
        if (s.path.indexOf("writes.") === 0 && !ui.may("writes.switch")) return tr("writes.settings_locked");
        return s.kind === "other" ? tr("settings.in_text") : "";
      },
      is: function (s, what) {
        var kind = s.kind === "other" ? "other" : s.choices || s.kind === "boolean" ? "pick" : s.kind.indexOf("list of ") === 0 ? "list" : "line";
        return kind === what;
      },
      picks: function (s) {
        var all = s.kind === "boolean" ? ["true", "false"] : s.choices.filter(function (c) { return c !== null; }).map(String);
        return all.map(function (v) { return { v: v, text: s.kind === "boolean" ? tr(v === "true" ? "settings.on" : "settings.off") : v }; });
      },
      value: function (s) { return this.edits[s.path] === undefined ? shown(s.value) : this.edits[s.path]; },
      defaultText: function (s) {
        var d = s.default;
        if (d === null || d === undefined || shown(d) === "") return tr("settings.default_none");
        return tr("settings.default", { value: d === true ? tr("settings.on") : d === false ? tr("settings.off") : Array.isArray(d) ? d.join(", ") : d });
      },
      rangeText: function (s) {
        return s.least === null || s.least === undefined || s.most === null || s.most === undefined ? "" : tr("settings.range", { least: s.least, most: s.most });
      },
      complexText: function (s) { return s.value === null ? "–" : tr("settings.entries", { n: Object.keys(s.value).length }); },
      isEdited: function (s) { return this.edits[s.path] !== undefined; },
      edit: function (s, text) {
        var edits = Object.assign({}, this.edits);
        edits[s.path] = text;
        if (isSame(typed(s.kind, text), s.value)) delete edits[s.path];
        this.edits = edits;
      },
      errorOf: function (s) { return this.errors[s.path] || ""; },
      count: function () { return Object.keys(this.edits).length; },
      isDirty: function () { return this.asText ? this.newText !== this.text : this.count() > 0; },
      saveText: function () { return this.asText ? tr("settings.save_text") : tr("settings.save", { n: this.count() }); },
      show: function (asText) { this.asText = asText; this.error = ""; this.errors = {}; },
      discard: function () { this.edits = {}; this.newText = this.text; this.error = ""; this.errors = {}; },
      save: function () {
        var self = this, kinds = {}, body = {}, asText = this.asText, send;
        if (this.busy || !this.isDirty()) return;
        this.settings.forEach(function (s) { kinds[s.path] = s.kind; });
        Object.keys(this.edits).forEach(function (path) { body[path] = typed(kinds[path], self.edits[path]); });
        this.busy = true; this.error = ""; this.errors = {};
        if (asText) send = call("PUT", PATH, { body: { text: this.newText }, rev: this.revision });
        else send = call("PATCH", PATH, { body: body, rev: this.revision });
        send.then(function (r) {
          // nothing is typed any more, so the text that is loaded next is shown
          self.edits = {}; self.text = ""; self.newText = "";
          ui.changed();
          ui.shellFlash(tr((r.comments_lost || []).length ? "settings.saved_without_comments" : "settings.saved"), "ok");
        }).catch(function (e) {
          var errors = {};
          Object.keys(body).forEach(function (path) { if (e.message.indexOf(path) !== -1) errors[path] = e.message; });
          self.errors = errors;
          self.error = e.status === 412 ? tr("settings.stale") : e.message;
          if (e.status === 412) return self.load();
        }).then(function () { self.busy = false; if (!self.error) return self.load(); });
      }
    };
  };

  window.opentagMixins.history = function (ui) {
    var tr = ui.tr, hasText = ui.hasText, call = ui.call, PATH = "/api/v1/config/versions";
    function none() { return { open: false, going: false, row: null, detail: null, writes: "", busy: false, error: "" }; }
    function count(c) { return c ? c.changes.length + c.more : 0; }

    return {
      versions: null, more: false, loadError: "", dlg: none(),

      init: function () { ui.routed(this, this.load); this.load(); },
      destroy: function () { ui.unrouted(this); },
      allowed: function () { return ui.may("project.edit") || ui.may("node.settings"); },
      load: function () { this.versions = this.versions || null; return this.fetch(""); },
      older: function () { return this.fetch("&before=" + this.versions[this.versions.length - 1].id); },
      fetch: function (after) {
        var self = this;
        if (!this.allowed()) { this.versions = null; return Promise.resolve(); }
        return call("GET", PATH + "?limit=" + PAGE + after).then(function (r) {
          self.versions = after ? self.versions.concat(r.versions) : r.versions; self.more = r.more; self.loadError = "";
        }).catch(function (e) { self.loadError = e.message; });
      },
      isLoaded: function () { return this.allowed() && this.versions !== null; },
      when: function (v) { return v.time.replace("T", " ").replace("Z", ""); },
      viaText: function (v) { return hasText("history.via_" + v.via) ? tr("history.via_" + v.via) : v.via; },
      isNow: function (v) { return !!this.versions.length && this.versions[0].id === v.id; },

      // --- one version
      look: function (v) {
        var self = this;
        this.dlg = Object.assign(none(), { open: true, row: v });
        ui.focusDialog("history-dlg");
        call("GET", PATH + "/" + v.id).then(function (r) { if (self.dlg.row === v) self.dlg.detail = r; }).catch(function (e) { self.dlg.error = e.message; });
      },
      close: function () { this.dlg = none(); },
      title: function () { return this.dlg.row ? tr(this.dlg.going ? "history.title_back" : "history.title", { id: this.dlg.row.id }) : ""; },
      isRead: function () { return !!this.dlg.detail; },
      told: function () { var d = this.dlg.detail; return d ? (this.dlg.going ? d.to_go_back : d.changed) : null; },
      changes: function () {
        var t = this.told(), out = [], self = this;
        if (!t) return out;
        [t.project, t.node].forEach(function (part) {
          (part ? part.changes : []).forEach(function (c) {
            var gone = c.new === null, isNew = c.old === null;
            out.push({ path: c.path, text: gone ? tr("history.gone") : isNew ? tr("history.added", { value: self.short(c.new) }) : self.short(c.old) + " → " + self.short(c.new) });
          });
        });
        return out;
      },
      moreText: function () {
        var t = this.told(), n = t ? count(t.project) + count(t.node) - this.changes().length : 0;
        return n > 0 ? tr("history.more_changes", { n: n }) : "";
      },
      noChange: function () { return this.isRead() && !this.changes().length; },
      hidesNode: function () { return this.isRead() && !ui.may("node.settings"); },
      writeList: function () { var t = this.dlg.going ? this.told() : null; return t ? t.writes : []; },
      writeText: function () {
        var all = this.writeList();
        return all.slice(0, 10).map(function (w) { return w === "writes" ? tr("writes.of_the_node") : w; }).join(", ") + (all.length > 10 ? " … (" + all.length + ")" : "");
      },
      canGoBack: function () { return this.isRead() && !this.dlg.going && !this.dlg.detail.in_force; },
      goBack: function () { this.dlg.going = true; this.dlg.writes = ""; this.dlg.error = ""; },
      canRestore: function () { return this.dlg.going && !this.dlg.busy && (!this.writeList().length || !!this.dlg.writes); },
      restore: function () {
        var self = this, d = this.dlg, id = d.row.id;
        if (!this.canRestore()) return;
        d.busy = true; d.error = "";
        // with the revision that the list of differences was made with: a save since then refuses it
        call("POST", PATH + "/" + id + "/restore", {
          body: d.writes ? { writes: d.writes } : {}, rev: d.detail.current_revision
        }).then(function (r) {
          self.close();
          ui.changed();
          ui.shellFlash(tr("history.done", { id: id }) + (r.warnings || []).filter(function (w) { return / stays as it is now/.test(w); }).map(function (w) { return " " + w + "."; }).join(""), "ok");
          return self.load();
        }).catch(function (e) { d.error = e.status === 412 ? tr("history.stale") : e.message; }).then(function () { d.busy = false; });
      },
      canTake: function (name) { return this.isRead() && ui.may(name === "node.yaml" ? "node.settings" : "project.edit"); },
      take: function (name) {
        var d = this.dlg;
        call("GET", PATH + "/" + d.row.id + "/files/" + name, { asText: true }).then(function (text) {
          var a = document.createElement("a");
          a.href = URL.createObjectURL(new Blob([text], { type: name === "node.yaml" ? "application/yaml" : "application/json" }));
          a.download = name;
          document.body.appendChild(a); a.click();
          setTimeout(function () { URL.revokeObjectURL(a.href); a.remove(); }, 1000);
        }).catch(function (e) { d.error = e.message; });
      }
    };
  };
})();
