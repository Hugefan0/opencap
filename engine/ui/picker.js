// The tag picker (UI-08, D-775): a dialog with the project as a tree, for every page that names tags. app.js fetches this file when
// somebody opens the picker for the first time, so it is no part of what opening the web UI takes.
//
// It asks for one level at a time (`GET /api/v1/browse`), and for a page of it at a time, so it stays small with 200,000 tags.
// `opentagPicker(ui, o)` opens it. `o` says what is wanted:
//   title      the heading
//   multi      several entries, with Shift, Ctrl and the space bar; else one tag
//   branches   a channel, device or group is an answer itself; else the tags below it are, at most `most` of them
//   system     whether the switch for the system tags is there
//   done(l)    gets the entries: `{kind, path, name, system, pattern}`; `pattern` is what a stream or a log group selects it with
(function () {
  "use strict";
  var PAGE = 200, SEARCH_WAIT_MS = 250, MOST = 100, INDENT_PX = 16;

  function make(tag, attrs, inner) {
    var el = document.createElement(tag);
    Object.keys(attrs || {}).forEach(function (k) { if (k === "class") el.className = attrs[k]; else el.setAttribute(k, attrs[k]); });
    [].concat(inner === undefined ? [] : inner).forEach(function (x) { el.append(x); });
    return el;
  }

  function pattern(item) {
    if (item.kind === "tag") return item.path;
    return item.kind === "group" ? "group:" + item.path : item.path + "/**";
  }

  window.opentagPicker = function (ui, o) {
    var tr = ui.tr, most = o.most || MOST;
    // `root` is what cannot be seen itself: its entries are the channels, or what a search found
    var root = null, rows = [], picked = new Map(), at = -1, from = -1, wait = null, closed = false, busy = false;

    var close = make("button", { type: "button", "class": "link close", "aria-label": tr("shell.close") }, "×");
    var search = make("input", { type: "search", name: "pick-search", autocomplete: "off", spellcheck: "false", placeholder: tr("pick.search"), "aria-label": tr("pick.search") });
    var system = make("input", { type: "checkbox", name: "pick-system" });
    var tree = make("div", { "class": "br-tree", id: "pick-tree", role: "tree", tabindex: "0", "aria-label": tr("pick.tree") });
    if (o.multi) tree.setAttribute("aria-multiselectable", "true");
    var error = make("p", { "class": "error small", id: "pick-error", role: "alert" });
    var count = make("span", { "class": "muted small left", id: "pick-count", role: "status" });
    var cancel = make("button", { type: "button" }, tr("ws.cancel"));
    var ok = make("button", { type: "button", "class": "primary", id: "pick-ok" }, tr("pick.ok"));
    var bar = make("div", { "class": "br-bar" }, search);
    if (o.system) bar.append(make("label", { "class": "check small" }, [system, " " + tr("pick.system")]));
    var box = make("div", { id: "pick-dlg", "class": "ws-dlg", role: "dialog", "aria-modal": "true", "aria-label": o.title, tabindex: "-1" }, [
      make("div", { "class": "ws-dlg-head" }, [make("h2", {}, o.title), close]),
      make("div", { "class": "ws-dlg-body" }, [bar, tree, make("p", { "class": "muted small" }, tr(o.multi ? "pick.help_many" : "pick.help_one")), error]),
      make("div", { "class": "ws-dlg-foot" }, [count, cancel, ok])]);
    var modal = make("div", { "class": "ws-modal" }, box);

    // ---- what the engine is asked
    function ask(query) {
      if (system.checked) query.include_system = "true";
      var text = Object.keys(query).map(function (k) { return k + "=" + ui.enc(query[k]); }).join("&");
      return ui.call("GET", "/api/v1/browse?" + text);
    }
    function failed(e) { error.textContent = e.message; }
    // a page more of what is below an entry; an answer for a tree that is no longer shown is dropped
    function load(node) {
      var tree_ = root, query = { path: node.item ? node.item.path : "", limit: PAGE, offset: node.below.length };
      if (node.q) query.q = node.q;
      if (node.loading) return Promise.resolve();
      node.loading = true;
      draw();
      return ask(query).then(function (page) {
        if (closed || root !== tree_) return;
        node.loading = false; node.asked = true; node.total = page.total;
        page.items.forEach(function (item) { node.below.push({ item: item, level: node.level + 1, below: [], total: 0 }); });
        error.textContent = "";
        draw();
      }).catch(function (e) { if (closed || root !== tree_) return; node.loading = false; node.open = !!node.asked; failed(e); draw(); });
    }
    function restart() {
      root = { item: null, level: 0, below: [], total: 0, open: true, q: search.value.trim() };
      at = from = -1;
      return load(root);
    }

    // ---- the rows
    function flat(node, out) {
      node.below.forEach(function (n) { out.push(n); if (n.open) flat(n, out); });
      if (node.loading || node.total > node.below.length) out.push(node.rest || (node.rest = { more: node, level: node.level + 1 }));
      else if (node.asked && !node.total) out.push({ none: true, level: node.level + 1 });
      return out;
    }
    function drawRow(n, i) {
      var row = make("div", { "class": "br-row" + (i === at ? " at" : ""), id: "pick-row-" + i, role: "treeitem", "aria-level": n.level, "data-i": i });
      row.style.paddingLeft = 6 + (n.level - 1) * INDENT_PX + "px";
      if (n.none) { row.className += " muted small"; row.append(tr(root.q ? "pick.nothing_found" : "pick.empty")); return row; }
      if (n.more) {
        row.append(n.more.loading ? make("span", { "class": "muted small" }, tr("pick.loading"))
          : make("span", { "class": "link small pick-more" }, tr("pick.more", { n: n.more.total - n.more.below.length })));
        return row;
      }
      var item = n.item, on = picked.has(item.path), branch = item.kind !== "tag";
      row.setAttribute("aria-selected", String(on));
      row.setAttribute("data-path", item.path);
      if (on) row.className += " on";
      if (branch) row.setAttribute("aria-expanded", String(!!n.open));
      row.append(make("span", { "class": "br-chev", "aria-hidden": "true" }, branch ? (n.open ? "▾" : "▸") : ""));
      row.append(make("span", { "class": "br-name" }, root.q ? item.path : item.name));
      if (branch) row.append(make("span", { "class": "muted small" }, tr("pick.tags_n", { n: item.tags })));
      else row.append(make("span", { "class": "muted small" }, item.dtype), make("code", { "class": "br-addr" }, item.address || ""));
      if (item.description) row.append(make("span", { "class": "br-desc muted small" }, item.description));
      return row;
    }
    // of a long tree the rows in view (longlist.js), and the one that the keyboard is at
    var list = window.opentagLongList(tree, {
      key: function (n) { return n; },
      keep: function () { return rows[at]; },
      draw: function (part, places) {
        Array.prototype.slice.call(tree.querySelectorAll(".br-row")).forEach(function (row) { row.remove(); });
        var last = tree.querySelector(".long-gap:last-child");
        part.forEach(function (n, k) { tree.insertBefore(drawRow(n, places[k]), last); });
        if (at >= 0) tree.setAttribute("aria-activedescendant", "pick-row-" + at); else tree.removeAttribute("aria-activedescendant");
      },
    });
    function draw() {
      rows = flat(root, []);
      if (at >= rows.length) at = rows.length - 1;
      list.set(rows);
      count.textContent = o.multi ? tr("pick.selected", { n: picked.size }) : Array.from(picked.keys()).join("");
      ok.disabled = !picked.size;   // not while it asks: a button that is switched off loses the keyboard
    }

    // ---- what is picked
    function may(n) { return !!n && !!n.item && (o.multi || n.item.kind === "tag"); }
    function range(a, b) { for (var i = Math.min(a, b); i <= Math.max(a, b); i += 1) if (may(rows[i])) picked.set(rows[i].item.path, rows[i].item); }
    function pick(i, add, extend) {
      var n = rows[i];
      at = i;
      if (!may(n)) { from = i; draw(); return; }
      if (o.multi && extend && from >= 0) { if (!add) picked.clear(); range(from, i); }
      else {
        var had = picked.has(n.item.path);
        if (!o.multi || !add) picked.clear();
        if (add && had && o.multi) picked.delete(n.item.path); else picked.set(n.item.path, n.item);
        from = i;
      }
      draw();
    }
    function toggle(n, open) {
      if (!n || !n.item || n.item.kind === "tag" || !!n.open === open) return;
      n.open = open; from = -1;
      if (open && !n.asked) load(n); else draw();
    }
    function answer(items) {
      shut();
      o.done(items.map(function (i) { return { kind: i.kind, path: i.path, name: i.name, system: !!i.system, pattern: pattern(i) }; }));
    }
    // the tags below what is picked, each once; not cut short: too many are refused with their number
    function finish() {
      var items = Array.from(picked.values()), found = new Map();
      if (!items.length || busy) return;
      if (o.branches || items.every(function (i) { return i.kind === "tag"; })) { answer(items); return; }
      busy = true; error.textContent = ""; draw();
      items.reduce(function (before, item) {
        return before.then(function () {
          if (item.kind === "tag") { found.set(item.path, item); return; }
          return ask({ path: item.path, all: "true", limit: most }).then(function (page) {
            if (page.total > most) throw new Error(tr("pick.too_many", { path: item.path, n: page.total, most: most }));
            page.items.forEach(function (tag) { found.set(tag.path, tag); });
          });
        });
      }, Promise.resolve()).then(function () {
        if (found.size > most) throw new Error(tr("pick.too_many", { path: tr("pick.selection"), n: found.size, most: most }));
        if (!closed) answer(Array.from(found.values()));
      }).catch(function (e) { busy = false; if (!closed) { failed(e); draw(); } });
    }

    // ---- keys and clicks
    function shut() {
      if (closed) return;
      closed = true;
      list.stop();
      clearTimeout(wait);
      window.removeEventListener("hashchange", shut);
      ui.uncover("pick-dlg");
      modal.remove();
    }
    tree.addEventListener("click", function (ev) {
      var row = ev.target.closest(".br-row"), i = row ? Number(row.getAttribute("data-i")) : -1, n = rows[i];
      if (!n || n.none) return;
      if (n.more) { at = i; load(n.more); return; }
      if (ev.target.closest(".br-chev") || (!o.multi && n.item.kind !== "tag")) { at = i; toggle(n, !n.open); return; }
      // the second click of two: the rows were drawn anew after the first, so the browser has no `dblclick` for them
      if (ev.detail === 2 && picked.has(n.item.path)) { if (n.item.kind === "tag") finish(); else toggle(n, !n.open); return; }
      pick(i, ev.ctrlKey || ev.metaKey, ev.shiftKey);
    });
    function step(to, extend) {
      if (!rows.length) return;
      to = Math.max(0, Math.min(rows.length - 1, to));
      if (extend && o.multi) { if (from < 0) from = Math.max(at, 0); pick(to, false, true); } else { at = to; draw(); }
      list.go(at);
    }
    function parentOf(i) { for (var k = i - 1; k >= 0; k -= 1) if (rows[k].level < rows[i].level) return k; return i; }
    tree.addEventListener("keydown", function (ev) {
      var n = rows[at], page = Math.max(1, Math.floor(tree.clientHeight / 24) - 1);
      switch (ev.key) {
        case "ArrowDown": step(at + 1, ev.shiftKey); break;
        case "ArrowUp": step(at - 1, ev.shiftKey); break;
        case "PageDown": step(at + page, ev.shiftKey); break;
        case "PageUp": step(at - page, ev.shiftKey); break;
        case "Home": step(0, ev.shiftKey); break;
        case "End": step(rows.length - 1, ev.shiftKey); break;
        case "ArrowRight": if (n && n.open) step(at + 1); else toggle(n, true); break;
        case "ArrowLeft": if (n && n.open) toggle(n, false); else if (n) step(parentOf(at)); break;
        case " ": if (n && n.more) load(n.more); else if (n) pick(at, true, false); break;
        case "Enter":
          if (n && n.more) load(n.more);
          else if (picked.size) finish();
          else if (may(n)) { pick(at, false, false); finish(); }
          else if (n) toggle(n, !n.open);
          break;
        default: return;
      }
      ev.preventDefault();
    });
    search.addEventListener("input", function () { clearTimeout(wait); wait = setTimeout(restart, SEARCH_WAIT_MS); });
    search.addEventListener("keydown", function (ev) { if (ev.key === "ArrowDown") { ev.preventDefault(); tree.focus(); step(0); } });
    system.addEventListener("change", function () { picked.forEach(function (i, path) { if (i.system) picked.delete(path); }); restart(); });
    // the page behind has keys of its own, Escape for its dialog among them: none of these reaches it
    modal.addEventListener("keydown", function (ev) {
      ev.stopPropagation();
      if (ev.key === "Escape") { ev.preventDefault(); shut(); }
      if (ev.key !== "Tab") return;
      var stops = Array.prototype.filter.call(box.querySelectorAll("button, input, [tabindex='0']"), function (el) { return !el.disabled; });
      var last = ev.shiftKey ? stops[0] : stops[stops.length - 1];
      if (document.activeElement === last) { ev.preventDefault(); (ev.shiftKey ? stops[stops.length - 1] : stops[0]).focus(); }
    });
    close.addEventListener("click", shut);
    cancel.addEventListener("click", shut);
    ok.addEventListener("click", finish);
    window.addEventListener("hashchange", shut);

    document.body.append(modal);
    ui.cover("pick-dlg");
    restart();
  };
})();
