// North servers (docs/northbound/): what the Modbus TCP server, the IEC 60870-5-104 server and the DNP3 outstation are doing,
// one card each, in the manner of the OPC UA Server page: that it listens (or why it does not), the port, the points it serves,
// the connections of SCADA clients, the requests answered and refused (a control, command or write that arrives is refused
// and counted on its own), and the counters of the protocol. This file is a mixin: app.js calls
// `window.opentagMixins.north(ui)` for the page. `ui` is the little of app.js it needs.
//
// Read only. The settings of these servers stay in node.yaml (modbus_server, iec104_server, dnp3_server) and apply at the next
// reload; the OPC UA server has its own page and shows here as a line.
(function () {
  "use strict";
  var REFRESH_MS = 2000;
  var DOCS = "https://openscada-projects.github.io/OpenTag/northbound/";
  // the servers in the order of the page: id (the plugin kind and the route), documentation page
  var SERVERS = [
    { id: "modbus", doc: "modbus-server/" },
    { id: "iec104", doc: "iec104-server/" },
    { id: "dnp3", doc: "dnp3-outstation/" },
  ];

  function pad(n) { return n < 10 ? "0" + n : String(n); }
  // a time as the operator reads it: the date and the time of day in this browser's zone
  function stamp(iso) {
    if (!iso) return "—";
    var d = new Date(iso);
    if (isNaN(d.getTime())) return iso;
    return d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate()) + " " + pad(d.getHours()) + ":" + pad(d.getMinutes()) + ":" + pad(d.getSeconds());
  }
  function num(v) { return v === undefined || v === null ? "—" : String(v); }
  function count(o, key) { return o && o[key] !== undefined && o[key] !== null ? o[key] : 0; }

  window.opentagMixins = window.opentagMixins || {};

  window.opentagMixins.north = function (ui) {
    var tr = ui.tr, call = ui.call;

    return {
      st: { modbus: null, iec104: null, dnp3: null },
      summary: [], loaded: false, error: "",

      init: function () {
        var self = this;
        ui.routed(this, this.nsRefresh);
        this._stop = ui.poll(function () { return self.nsRefresh(); }, REFRESH_MS);
        this.nsRefresh();
      },
      destroy: function () { ui.unrouted(this); },

      // ---- loading
      nsRefresh: function () {
        var self = this;
        if (Alpine.store("app").route.name !== "north") return Promise.resolve();
        var one = function (s) {
          return call("GET", "/api/v1/" + s.id + "-server/status").then(function (r) { self.st[s.id] = r; }).catch(function (e) {
            if (e && e.status === 404) self.st[s.id] = null; else throw e;
          });
        };
        return Promise.all(SERVERS.map(one).concat([call("GET", "/api/v1/north-servers").then(function (r) { self.summary = r.items || []; })])).then(function () {
          self.error = ""; self.loaded = true;
        }).catch(function (e) {
          self.loaded = true;
          self.error = e && e.message ? e.message : String(e);
        });
      },

      // ---- the cards
      nsCards: function () {
        var self = this;
        return SERVERS.map(function (s) { return self.nsCard(s); }).filter(function (c) { return !!c; });
      },
      nsCard: function (s) {
        var v = this.st[s.id];
        if (!v) return null;
        var state = !v.enabled ? "disabled" : v.running ? "running" : v.last_error ? "failed" : "stopped";
        var cls = { running: "state-ok", failed: "state-offline", stopped: "state-demoted", disabled: "state-disabled" }[state];
        var pts = v.points || {}, cn = v.connections || {};
        var title = { modbus: tr("north.modbus_title"), iec104: tr("north.iec104_title"), dnp3: tr("north.dnp3_title") }[s.id];
        return {
          id: s.id, title: title, docs: DOCS + s.doc,
          state: state, stateText: tr("north.state_" + state), stateClass: "badge " + cls,
          // why it is not serving: shown in red under the title
          failed: state === "failed" || (state === "stopped" && !!v.last_error), error: v.last_error || "", errorAt: stamp(v.last_error_at),
          // a runtime error while it listens is a note, not a failure
          note: v.running && v.last_error ? v.last_error : "", noteAt: stamp(v.last_error_at),
          facts: this.nsFacts(s.id, v, pts, cn),
          counters: this.nsCounters(s.id, v),
          extras: this.nsExtras(s.id, v),
          unresolved: (pts.unresolved_list || []).map(function (u, i) { return { id: i, tag: u.tag, reason: u.reason }; }),
          unresolvedMore: Math.max(0, count(pts, "unresolved") - (pts.unresolved_list || []).length),
          columns: this.nsColumns(s.id),
          rows: (cn.listed || []).map(function (c, i) { return { id: i + ":" + c.peer, peer: c.peer, cells: this.nsCells(s.id, c) }; }, this),
          noConnections: !(cn.listed || []).length,
          truncated: !!cn.truncated,
          truncatedText: cn.truncated ? tr("north.conn_truncated", { n: (cn.listed || []).length, total: cn.current }) : "",
        };
      },
      nsFacts: function (id, v, pts, cn) {
        var f = function (key, text) { return { id: key, label: tr("north.f_" + key), value: text }; };
        var rows = [
          f("listen", v.running ? num(v.listen) : tr("north.not_listening") + " (" + num(v.bind) + ":" + num(v.port) + ")"),
          f("since", v.running ? stamp(v.since) : "—"),
          f("points", tr("north.points_value", { mapped: count(pts, "mapped"), unresolved: count(pts, "unresolved") })),
          f("connections", tr("north.connections_value", { n: count(cn, "current"), max: num(cn.max) })),
        ];
        if (id === "iec104") rows.push(f("common_address", num(v.common_address)));
        if (id === "dnp3") {
          rows.push(f("outstation", num(v.outstation_address)));
          rows.push(f("masters", (v.master_addresses || []).length ? v.master_addresses.join(", ") : tr("north.any_master")));
        }
        if (id === "modbus") rows.push(f("units", (v.unit_ids || []).length ? v.unit_ids.join(", ") : tr("north.any_unit")));
        return rows;
      },
      // [id, label, value] counters of the card; the first four are the same for every server
      nsCounters: function (id, v) {
        var rq = v.requests || {}, cn = v.connections || {}, by = v.bytes || {};
        var c = function (key, value) { return { id: key, label: tr("north.c_" + key), value: value }; };
        var out = [
          c("answered", count(rq, "answered")), c("refused", count(rq, "refused")), c("refused_commands", count(rq, "refused_commands")),
          c("accepted", count(cn, "total")), c("turned_away", count(cn, "turned_away")),
          c("bytes_in", count(by, "in")), c("bytes_out", count(by, "out")),
        ];
        if (id === "modbus") {
          out.push(c("exceptions", count(v.exceptions, "total")), c("malformed", count(v, "malformed_frames")));
        } else if (id === "iec104") {
          out.push(c("interrogations", count(v.interrogations, "general")), c("counter_interrogations", count(v.interrogations, "counter")),
                   c("spontaneous_asdus", count(v.spontaneous, "asdus")), c("spontaneous_dropped", count(v.spontaneous, "dropped")),
                   c("started", count(v, "data_transfer_started")), c("link_errors", count(v, "link_errors")));
        } else if (id === "dnp3") {
          out.push(c("events_buffered", count(v.events, "buffered")), c("events_confirmed", count(v.events, "confirmed")),
                   c("events_overflowed", count(v.events, "overflowed")), c("frames_dropped", count(v, "frames_dropped")));
          // unsolicited reporting is a setting: its counters are shown when it is on
          if (v.unsolicited && v.unsolicited.enabled) {
            out.push(c("unsolicited_sent", count(v.unsolicited, "sent")), c("unsolicited_confirmed", count(v.unsolicited, "confirmed")),
                     c("unsolicited_timeouts", count(v.unsolicited, "timeouts")));
          }
        }
        return out;
      },
      // what the protocol counts by kind: Modbus exceptions by code, DNP3 refusals by function code, IEC 104 switch-overs by group
      nsExtras: function (id, v) {
        if (id === "modbus") {
          return ((v.exceptions && v.exceptions.by_code) || []).map(function (e) {
            return { id: "exc" + e.code, label: tr("north.exception", { code: pad(e.code), name: e.name }), value: e.count };
          });
        }
        if (id === "iec104") {
          return (v.redundancy_groups || []).map(function (g, i) {
            var text = g.started ? tr("north.group_started", { name: g.name, peer: g.started }) : tr("north.group_idle", { name: g.name });
            return { id: "group" + i, label: text, value: g.switchovers };
          });
        }
        if (id === "dnp3") {
          return (v.refused_by_function || []).map(function (e) {
            return { id: "fn" + e.code, label: tr("north.refused_function", { code: e.code, name: e.name }), value: e.count };
          });
        }
        return [];
      },
      nsColumns: function (id) {
        var col = function (key, num) { return { id: key, label: tr("north.col_" + key), cls: num ? "num" : "" }; };
        var out = [col("peer"), col("since")];
        if (id === "iec104") out.push(col("transfer"));
        if (id === "dnp3") out.push(col("master", true));
        out.push(col("requests", true), col("refused", true), col("commands", true), col("bytes_in", true), col("bytes_out", true));
        if (id === "iec104") out.push(col("queued", true));
        if (id === "dnp3") out.push(col("event_buffer", true));
        return out;
      },
      nsCells: function (id, c) {
        var cell = function (key, text, num) { return { id: key, text: String(text), cls: num ? "num" : "" }; };
        var out = [cell("peer", c.peer), cell("since", stamp(c.since))];
        if (id === "iec104") out.push(cell("transfer", tr(c.started ? "north.transfer_on" : "north.transfer_off")));
        if (id === "dnp3") out.push(cell("master", c.master === null || c.master === undefined ? "—" : c.master, true));
        out.push(cell("requests", c.requests, true), cell("refused", c.refused, true), cell("commands", c.refused_commands, true),
                 cell("bytes_in", c.bytes_in, true), cell("bytes_out", c.bytes_out, true));
        if (id === "iec104") out.push(cell("queued", num(c.queued), true));
        if (id === "dnp3") out.push(cell("event_buffer", num(c.event_buffer), true));
        return out;
      },

      // ---- the OPC UA server, as a line (it has its own page)
      nsOpcua: function () {
        var o = this.summary.filter(function (s) { return s.name === "opcua"; })[0];
        if (!o) return null;
        var state = !o.enabled ? "disabled" : o.running ? "running" : o.last_error ? "failed" : "stopped";
        return {
          stateText: tr("north.state_" + state), stateClass: "badge " + { running: "state-ok", failed: "state-offline", stopped: "state-demoted", disabled: "state-disabled" }[state],
          port: num(o.port), clients: o.connections,
        };
      },
      nsHasOpcua: function () { return !!this.nsOpcua(); },
      nsOpcuaState: function () { var o = this.nsOpcua(); return o ? o.stateText : ""; },
      nsOpcuaClass: function () { var o = this.nsOpcua(); return o ? o.stateClass : ""; },
      nsOpcuaPort: function () { var o = this.nsOpcua(); return o ? o.port : ""; },
      nsOpcuaClients: function () { var o = this.nsOpcua(); return o ? o.clients : ""; },
      nsNone: function () { return this.loaded && !this.error && !this.nsCards().length; },
    };
  };
})();
