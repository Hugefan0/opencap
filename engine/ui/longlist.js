// Long lists (D-795): of a list with thousands of rows only the ones in view are drawn, and some on either side. The rest is two empty
// rows as high as what they stand for, so the scrollbar is right. A list of at most WHOLE rows is drawn whole and nothing here shows.
//
//   <tbody x-long:name="tagNames()" x-long-at="sel.tag"><template x-for="t in tagRows(part)" :key="t.name">…
//
// The expression gives the whole list, as cheap as it can be made; `:name` is the property that tells its entries apart (none for a list
// of texts). `part` is what of it is to be drawn now, in one row each. `x-long-at` is the key of the entry that the address names: it is
// scrolled to when it becomes another one, or when the list gets it.
//
// Rows are measured, not assumed. The row with the keyboard stays in the page wherever the list is scrolled to, and so do rows with text
// that is being selected. A screen reader hears the number of all rows and the place of each. `el.longList` moves the keyboard: `at(row)`
// is the place of a row, `go(place, focus, step)` shows the one at a place, drawn or not.
(function () {
  "use strict";
  var WHOLE = 100, SPARE = 30, LEAST = 10, MOST = 1000, HIGH = 24;
  var lists = new Set();

  // `o.key(entry)`, `o.draw(entries, places)` puts one row for each into `el`, at once or in a microtask; `o.keep()` is the place of a
  // row that has to stay, for a list that does not give its rows the keyboard
  function longList(el, o) {
    var all = [], long = false, high = HIGH, measured = false, boxes = null, waiting = false, turn = 0, rounds = 0, aim = null, places = null;
    var from = 0, to = 0, drawn = [];                  // what was given to `draw`: the rows from..to, and perhaps one that has to stay
    var shown = [], base = 0;                          // the keys of the rows in the page, and the place of the first
    var was = {};                                      // how the page was before what is being drawn now
    var above = gap(), below = gap(), table = el.closest("table"), heads = [], width = 0, room = 0, told = false;

    function gap() {
      var g = document.createElement(el.localName === "tbody" ? "tr" : el.localName === "ul" ? "li" : "div");
      g.className = "long-gap"; g.setAttribute("aria-hidden", "true");
      return g;
    }
    function rows() { return Array.prototype.filter.call(el.children, function (c) { return c !== above && c !== below && c.localName !== "template"; }); }
    function find(key, near) {
      if (near < all.length && o.key(all[near]) === key) return near;
      for (var i = 0; i < all.length; i += 1) if (o.key(all[i]) === key) return i;
      return -1;
    }
    function rowOf(key) { var k = shown.indexOf(key); return k === -1 ? null : rows()[k] || null; }

    // ---- where the list is on the screen
    function scrollers() {
      if (boxes) return boxes;
      boxes = [];
      for (var p = el.parentElement; p && p !== document.body; p = p.parentElement) if (getComputedStyle(p).overflowY !== "visible") boxes.push(p);
      boxes.forEach(function (b) { watch.observe(b); });
      return boxes;
    }
    function scrolled() { return scrollers().filter(function (b) { return b.scrollHeight > b.clientHeight + 1; })[0] || document.scrollingElement; }
    // the places that can be seen, [first, after the last]; null while the list is hidden
    function inView() {
      if (!el.getClientRects().length) return null;
      var top = 0, bottom = window.innerHeight, list = rows(), start = el.getBoundingClientRect().top;
      scrollers().forEach(function (b) { var r = b.getBoundingClientRect(); top = Math.max(top, r.top); bottom = Math.min(bottom, r.bottom); });
      function at(y) {
        var lo = 0, hi = list.length;
        while (lo < hi) { var mid = (lo + hi) >> 1; if (list[mid].getBoundingClientRect().bottom <= y) lo = mid + 1; else hi = mid; }
        if (!list.length || (!lo && list[0].getBoundingClientRect().top > y)) return Math.floor((y - start) / high);
        return lo < list.length ? base + lo : base + lo + Math.floor((y - list[lo - 1].getBoundingClientRect().bottom) / high);
      }
      var a = Math.max(0, Math.min(all.length, at(top)));
      return [a, Math.max(a, Math.min(all.length, at(Math.max(top, bottom)) + 1))];
    }
    function selecting() {
      var s = document.getSelection();
      return !!s && !s.isCollapsed && s.getRangeAt(0).intersectsNode(el) && !!s.toString();
    }
    function kept() {
      if (o.keep) return o.keep();
      var on = document.activeElement;
      return on && on !== el && el.contains(on) ? shown[rows().findIndex(function (r) { return r.contains(on); })] : undefined;
    }
    // `look`, `set` and `go` can follow each other before the page has the rows of the first
    function before() {
      if (waiting) return was;
      var v = long ? inView() : null, list = rows();
      was = { view: v, keep: kept(), rows: [], end: v ? el.getBoundingClientRect().bottom : Infinity };
      for (var i = v && v[0] ? Math.max(0, v[0] - base) : list.length; i < list.length && i < v[1] - base; i += 1)
        was.rows.push({ key: shown[i], top: list[i].getBoundingClientRect().top });
      waiting = true;
      return was;
    }

    // ---- drawing
    function draw(f, t) {
      var keep = before().keep, stay = keep === undefined ? -1 : find(keep, 0), list = [];
      if (stay >= 0 && stay < f) list.push(stay);
      for (var i = f; i < t; i += 1) list.push(i);
      if (stay >= t) list.push(stay);
      from = f; to = t; drawn = list;
      if (long) {
        if (above.parentNode !== el) { el.prepend(above); el.append(below); el.style.overflowAnchor = "none"; }
      } else if (above.parentNode) { above.remove(); below.remove(); el.style.overflowAnchor = ""; }
      // Not now: Alpine may be in the middle of its effects, and one that has had its turn does not get another in the same round.
      var mine = turn += 1;
      queueMicrotask(function () {
        if (mine !== turn) return;
        o.draw(drawn.map(function (n) { return all[n]; }), drawn);
        queueMicrotask(function () { if (mine === turn) after(); });
      });
    }
    function first() { return drawn.length && drawn[0] < from ? from - 1 : from; }
    function heights() {
      above.style.height = first() * high + "px";
      below.style.height = (all.length - to - (drawn.length && drawn[drawn.length - 1] >= to ? 1 : 0)) * high + "px";
    }
    function after() {
      waiting = false;
      shown = drawn.map(function (n) { return o.key(all[n]); }); base = first();
      var list = rows();
      if (long && list.length > 1 && el.getClientRects().length) {
        var one = (list[list.length - 1].getBoundingClientRect().top - list[0].getBoundingClientRect().top) / (list.length - 1);
        if (one > 0 && (!measured || Math.abs(one - high) > high / 5)) { high = one; measured = true; }
      }
      heights();
      if (long) columns();
      say(list);
      if (aim) reach(); else if (long) hold();
      if (rounds < 5) { rounds += 1; look(); }
    }
    // a row that is there before and after stays where it is on the screen, whatever the height of those above it turned out to be; and so
    // does what comes after the list, when that is what is looked at
    function hold() {
      var old = was.rows.filter(function (r) { return r.key !== was.keep && rowOf(r.key); })[0];
      var off = old ? rowOf(old.key).getBoundingClientRect().top - old.top : !was.rows.length && was.end < window.innerHeight ? el.getBoundingClientRect().bottom - was.end : 0;
      if (Math.abs(off) >= 1) scrolled().scrollTop += off;
    }
    // draws other rows when the ones in view are about to run out
    function look() {
      if (waiting || !long) return;
      var v = inView();
      if (!v) return;
      if (from <= Math.max(0, v[0] - LEAST) && to >= Math.min(all.length, v[1] + LEAST)) return;
      var f = Math.max(0, v[0] - SPARE), t = Math.min(all.length, v[1] + SPARE);
      if (selecting() && f <= to && t >= from && Math.max(t, to) - Math.min(f, from) <= MOST) { f = Math.min(f, from); t = Math.max(t, to); }
      draw(f, t);
    }
    function set(list) {
      var v = before().view || [0, 0], n = list.length, a = v[0], b = v[1], now = -1;
      all = list; places = null; long = n > WHOLE; rounds = 0; was.end = Infinity;
      if (!long) { measured = false; draw(0, n); return; }
      if (was.rows.length) now = find(was.rows[0].key, a);
      if (now >= 0) { b += now - a; a = now; }
      a = Math.min(a, n - 1);
      draw(Math.max(0, a - SPARE), Math.min(n, Math.max(b, a + 1) + SPARE));
    }

    // ---- the widths of the columns: they are those of the rows that were drawn, and must not jump when others are
    function columns() {
      if (!table || !table.offsetWidth || table.offsetWidth === width) return;
      free();
      heads = Array.prototype.slice.call(table.querySelectorAll("thead th"));
      var wide = heads.map(function (th) { return Math.floor(th.getBoundingClientRect().width); });
      heads.forEach(function (th, i) { th.style.minWidth = wide[i] + "px"; });
      width = table.offsetWidth;
    }
    function free() { heads.forEach(function (th) { th.style.minWidth = ""; }); heads = []; width = 0; }

    // ---- what a screen reader is told
    function say(list) {
      var head = table && table.tHead ? table.tHead.rows.length : 0;
      if (!long) {
        if (!told) return;
        told = false;
        free();
        if (table) table.removeAttribute("aria-rowcount");
        list.forEach(function (row) { ["aria-rowindex", "aria-posinset", "aria-setsize"].forEach(function (a) { row.removeAttribute(a); }); });
        return;
      }
      told = true;
      if (table) table.setAttribute("aria-rowcount", all.length + head);
      else if (!places) places = siblings();
      list.forEach(function (row, k) {
        var n = drawn[k];
        if (table) row.setAttribute("aria-rowindex", n + head + 1);
        else { row.setAttribute("aria-posinset", places[n].n); row.setAttribute("aria-setsize", places[n].of.n); }
      });
    }
    // the place of each entry among those of its `level` below the same one
    function siblings() {
      var open = [];
      return all.map(function (x) {
        var level = (x && x.level) || 1;
        open.length = Math.min(open.length, level + 1);
        var of = open[level] || (open[level] = { n: 0 });
        of.n += 1;
        return { n: of.n, of: of };
      });
    }

    // ---- going to a row
    function reach() {
      var row = rowOf(aim.key), a = aim, n = find(a.key, 0), v = inView();
      aim = null;
      if (!row) {
        if (n >= 0 && long && rounds < 5) { rounds += 1; aim = a; around(n); }
        return;
      }
      if (!a.focus) {
        if (a.middle && !(v && n > v[0] && n < v[1] - 1)) {        // in the middle of the list; the page around it stays
          var box = scrolled(), r = row.getBoundingClientRect(), b = box.getBoundingClientRect();
          box.scrollTop += (r.top + r.bottom - b.top - b.bottom) / 2;
        }
        row.scrollIntoView({ block: "nearest", inline: "nearest" });
        return;
      }
      var stop = row.hasAttribute("tabindex") ? row : row.querySelector("a[href], button:not([tabindex='-1'])");
      if (stop) stop.focus(); else if (a.step) go(n + a.step, true, a.step);
    }
    function around(n) { draw(Math.max(0, n - SPARE), Math.min(all.length, n + SPARE + 1)); }
    function go(n, focus, step, middle) {
      if (n < 0 || n >= all.length) return;
      aim = { key: o.key(all[n]), focus: !!focus, step: step || 0, middle: middle };
      rounds = 0;
      if (!waiting && rowOf(aim.key)) { reach(); look(); }
      else if (long) around(n);
    }

    var me = {
      set: set, go: go, long: function () { return long; }, count: function () { return all.length; }, find: function (key) { return find(key, 0); },
      at: function (row) { var k = rows().indexOf(row); return k === -1 ? -1 : find(shown[k], base + k); },
      seen: function (ev) { if (ev.target === document || ev.target.contains(el)) { rounds = 0; look(); } },
      sized: function () {
        var now = el.parentElement ? (table || el).parentElement.clientWidth : 0;
        boxes = null; rounds = 0;
        if (now && now !== room) { room = now; measured = false; free(); if (long) draw(from, to); }      // also when it is shown for the first time
        look();
      },
      stop: function () { turn += 1; lists.delete(me); watch.unobserve(table || el); },
    };
    lists.add(me);
    watch.observe(table || el);
    el.longList = me;
    return me;
  }

  var due = 0;
  function sized() { if (!due) due = requestAnimationFrame(function () { due = 0; lists.forEach(function (l) { l.sized(); }); }); }
  var watch = new ResizeObserver(sized);
  window.addEventListener("resize", sized);
  document.addEventListener("scroll", function (ev) { lists.forEach(function (l) { l.seen(ev); }); }, { capture: true, passive: true });
  window.opentagLongList = longList;

  document.addEventListener("alpine:init", function () {
    Alpine.directive("long", function (el, dir, utils) {
      var state = Alpine.reactive({ part: [] }), name = dir.value, at = el.getAttribute("x-long-at"), aimed = "", reached = true;
      var list = longList(el, {
        key: function (x) { return name ? x[name] : x; },
        draw: function (part) { state.part = part; },
      });
      function reveal() {
        if (reached || !aimed) return;
        var n = list.find(aimed);
        if (n >= 0) { reached = true; if (list.long()) list.go(n, false, 0, true); }
      }
      var undo = Alpine.addScopeToNode(el, state), get = utils.evaluateLater(dir.expression);
      utils.effect(function () { get(function (all) { list.set(Alpine.raw(all) || []); reveal(); }); });
      if (at) {
        var key = utils.evaluateLater(at);
        utils.effect(function () { key(function (k) { if (k === aimed) return; aimed = k; reached = !k; reveal(); }); });
      }
      utils.cleanup(function () { list.stop(); undo(); });
    });
  });
})();
