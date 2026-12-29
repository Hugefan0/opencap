/* opentag web UI: the Trace tab of the event log pane (#137, D-783): the protocol trace of the OPC UA server.
 * A mixin of `traceView` (app.js). The page does not load this file: the tab does, when it is opened the first time (app.js).
 * The trace is read every second. Pausing stops the reading only; the engine goes on catching. What is shown can be saved as
 * JSONL, and such a file is read here, in the browser: nothing of it is sent anywhere.
 */
(function () {
  "use strict";
  window.opentagMixins = window.opentagMixins || {};
  window.opentagMixins.trace = function (ui) {
    var call = ui.call, tr = ui.tr, poll = ui.poll;
    var URL_ = "/api/v1/diagnostics/north/opcua/trace";
    var LIVE_MAX = 2000, FILE_MAX = 5000, SETS_KEY = "opentag.trace.filters";

    function savedSets() {
      try { return cleanSets(JSON.parse(localStorage.getItem(SETS_KEY) || "[]")); } catch (e) { return []; }
    }
    function cleanSets(list) {
      if (!Array.isArray(list)) return [];
      return list.filter(function (s) { return s && typeof s.name === "string" && s.name && Array.isArray(s.hide); })
        .map(function (s) { return { name: s.name, hide: s.hide.map(String) }; });
    }
    function storeSets(sets) { try { localStorage.setItem(SETS_KEY, JSON.stringify(sets)); } catch (e) { /* blocked: kept until the page goes */ } }
    function download(name, type, text) {
      var a = document.createElement("a");
      a.href = URL.createObjectURL(new Blob([text], { type: type }));
      a.download = name;
      document.body.appendChild(a); a.click(); a.remove();
      setTimeout(function () { URL.revokeObjectURL(a.href); }, 1000);
    }
    // one entry as the row that shows it; `e` is kept as it came, for the export
    function row(e, i) {
      var nodes = Array.isArray(e.nodes) ? e.nodes : [];
      var named = nodes.map(function (n) {
        return String(n.node) + (n.value !== undefined ? " = " + n.value : "") + (n.status !== undefined && n.status !== "Good" ? " [" + n.status + "]" : "");
      }).join("; ");
      var more = (e.node_count || 0) - nodes.length;
      var r = {
        key: e.seq !== undefined ? "s" + e.seq : "f" + i, raw: e,
        time: String(e.time || "").slice(11, 23),
        service: e.service || (e.kind === "dropped" ? "" : "?"),
        session: e.session === null || e.session === undefined ? "" : String(e.session),
        user: e.user || "", status: e.status || "",
        ms: typeof e.duration_ms === "number" ? e.duration_ms.toFixed(2) : "",
        nodes: named + (more > 0 ? " " + tr("trace.more_nodes", { n: more }) : ""),
        note: e.note || "",
        bad: e.kind === "dropped" || (!!e.status && String(e.status).indexOf("Good") !== 0)
      };
      r.short = [r.time, r.service, r.session, r.user, r.status].join(" ");
      r.long = [r.short, e.time, e.request_handle, r.nodes, r.note].join(" ");
      return r;
    }

    return {
      tc: {
        running: false, status: "", endsAt: "", dropped: 0, startedAt: "", rows: [], after: 0, paused: false, error: "", busy: false,
        minutes: 10, values: false, file: null, hide: [], sets: savedSets(), set: "", setName: "",
        find: "", matchCase: false, details: false, at: ""
      },
      init: function () {
        var self = this;
        this.tcRead();
        this._stopPoll = poll(function () { return self.tcRead(); }, 1000);
      },
      destroy: function () { if (this._stopPoll) this._stopPoll(); },

      // ---- the engine
      tcRead: function () {
        var self = this, c = this.tc;
        var hold = c.paused || !!c.file;
        return call("GET", URL_ + "?after=" + c.after + "&limit=" + (hold ? 1 : LIVE_MAX)).then(function (r) {
          self.tcStatus(r);
          if (hold || c.paused || c.file) return;
          var started = r.started_at || "";
          if (started !== c.startedAt) {                  // another trace than the one shown: begin again
            c.startedAt = started; c.rows = [];
            if (c.after) { c.after = 0; return self.tcRead(); }
          }
          if (r.items.length) {
            c.rows = c.rows.concat(r.items.map(row)).slice(-LIVE_MAX);
            c.after = r.next;
          }
          c.error = "";
        }).catch(function (e) { c.error = e.message; });
      },
      tcStatus: function (r) {
        var c = this.tc;
        c.running = !!r.running; c.dropped = r.dropped || 0;
        c.endsAt = String(r.ends_at || "").slice(11, 19);
        c.status = c.running ? tr("trace.running", { time: c.endsAt, who: r.started_by || "" }) : tr("trace.stopped");
      },
      tcStart: function () {
        var self = this, c = this.tc, minutes = Math.round(Number(c.minutes));
        if (!(minutes >= 1 && minutes <= 60)) { c.error = tr("trace.bad_minutes"); return; }
        c.busy = true; c.error = "";
        call("POST", URL_, { body: { duration_s: minutes * 60, include_values: c.values } }).then(function (r) {
          c.busy = false; c.file = null; c.paused = false; c.rows = []; c.after = 0; c.startedAt = r.started_at || "";
          self.tcStatus(r);
        }).catch(function (e) { c.busy = false; c.error = e.message; });
      },
      tcStop: function () {
        var self = this, c = this.tc;
        c.busy = true; c.error = "";
        call("DELETE", URL_).then(function (r) { c.busy = false; self.tcStatus(r); return self.tcRead(); })
          .catch(function (e) { c.busy = false; c.error = e.message; });
      },
      tcPause: function () { this.tc.paused = !this.tc.paused; if (!this.tc.paused) this.tcRead(); },
      tcPauseText: function () { return tr(this.tc.paused ? "trace.live" : "trace.pause"); },
      tcModeText: function () {
        var c = this.tc;
        if (c.file) return tr("trace.file_shown", { name: c.file.name }) + " " + tr(c.file.filtered ? "trace.file_filtered" : "trace.file_whole") + (c.file.cut ? " " + tr("trace.file_cut", { n: FILE_MAX }) : "");
        return c.paused ? tr("trace.paused") : "";
      },
      tcDroppedText: function () { return this.tc.dropped && !this.tc.file ? tr("trace.dropped", { n: this.tc.dropped }) : ""; },

      // ---- the filter by service
      tcServices: function () {
        var c = this.tc, seen = {};
        c.rows.forEach(function (r) { if (r.service) seen[r.service] = true; });
        c.hide.forEach(function (s) { seen[s] = true; });
        return Object.keys(seen).sort();
      },
      tcShows: function (service) { return this.tc.hide.indexOf(service) === -1; },
      tcToggle: function (service) {
        var c = this.tc;
        c.hide = this.tcShows(service) ? c.hide.concat([service]) : c.hide.filter(function (s) { return s !== service; });
        c.set = "";
      },
      tcShowAll: function () { this.tc.hide = []; this.tc.set = ""; },
      tcRows: function () {
        var hide = this.tc.hide;
        return this.tc.rows.filter(function (r) { return !r.service || hide.indexOf(r.service) === -1; });
      },
      tcCount: function () { return tr("trace.count", { shown: this.tcRows().length, all: this.tc.rows.length }); },
      tcSaveSet: function () {
        var c = this.tc, name = c.setName.trim();
        if (!name) return;
        c.sets = c.sets.filter(function (s) { return s.name !== name; }).concat([{ name: name, hide: c.hide.slice() }]);
        c.set = name; c.setName = "";
        storeSets(c.sets);
      },
      tcPickSet: function () {
        var c = this.tc, found = c.sets.filter(function (s) { return s.name === c.set; })[0];
        if (found) c.hide = found.hide.slice();
      },
      tcDeleteSet: function () {
        var c = this.tc;
        c.sets = c.sets.filter(function (s) { return s.name !== c.set; });
        c.set = "";
        storeSets(c.sets);
      },
      tcExportSets: function () { download("opentag-trace-filters.json", "application/json", JSON.stringify(this.tc.sets, null, 2) + "\n"); },
      tcImportSets: function (ev) {
        var c = this.tc, f = ev.target.files[0];
        ev.target.value = "";
        if (!f) return;
        f.text().then(function (text) {
          var got = [];
          try { got = cleanSets(JSON.parse(text)); } catch (e) { got = []; }
          if (!got.length) { c.error = tr("trace.bad_filters"); return; }
          var names = got.map(function (s) { return s.name; });
          c.sets = c.sets.filter(function (s) { return names.indexOf(s.name) === -1; }).concat(got);
          c.error = "";
          storeSets(c.sets);
        });
      },

      // ---- files
      tcExport: function () {
        var rows = this.tcRows(), c = this.tc;
        var head = { opentag_trace: 1, filtered: c.hide.length > 0 || !!(c.file && c.file.filtered), hidden_services: c.hide, entries: rows.length };
        var lines = [head].concat(rows.map(function (r) { return r.raw; })).map(function (o) { return JSON.stringify(o); });
        var stamp = new Date().toISOString().replace(/[-:]/g, "").slice(0, 15);
        download("opentag-trace-" + stamp + ".jsonl", "application/x-ndjson", lines.join("\n") + "\n");
      },
      tcOpenFile: function (ev) {
        var c = this.tc, f = ev.target.files[0];
        ev.target.value = "";
        if (!f) return;
        f.text().then(function (text) {
          var entries = [], filtered = false, bad = 0;
          text.split("\n").forEach(function (line, n) {
            if (!line.trim() || bad) return;
            var o = null;
            try { o = JSON.parse(line); } catch (e) { o = null; }
            if (!o || typeof o !== "object" || Array.isArray(o)) bad = n + 1;
            else if (o.opentag_trace) filtered = !!o.filtered;
            else if (typeof o.kind !== "string") bad = n + 1;
            else entries.push(o);
          });
          if (bad) { c.error = tr("trace.bad_file", { line: bad }); return; }
          c.file = { name: f.name, filtered: filtered, cut: entries.length > FILE_MAX };
          c.rows = entries.slice(0, FILE_MAX).map(row);
          c.hide = []; c.set = ""; c.at = ""; c.error = "";
        });
      },
      tcCloseFile: function () {
        var c = this.tc;
        c.file = null; c.rows = []; c.after = 0; c.startedAt = ""; c.at = "";
        this.tcRead();
      },

      // ---- find
      tcHits: function () {
        var c = this.tc, what = c.matchCase ? c.find : c.find.toLowerCase();
        if (!what) return [];
        return this.tcRows().filter(function (r) {
          var text = c.details ? r.long : r.short;
          return (c.matchCase ? text : text.toLowerCase()).indexOf(what) !== -1;
        });
      },
      tcFound: function () {
        var c = this.tc;
        if (!c.find) return "";
        var hits = this.tcHits(), at = hits.map(function (r) { return r.key; }).indexOf(c.at);
        return tr("trace.found", { n: at + 1, all: hits.length });
      },
      tcStep: function (by) {
        var c = this.tc, hits = this.tcHits();
        if (!hits.length) { c.at = ""; return; }
        var at = hits.map(function (r) { return r.key; }).indexOf(c.at);
        at = at < 0 ? (by > 0 ? 0 : hits.length - 1) : (at + by + hits.length) % hits.length;
        c.at = hits[at].key;
        // a person who is looking at a row does not want it to move away
        if (!c.file) c.paused = true;
        var key = c.at;
        setTimeout(function () {
          var el = document.querySelector("#tc-rows tr[data-key='" + key + "']");
          if (el) el.scrollIntoView({ block: "nearest" });
        }, 0);
      },
      tcNext: function () { this.tcStep(1); },
      tcPrevious: function () { this.tcStep(-1); },
      tcRowClass: function (r) { return (r.bad ? "tc-bad " : "") + (r.key === this.tc.at ? "tc-at" : ""); }
    };
  };
})();
