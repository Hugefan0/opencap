// Trends (docs/spec/history-api.md, docs/ui/screens.md): how a few tags went over the last minutes, hours or weeks, and what they
// do now. This file is a mixin: app.js calls `window.opentagMixins.trends(ui)` for the page. The charts and the table of their values
// are in trendcharts.js, the arithmetic is in trendmath.js. All of them are fetched when the page is opened for the first time.
//
// What the page shows is in the address, so every change of tags or range goes there first and comes back through load().
// The values, the socket and the drawings are kept outside of Alpine's reactive state: `list` is what of them the page writes.
(function () {
  "use strict";
  var math = window.opentagTrendMath;
  var REFRESH_MS = 5000;            // what is new in the history is asked for this often, long buckets less often
  var SLOW_REFRESH_MS = 60000;
  var RETRY_MS = 10000;
  var PROJECT_MS = 60000;           // the log groups are asked for this often: they may have changed
  var READS = 2;                    // of the history at the same time, however many tags there are
  var LIVE_POINTS = 2000;           // of one tag: a page that stays open for weeks keeps no more
  var SETTLED_MS = 10000;           // after this time every row of a moment is in the database, unless the database could not be reached
  var LIVE_TAIL_MS = 30000;         // a live value that the history does not have after this time was not written
  var OPTIONS = 20;                 // tags the search shows at once
  // the chosen tags and range while another page is open
  var before = "";

  var stamp = math.stamp, splitTag = math.splitTag;
  function last(list) { return list[list.length - 1]; }

  window.opentagMixins = window.opentagMixins || {};

  window.opentagMixins.trends = function (ui) {
    var tr = ui.tr, call = ui.call, enc = ui.enc;

    function period(ms) {
      var units = [[86400000, "unit.d"], [3600000, "unit.h"], [60000, "unit.min"], [1000, "unit.s"]];
      var u = units.filter(function (x) { return ms >= x[0] && ms % x[0] === 0; })[0] || [1, "unit.ms"];
      return tr(u[1], { n: ms / u[0] });
    }
    function kindOf(info) {
      if (info.array && info.array.length) return "array";
      return info.dtype === "bool" ? "bool" : info.dtype === "string" || info.dtype === "date" ? "text" : "number";
    }

    // what belongs to the page but not to what it shows
    var state = null, series = [], groups = {}, revision = "", groupsAt = 0, skew = 0, heldAt = 0, behind = false;
    var filled = {};                 // what fillInputs() wrote, and the range it is of
    var stack = [];                  // the last zooms: { old: the range before it, from, to: the range it led to }
    // `heardAt`: when the live feed last said something
    var heardAt = 0, sock = null, retry = null, failures = 0, everOpen = false, closed = false, stopPoll = null, onSignedIn = null;
    // While the dialog of signin.js asks for the password, what was asked of the engine waits: that is not how long an answer takes.
    var signedInAt = 0;
    function askedSince(at) { return Math.max(at, signedInAt); }
    // `listed`: the text the list is of; `entered`: Enter was pressed before it was there
    var typing = null, asked = 0, listed = "", entered = false, resizing = null;
    // the reads of the history that wait for their turn, and by the id of a log group how much time is read in one piece
    var waiting = [], reading = 0, paces = {};
    function inTurn(read) {
      return new Promise(function (done, failed) { waiting.push(function () { return read().then(done, failed); }); nextRead(); });
    }
    function nextRead() {
      if (reading >= READS || !waiting.length) return;
      reading += 1;
      waiting.shift()().then(function () { reading -= 1; nextRead(); });
    }

    return Object.assign(window.opentagMixins.trendCharts(ui, function () { return series; }), {
      ready: false, error: "", noGroups: false, list: [], cards: [], range: "1h", from: "", to: "", custom: false, customError: "", one: false, live: true, paused: false, feed: "connecting",
      span: "",
      q: "", options: [], open: false, active: -1, optionsNote: "",

      init: function () {
        var self = this;
        ui.routed(this, this.load);
        this.load();
        this.askGroups();
        this.connect();
        onSignedIn = function () {
          signedInAt = Date.now();
          if (retry) { clearTimeout(retry); retry = null; self.connect(); }
        };
        window.addEventListener("opentag:signedin", onSignedIn);
        this._clock = setInterval(function () { self.tick(); }, 1000);
        this._onVisible = function () {
          if (document.hidden) return;
          if (behind) self.sync();
          self.tick();
        };
        document.addEventListener("visibilitychange", this._onVisible);
        this._onTap = function (ev) { self.onTap(ev); };
        document.addEventListener("pointerdown", this._onTap);
        this._ro = new ResizeObserver(function () {
          self.touch();
          clearTimeout(resizing);
          resizing = setTimeout(function () { self.replan(); }, 300);
        });
        this._ro.observe(document.getElementById("trend-charts"));
      },
      destroy: function () {
        closed = true;
        ui.unrouted(this);
        clearInterval(this._clock);
        window.removeEventListener("opentag:signedin", onSignedIn);
        document.removeEventListener("visibilitychange", this._onVisible);
        document.removeEventListener("pointerdown", this._onTap);
        this._ro.disconnect();
        [retry, typing, resizing].forEach(clearTimeout);
        if (stopPoll) stopPoll();
        this.closeCharts();
        if (sock) ui.closeLive(sock);
        sock = null; series = [];
      },

      // ------------------------------------------------------------ the address
      load: function () {
        var r = ui.route();
        if (r.name !== "trends") return;
        if (!r.query && before) { history.replaceState(null, "", "#/trends?" + before); r = { query: before }; }
        var next = math.parseQuery(r.query), old = state, self = this;
        before = next.tags.length ? math.formatQuery(next) : "";
        var moved = !old || old.range !== next.range || old.from !== next.from || old.to !== next.to;
        state = next;
        this.range = next.range; this.one = next.one; this.live = !!next.range;
        if (moved) {
          this.paused = false; this.custom = !next.range; this.customError = ""; this.rowsFrom = 0;
          this.fillInputs();
        }
        var known = series;
        series = [];
        next.tags.forEach(function (t) {
          var s = known.filter(function (k) { return k.tag === t.tag; })[0];
          series.push(s || { tag: t.tag, slot: 0, wanted: t.log, info: null, group: null, kind: "", stored: [], silent: [], soughtTo: "", readFrom: 0, asOf: 0, of: "", load: null, live: [], now: null, plan: null, gen: 0, due: 0, loading: true, error: "", fresh: true });
          if (s && s.wanted !== t.log) { s.wanted = t.log; self.chooseGroup(s); s.fresh = true; }
        });
        // a tag keeps its colour as long as it is on the page
        series.forEach(function (s) {
          for (var slot = 1; !s.slot; slot++) if (!series.some(function (o) { return o.slot === slot; })) s.slot = slot;
          if (moved && s.info) { self.chooseGroup(s); s.fresh = true; }
          if (s.fresh) { s.fresh = false; if (s.info) self.fetch(s); else self.describe(s); }
        });
        if (this.rowsTag && !series.some(function (s) { return s.tag === self.rowsTag; })) this.rowsTag = "";
        this.hideCross();
        this.subscribe();
        this.sync();
      },
      // `changes` of the tags, the range or the view: into the address, and from there back to load()
      go: function (changes) {
        var query = math.formatQuery(Object.assign({}, state, changes));
        // a page without a tag is nothing to go back to: load() would only bring the tags again
        if (state.tags.length) location.hash = "#/trends?" + query;
        else location.replace("#/trends?" + query);
      },
      fillInputs: function () {
        var w = this.window();
        this.from = math.forInput(w.from); this.to = math.forInput(w.to);
        filled = { from: this.from, to: this.to, w: w };
      },

      // ------------------------------------------------------------ the range
      now: function () { return Date.now() + skew; },
      // up to when something can be known in the range `w`
      until: function (w) { return this.live ? w.to : Math.min(w.to, this.now()); },
      window: function () {
        if (!state.range) return { from: state.from, to: state.to };
        var to = this.paused ? heldAt : this.now();
        return { from: to - math.rangeMs(state.range), to: to };
      },
      ranges: function () { return math.RANGES.map(function (r) { return { id: r[0], label: tr("trends.range_" + r[0]) }; }); },
      pickRange: function (id) { this.custom = false; if (id === state.range) this.resume(); else this.go({ range: id }); },
      toggleCustom: function () { this.custom = !this.custom; if (this.custom) this.fillInputs(); },
      pickCustom: function () {
        // what was not changed is the time it was filled in from: the text of an hour that comes twice does not say which one it is
        var from = this.from === filled.from ? filled.w.from : Date.parse(this.from), to = this.to === filled.to ? filled.w.to : Date.parse(this.to);
        this.customError = !(from < to) ? tr("trends.bad_range") : to - from > math.MAX_RANGE ? tr("trends.long_range") : "";
        if (!this.customError) this.show(from, to);
      },
      show: function (from, to) { this.go({ range: "", from: Math.round(from), to: Math.round(to) }); },
      stepBack: function () { var w = this.window(), ms = w.to - w.from; this.show(w.from - ms, w.from); },
      // later; and where the range would reach the present, the live range of this length, if there is one
      stepOn: function () {
        var w = this.window(), ms = w.to - w.from, to = w.to + ms, name = math.RANGES.filter(function (r) { return Math.abs(r[1] - ms) < 1000; })[0];
        if (to < this.now() - ms / 20) this.show(w.to, to);
        else if (name && name[0] === state.range) this.resume();
        else if (name) this.go({ range: name[0] });
        else this.show(this.now() - ms, this.now());
      },
      canStepOn: function () { return !this.live || this.paused; },
      zoom: function (from, to) {
        from = Math.round(from); to = Math.round(to);
        if (to - from < math.MIN_RANGE || (from === state.from && to === state.to)) return;
        stack.push({ old: { range: state.range, from: state.from, to: state.to }, from: from, to: to });
        if (stack.length > 20) stack.shift();
        this.show(from, to);
      },
      // the range before the zoom that led to this one, or the next longer one, or twice this one
      zoomOut: function () {
        for (var i = stack.length - 1; i >= 0 && !state.range; i--) {
          if (stack[i].from === state.from && stack[i].to === state.to) { this.go(stack.splice(i)[0].old); return; }
        }
        var w = this.window(), longer = this.live && !this.paused ? math.RANGES.filter(function (r) { return r[1] > w.to - w.from; })[0] : null;
        if (longer) { this.go({ range: longer[0] }); return; }
        var ms = Math.min(math.MAX_RANGE, 2 * (w.to - w.from)), to = Math.min(this.now(), (w.from + w.to) / 2 + ms / 2);
        this.show(to - ms, to);
      },
      togglePause: function () { if (this.paused) this.resume(); else { heldAt = this.now(); this.paused = true; this.touch(); } },
      resume: function () {
        if (!this.paused) return;
        this.paused = false;
        series.forEach(function (s) { if (s.group) s.due = 0; });
        this.tick();
      },
      modeText: function () { return tr(!this.live ? "trends.mode_fixed" : this.paused ? "trends.mode_paused" : this.feed === "live" ? "trends.mode_live" : "quick.mode_" + this.feed); },
      modeClass: function () { return "badge mode-" + (this.live && !this.paused ? this.feed : "connecting"); },
      pressed: function (on) { return on ? "true" : "false"; },
      isRange: function (id) { return this.pressed(this.range === id); },
      setOne: function (on) { if (on !== state.one) this.go({ one: on }); },

      // ------------------------------------------------------------ the tags
      askGroups: function () {
        var self = this, at = Date.now();
        groupsAt = at;
        return call("GET", "/api/v1/history/tags?limit=1").then(function (d) {
          self.learn(d, at);
          self.ready = true; self.error = "";
          // another project: a tag may be recorded now, or by another group
          if (revision && d.revision !== revision) series.forEach(function (s) { self.describe(s); });
          revision = d.revision;
        }).catch(function (e) { self.ready = true; self.error = e.message; });
      },
      // the log groups and the clock of the engine, which every answer has
      learn: function (d, askedAt) {
        groups = {};
        d.groups.forEach(function (g) { groups[g.id] = g; });
        this.noGroups = !d.groups.length;
        askedAt = askedSince(askedAt);
        var off = Date.parse(d.now) - (askedAt + Date.now()) / 2;
        // the clocks of two computers are never the same: only what is more than the way there and back counts
        skew = Math.abs(off) > (Date.now() - askedAt) / 2 + 50 ? off : 0;
      },
      describe: function (s) {
        var self = this, at = Date.now();
        s.loading = true;
        return call("GET", "/api/v1/history/tags?all=true&limit=1&tag=" + enc(s.tag)).then(function (d) {
          if (series.indexOf(s) === -1) return;
          self.learn(d, at);
          s.info = d.tags[0] || { tag: s.tag, unknown: true, groups: [] };
          s.kind = s.info.unknown ? "unknown" : kindOf(s.info);
          s.error = "";
          self.chooseGroup(s);
          return self.fetch(s);
        }).catch(function (e) { s.loading = false; s.error = e.message; s.due = Date.now() + RETRY_MS; self.sync(); });
      },
      chooseGroup: function (s) {
        var own = ((s.info && s.info.groups) || []).map(function (id) { return groups[id]; }).filter(Boolean);
        var old = s.group ? s.group.id : "";
        s.group = own.filter(function (g) { return g.id === s.wanted; })[0] || math.finest(own, this.now() - this.window().from);
        // rows of another group say something else
        if (old && old !== (s.group ? s.group.id : "")) Object.assign(s, { stored: [], silent: [], soughtTo: "", readFrom: 0, asOf: 0, of: "", load: null, live: [], plan: null });
      },
      pickGroup: function (m, id) { this.go({ tags: state.tags.map(function (t) { return t.tag === m.tag ? { tag: t.tag, log: id } : t; }) }); },
      add: function (tag) {
        this.q = ""; this.closeOptions();
        if (this.full() || state.tags.some(function (t) { return t.tag === tag; })) return;
        this.go({ tags: state.tags.concat([{ tag: tag, log: "" }]) });
      },
      remove: function (m) { this.go({ tags: state.tags.filter(function (t) { return t.tag !== m.tag; }) }); document.getElementById("trend-add").focus(); },
      full: function () { return this.list.length >= math.MAX_TAGS; },
      addHint: function () { return this.full() ? tr("trends.full", { n: math.MAX_TAGS }) : tr("trends.add_placeholder"); },

      // ------------------------------------------------------------ the search
      typed: function () { var self = this; entered = false; clearTimeout(typing); typing = setTimeout(function () { self.search(); }, 200); },
      openOptions: function () { if (!this.open && !this.full()) this.search(); },
      noop: function () { /* a click on the list must not take the focus from the field */ },
      closeOptions: function () { this.open = false; this.active = -1; clearTimeout(typing); asked += 1; entered = false; },
      search: function () {
        var self = this, mine = (asked += 1), text = this.q.trim(), path = "/api/v1/history/tags?limit=" + OPTIONS + "&q=" + enc(text);
        function options(tags) {
          return tags.filter(function (t) { return !state.tags.some(function (c) { return c.tag === t.tag; }); })
            .map(function (t, i) { return { id: "trend-option-" + i, tag: t.tag, about: [t.unit, t.description].filter(Boolean).join(" · "), off: !t.groups.length }; });
        }
        function show(tags, total) {
          self.options = options(tags); self.open = true; self.active = -1; self.error = ""; listed = text;
          self.optionsNote = !self.options.length ? tr("trends.none_found") : total > tags.length ? tr("trends.more_found", { shown: tags.length, n: total }) : "";
          if (entered) { entered = false; self.enter(); }
        }
        return call("GET", path).then(function (d) {
          if (asked !== mine) return;
          if (d.total >= OPTIONS) { show(d.tags, d.total); return; }
          // the tags that are recorded come first, and after them those that are not
          return call("GET", path + "&all=true").then(function (all) {
            if (asked !== mine) return;
            show(d.tags.concat(all.tags.filter(function (t) { return !t.groups.length; })).slice(0, OPTIONS), all.total);
          });
        }).catch(function (e) { if (asked === mine) { self.error = e.message; entered = false; } });
      },
      // Enter takes the chosen tag, the only one, or the one whose name or path was typed in full
      enter: function () {
        var text = this.q.trim(), all = this.options, o = all[this.active === -1 && all.length === 1 ? 0 : this.active];
        if (!o) [function (t) { return t; }, math.shortName].forEach(function (name) {
          var same = all.filter(function (x) { return name(x.tag) === text; });
          if (!o && same.length === 1) o = same[0];
        });
        if (o) this.add(o.tag);
      },
      onSearchKey: function (ev) {
        var n = this.options.length;
        // Escape closes the list, and once more empties the field; the browser would do both and the page then list every tag
        if (ev.key === "Escape") {
          ev.preventDefault(); ev.stopPropagation();
          if (!this.open) this.q = "";
          this.closeOptions();
          return;
        }
        if (ev.key === "ArrowDown" || ev.key === "ArrowUp") {
          ev.preventDefault();
          if (!this.open) { this.openOptions(); return; }
          if (n) this.active = ev.key === "ArrowDown" ? (this.active + 1) % n : (this.active - 1 + n) % n;
          var node = document.getElementById(this.activeId());
          if (node) node.scrollIntoView({ block: "nearest" });
        } else if (ev.key === "Enter") {
          ev.preventDefault();
          if (this.open && listed === this.q.trim()) this.enter();
          else if (this.q.trim() && !this.full()) { clearTimeout(typing); entered = true; this.search(); }
        }
      },
      activeId: function () { return this.open && this.active !== -1 ? "trend-option-" + this.active : null; },
      optionClass: function (i) { return i === this.active ? "on" : ""; },
      isActive: function (i) { return i === this.active ? "true" : "false"; },

      // ------------------------------------------------------------ the history
      plotWidth: function () { var w = this.width(); return Math.max(50, w.width - w.left - w.right); },
      how: function (s) { return math.manner(s.group, s.kind === "bool", s.silent); },
      // one answer of the history; null when nobody wants it any more when its turn has come
      ask: function (s, plan, from, to, whole) {
        var self = this, mine = s.gen, w = this.window(), beat = math.beat(s.group, plan, w.to - w.from), path = "/api/v1/history?tag=" + enc(s.tag) + "&logger=" + enc(s.group.id) + "&to=" + enc(new Date(to).toISOString());
        // from the beginning of a bucket on, but no more than the API reads
        if (plan.mode === "buckets") from = Math.max(Math.floor(from / 1000 / plan.interval_s) * 1000 * plan.interval_s, Math.round(to) - math.MAX_RANGE);
        path += "&from=" + enc(new Date(from).toISOString());
        path += plan.mode === "buckets" ? "&interval=" + plan.interval_s + "s&agg=min,max,avg,last,end,count,quality&limit=" + math.MAX_BUCKETS : "&limit=" + plan.limit;
        if (whole) path += "&before=true";
        if (beat) path += "&silent=" + beat + "s";
        return inTurn(function () {
          if (closed || s.gen !== mine) return Promise.resolve(null);
          var began = Date.now();
          return call("GET", path).then(function (d) { return Object.assign(d, { took: Date.now() - askedSince(began) }); });
        }).then(function (d) {
          if (!d || s.gen !== mine) return null;
          paces[s.group.id] = math.pace(to - from, d.took);
          var points = plan.mode === "buckets" ? math.fromBuckets(d.buckets, plan.interval_s, self.how(s).step) : math.fromRows(d.rows);
          return { points: (d.before ? math.fromRows([d.before]) : []).concat(points), more: !!d.next_cursor, took: d.took, silent: math.silences(d.silent), soughtTo: d.before_looked_to || "" };
        });
      },
      // Everything of the range, piece by piece. What was there stays on the screen until the first piece is here, and of the same range
      // until all are. A read that failed goes on where it was.
      fetch: function (s) {
        var w = this.window(), ms = w.to - w.from, plan = math.plan(ms, this.plotWidth(), s.group), mine = (s.gen += 1), l = s.load;
        s.long = false; s.due = Infinity;
        if (!s.group) { s.plan = plan; s.stored = []; s.load = null; s.loading = false; this.sync(); return Promise.resolve(); }
        // a text has no average
        if (plan.mode === "buckets" && !this.drawn(s)) plan = { mode: "rows", interval_s: 0, limit: math.MAX_ROWS, else_s: plan.interval_s };
        var range = [s.group.id, state.range || state.from + " " + state.to].join(" "), key = [range, plan.mode, plan.interval_s, plan.else_s].join(" ");
        if (!l || l.key !== key || l.to < w.from) {
          s.load = { key: key, range: range, plan: plan, from: w.from, to: w.from, size: paces[s.group.id] || ms / 8, most: Infinity, points: [], silent: [], soughtTo: "", another: s.of !== range };
        }
        s.loading = true;
        this.sync();
        return this.read(s, mine);
      },
      read: function (s, mine) {
        var self = this, l = s.load, now = this.now(), end = this.askTo(now), to = math.pieceEnd(l.to, l.size, end, l.plan.interval_s);
        return (to > l.to ? this.ask(s, l.plan, l.to, to, l.to === l.from) : Promise.resolve({ points: [], silent: [], soughtTo: "", took: 0 })).then(function (d) {
          if (!d) return;
          l.size = Math.min(l.most, paces[s.group.id]);
          if (d.more || (l.plan.mode === "rows" && l.points.length + d.points.length > l.plan.limit)) {
            if (self.drawn(s)) {
              s.load = Object.assign({}, l, { plan: { mode: "buckets", interval_s: l.plan.else_s }, to: l.from, points: [], silent: [] });
              return self.read(s, mine);
            }
            s.long = true; to = end; l.points = []; d.points = [];
          }
          if (l.to === l.from) l.soughtTo = d.soughtTo;
          l.points = l.points.concat(d.points); l.silent = math.renewSilences(l.silent, d.silent, l.to); l.to = to;
          var done = to >= end;
          if (done || l.another) {
            s.of = l.range; s.plan = l.plan; s.silent = l.silent; s.soughtTo = l.soughtTo; s.stored = self.widened(s, l.points);
            s.readFrom = l.from; s.asOf = done ? now : Math.min(to, now); s.live = [];
          }
          if (done) { s.load = null; s.loading = false; s.error = ""; self.later(s, d.took); }
          self.sync();
          if (!done) return self.read(s, mine);
        }).catch(function (e) {
          if (s.gen !== mine) return;
          // it took too long: less at a time, and never as much again
          if (e.status === 503 && to - l.to > (end - l.from) / 2000) { l.most = (to - l.to) / 2; l.size = l.most / 2; return self.read(s, mine); }
          s.loading = false; s.error = e.message; s.due = Date.now() + RETRY_MS;
          self.sync();
        });
      },
      // Up to when the history is read: the end of the range, which may be days ahead, or now; the clock of a row may be a little ahead.
      askTo: function (now) { return this.live ? now + 5000 : Math.min(this.window().to, now + 5000); },
      widened: function (s, points) { var how = this.how(s); return how.holds ? math.widen(points, how) : points; },
      // Whether the last value from before the range would hold at its beginning, and was not found among the many rows of other tags.
      notFound: function (s, w) { return !!s.soughtTo && this.how(s).holds && (!s.stored.length || s.stored[0].t > w.from); },
      // when what is new is asked for: a read that took long is not made again at once
      later: function (s, took) {
        if (!this.live && s.asOf >= this.window().to + SETTLED_MS) { s.due = Infinity; return; }
        var every = s.plan.mode === "buckets" ? Math.max(REFRESH_MS, Math.min(SLOW_REFRESH_MS, s.plan.interval_s * 500)) : REFRESH_MS;
        s.due = Date.now() + Math.max(every, 10 * took);
      },
      // what is new since the last stored value
      renew: function (s) {
        if (!s.info) return this.describe(s);
        if (!s.plan || s.long || s.load) return this.fetch(s);
        // The last value of a tag may be old. What takes longer to read than a piece begins ten minutes before the last read: a row that
        // comes later than that is seen when the range is read again.
        var self = this, mine = s.gen, w = this.window(), back = s.asOf - Math.max(600000, paces[s.group.id] || 0);
        var from = Math.max(w.from, back, s.stored.length ? last(s.stored).t : w.from), now = this.now(), to = this.askTo(now);
        if (to <= from) { this.later(s, 0); return Promise.resolve(); }
        s.due = Infinity;
        return this.ask(s, s.plan, from, to, false).then(function (d) {
          if (!d) return;
          if (self.paused) { s.due = 0; return; }        // the chart stands still
          s.silent = math.renewSilences(s.silent, d.silent, from);
          s.asOf = now; s.error = "";
          s.stored = self.widened(s, math.trim(math.renew(s.stored, d.points), self.window().from));
          if (d.more || s.stored.length > 2 * math.MAX_ROWS) return self.fetch(s);
          self.tail(s);
          self.later(s, d.took);
          self.sync();
        }).catch(function (e) {
          if (s.gen !== mine) return;
          if (e.status === 503) paces[s.group.id] = (to - from) / 4;
          s.error = e.message; s.due = Date.now() + RETRY_MS;
          self.sync();
        });
      },
      // Another width may need other buckets.
      replan: function () {
        var self = this, w = this.window();
        series.forEach(function (s) {
          if (!s.plan || s.plan.mode !== "buckets" || s.loading) return;
          var plan = math.plan(w.to - w.from, self.plotWidth(), s.group);
          if ((plan.interval_s || plan.else_s) !== s.plan.interval_s) self.fetch(s);
        });
      },

      // ------------------------------------------------------------ the live feed
      connect: function () {
        var self = this;
        if (closed) return;
        try { sock = ui.openLive(); } catch (e) { this.fallback(); return; }
        sock.onopen = function () {
          everOpen = true; failures = 0; self.feed = "live";
          self.subscribe();
          // the rows of the time without it
          series.forEach(function (s) { if (s.due !== Infinity) s.due = 0; });
        };
        sock.onmessage = function (ev) {
          var m;
          try { m = JSON.parse(ev.data); } catch (e) { return; }
          heardAt = self.now();
          if (m.type === "snapshot" || m.type === "changes") self.receive(m.device, m.changes);
          else if (m.type === "unavailable") self.lose(m.device);
        };
        sock.onclose = function () {
          sock = null;
          if (closed) return;
          failures += 1;
          self.feed = "connecting";
          self.lose(null);
          // it never opened: the values are asked for instead, as in the Quick Client
          if (!everOpen && failures >= 3) { self.fallback(); return; }
          // not while somebody has to sign in first: the engine would refuse it, and `onSignedIn` does it then
          retry = setTimeout(function () { if (ui.signingIn()) return; retry = null; self.connect(); }, Math.min(15000, 1000 * Math.pow(2, failures - 1)));
        };
      },
      subscribe: function () {
        if (!sock || sock.readyState !== 1) return;
        sock.send(JSON.stringify({ subscribe: { devices: [], tags: series.map(function (s) { var p = splitTag(s.tag); return { device: p[0], tag: p[1] }; }) } }));
      },
      fallback: function () {
        var self = this;
        if (stopPoll) return;
        this.feed = "polling";
        function ask() {
          var devices = {};
          series.forEach(function (s) { devices[splitTag(s.tag)[0]] = true; });
          return Promise.all(Object.keys(devices).map(function (id) {
            return call("GET", "/api/v1/devices/" + ui.encId(id) + "/values").then(function (v) {
              heardAt = self.now();
              self.receive(id, Object.keys(v).map(function (k) { return { tag: k, value: v[k].value, quality: v[k].quality }; }));
            }).catch(function () { self.lose(id); });
          }));
        }
        ask();
        stopPoll = ui.poll(ask, 2000);
      },
      receive: function (device, changes) {
        var self = this, byTag = {};
        changes.forEach(function (c) { byTag[c.tag] = c; });
        series.forEach(function (s) {
          var p = splitTag(s.tag), c = p[0] === device ? byTag[p[1]] : null;
          if (!c) return;
          s.now = { value: c.value, quality: c.quality };
          if (s.group && (s.group.writes !== "on_change" || !self.live || self.paused || s.loading)) return;
          // at the time of the engine, as the logger writes it: the clock of a source may be wrong
          var end = last(s.live) || (s.group ? last(s.stored) : null), t = self.now();
          var point = math.fromLive(end ? Math.max(t, end.t + 1) : t, c.value, c.quality);
          if (end && !end.lost && end.q === point.q && end.v === point.v && end.text === point.text) return;
          s.live = math.thin(s.live.concat([point]), LIVE_POINTS);
        });
        this.sync();
      },
      // the values of a device (null: of all) are not known any more
      lose: function (device) {
        var now = this.now();
        series.forEach(function (s) {
          if (device !== null && splitTag(s.tag)[0] !== device) return;
          s.now = null;
          if (s.live.length && !last(s.live).lost && !s.group) s.live.push(math.lostAt(Math.max(now, last(s.live).t + 1)));
        });
        this.sync();
      },
      // A group that writes by time writes what the tag has at that time: the live value is taken as often, and its newest
      // point moves along in between.
      sample: function (s, now) {
        var g = s.group;
        if (!g || g.writes !== "interval" || !g.enabled || !s.now || !s.plan || s.plan.mode !== "rows" || s.loading) return;
        var point = math.fromLive(now, s.now.value, s.now.quality), n = s.live.length, since = n > 1 ? s.live[n - 2].t : s.stored.length ? last(s.stored).t : 0;
        if (n && s.live[n - 1].t - since < g.every_ms * 0.9) s.live[n - 1] = point; else s.live.push(point);
        this.tail(s);
      },
      // the live values that the history has by now, or will not get
      tail: function (s) {
        if (!s.group) return;
        var since = s.stored.length ? last(s.stored).t : 0, oldest = this.now() - Math.max(LIVE_TAIL_MS, 3 * (s.group.every_ms || 0));
        s.live = s.live.filter(function (p) { return p.t > since && p.t >= oldest; });
      },
      // everything that is known of a tag, and from when to when
      points: function (s) { return !s.group ? s.live : s.plan && s.plan.mode === "rows" && this.live ? math.join(s.stored, s.live) : s.stored; },
      known: function (s, points, w) {
        var until = this.until(w);
        if (!s.group) return { from: w.from, until: until };
        // the live values go on from there, in a range that ends now
        if (!this.live || s.loading || s.load) until = Math.min(until, s.asOf);
        else if (this.feed !== "live" || s.error) until = Math.min(until, Math.max(s.asOf, heardAt));
        if ((!s.group.enabled || s.info.enabled === false) && points.length) until = Math.min(until, last(points).e);
        return { from: Math.max(w.from, s.readFrom), until: until };
      },

      tick: function () {
        if (document.hidden || !state) return;
        var self = this, now = this.now(), running = this.live && !this.paused;
        series.forEach(function (s) {
          if (running) self.sample(s, now);
          if (s.due <= Date.now() && (running || s.error || !self.live)) self.renew(s);
        });
        var w = this.window(), px = (w.to - w.from) / this.plotWidth();
        // the axis has moved by half a pixel, or a value that is not recorded goes on
        if (running && Math.abs(w.from - this.drawnFrom()) >= px / 2) this.touch();
        this.setSpan(w);
        if (Date.now() - groupsAt > (this.error ? RETRY_MS : PROJECT_MS)) this.askGroups();
      },
      setSpan: function (w) {
        var a = math.zone(w.from), b = math.zone(w.to);
        this.span = a === b ? tr("trends.span", { from: stamp(w.from), to: stamp(w.to), zone: b }) : tr("trends.span_zones", { from: stamp(w.from), from_zone: a, to: stamp(w.to), to_zone: b });
      },

      // ------------------------------------------------------------ what the page writes
      sync: function () {
        behind = document.hidden;
        if (behind) return;                              // nobody sees it: when the page is seen again
        var self = this, w = this.window();
        this.setSpan(w);
        var list = series.map(function (s) { return self.member(s, w); });
        // the same objects as long as they are the same tags, so that a menu in them stays open
        this.list = list.map(function (m) {
          var old = self.list.filter(function (o) { return o.tag === m.tag; })[0];
          return old ? Object.assign(old, m) : m;
        });
        // new cards only when there are others: the page then keeps its elements
        var cards = this.layout(), shape = function (c) { return [c.id, c.kind].concat(c.members.map(function (m) { return m.tag; })).join("\n"); };
        if (cards.map(shape).join("\n\n") !== this.cards.map(shape).join("\n\n")) this.cards = cards;
        if (this.tableOpen) this.fillRows();
        this.touch();
      },
      drawn: function (s) { return s.kind === "number" || s.kind === "bool"; },
      member: function (s, w) {
        var g = s.group, info = s.info || {}, value = s.now ? s.now.value : null;
        return {
          tag: s.tag, slot: s.slot, key: "tr-key tr-s" + s.slot, drawn: this.drawn(s) && !!(g || s.live.length), unit: info.unit || "", description: info.description || "", loading: s.loading, whole: !s.load && !(s.error && !s.info),
          now: s.now ? this.valueShown(s, value) : "—", quality: s.now && s.now.quality !== "good" ? s.now.quality : "",
          how: g ? this.howText(s) : "", group: g ? this.groupName(g) : "", notes: this.notes(s, w), log: g ? g.id : "", off: !!s.info && !info.unknown && !g,
          groups: ((s.info && s.info.groups) || []).map(function (id) { return { id: id, name: (groups[id] && groups[id].name) || id }; }),
        };
      },
      groupName: function (g) { return g.name || g.id; },
      howText: function (s) {
        var g = s.group, text = tr("trends.writes_" + (g.writes === "condition" && g.every_ms ? "while" : g.writes), { every: g.every_ms ? period(g.every_ms) : "" });
        return s.plan && s.plan.mode === "buckets" ? text + " · " + tr(this.how(s).step ? "trends.bucket_last" : "trends.bucket", { every: period(s.plan.interval_s * 1000) }) : text;
      },
      // what must be known to read this chart rightly
      notes: function (s, w) {
        var g = s.group, info = s.info || {}, out = [], name = g ? this.groupName(g) : "";
        if (s.error) out.push(s.error);
        if (!s.info) return out;
        if (s.kind === "unknown") return out.concat([tr("trends.unknown_tag")]);
        if (s.kind === "array") out.push(tr("trends.not_drawn_array"));
        if (s.kind === "text") out.push(tr(g ? "trends.not_drawn_text" : "trends.not_drawn_text_live"));
        if (s.long) out.push(tr("trends.too_many"));
        if (!g) return out;
        if (this.notFound(s, w)) out.push(tr("trends.not_found", { time: stamp(Date.parse(s.soughtTo)) }));
        if (info.enabled === false) out.push(tr("trends.tag_off"));
        if (!g.enabled) out.push(tr("trends.group_off", { group: name }));
        if (g.retain_days && w.from < this.now() - g.retain_days * math.DAY - 60000) out.push(tr("trends.retention", { group: name, n: g.retain_days, time: stamp(this.now() - g.retain_days * math.DAY) }));
        if (g.run_window) out.push(tr("trends.run_window", { group: name }));
        if (g.quality !== "any" && this.drawn(s)) out.push(tr("trends.quality_filter", { group: name }));
        if (g.deadband) out.push(tr("trends.deadband", { group: name, n: g.deadband }));
        return out;
      },
      // Strips: a plot for each tag. In one chart: a plot for each unit of the numbers, for they share one scale; a bool has its own.
      layout: function () {
        var cards = [], one = state.one;
        this.list.forEach(function (m, i) {
          var s = series[i], unit = one && m.drawn && s.kind === "number" ? "unit:" + (m.unit || "") : "";
          var card = unit ? cards.filter(function (c) { return c.id === unit; })[0] : null;
          if (card) card.members.push(m);
          else cards.push({ id: unit || "tag:" + m.tag, kind: m.drawn ? (unit ? "one" : s.kind) : "none", drawn: m.drawn, members: [m], unit: one ? m.unit : "" });
        });
        return cards;
      },
      cardClass: function (c) { return "tr-card tr-kind-" + c.kind + (c.members.some(function (m) { return m.loading; }) ? " tr-loading" : ""); },
      several: function (c) { return c.members.length > 1; },
      waits: function () { return this.list.some(function (m) { return m.loading; }); },
      // the values are saved when all of the range are here
      canSave: function () { return this.hasCards() && !this.list.some(function (m) { return m.loading || !m.whole; }); },
      hasCards: function () { return this.cards.length > 0; },
      hasDrawn: function () { return this.cards.some(function (c) { return c.drawn; }); },
      emptyKind: function () { return !this.ready || this.cards.length ? "" : this.noGroups ? "groups" : "tags"; },
    });
  };
})();
