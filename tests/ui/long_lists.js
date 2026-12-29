// The long lists of the web UI (D-795) on a large project: 2,000 devices, one of them with 5,000 tags, and some 62,000 system tags.
// Of a list only the rows in view are in the page; the keyboard, the filter, the selection, a link to one row, the periodic refresh
// and a screen reader have to work as if all of them were.
//   NODE_PATH=<dir with playwright> node tests/ui/long_lists.js <opentag-engine> [screenshot-dir]
"use strict";
process.argv.splice(3, 0, "unused");               // live_world.js reads <engine> <simulator> [shots]
const w = require("./live_world.js");
const { fs, path, check, waitFor, http, shot, ADMIN, problems } = w;

const DEVICES = 2000, TAGS = 5000;
const MOST_ROWS = 160;                             // in the page of one list, at this size of the window
const last = `T${TAGS - 1}`;

function project() {
  const device = (channel, name, tags) => ({ id: `${channel}/${name}`, channel, name, driver: "simulator", host: "sim", port: 0, scan_ms: 60000, min_scan_ms: 1000,
    tags: Array.from({ length: tags }, (_, i) => ({ name: "T" + i, address: `CONST(${i})`, dtype: "float32", description: i % 1000 === 7 ? "A longer description than the others have, so that its column would like to be wider" : "" })) });
  return { version: 2, revision: 1, name: "long", title: "Long", channels: [
    { name: "Plant", devices: Array.from({ length: DEVICES }, (_, i) => device("Plant", "D" + String(i).padStart(4, "0"), 2)) },
    { name: "Main", devices: [device("Main", "Big", TAGS)] }] };
}

// ---- what a list has in the page. `row` is a CSS selector of its rows
const drawn = (page, row) => page.locator(row + ":not(.long-gap)").count();
async function bounded(page, row, what) {
  const n = await drawn(page, row);
  check(n > 0 && n <= MOST_ROWS, `${what}: ${n} rows in the page`);
}
// Scrolls as somebody does with the wheel over the list, until `done` holds in the page.
async function wheel(page, over, by, done, arg, what) {
  const to = await page.locator(over).first().evaluate((el) => { const r = el.getBoundingClientRect(); return [(r.left + r.right) / 2, (Math.max(r.top, 0) + Math.min(r.bottom, innerHeight)) / 2]; });
  await page.mouse.move(...to);
  await waitFor(async () => { if (await page.evaluate(done, arg)) return true; await page.mouse.wheel(0, by); return false; }, what, 20000);
}
// is this row on the screen, and not cut off by what scrolls it? A function for the page.
const onScreen = (selector) => {
  const row = document.querySelector(selector);
  if (!row) return false;
  const r = row.getBoundingClientRect(), hit = document.elementFromPoint(r.left + Math.min(r.width, 200) / 2, r.top + r.height / 2);
  return !!hit && row.contains(hit);
};
const seen = (page, selector, what) => page.waitForFunction(onScreen, selector, { timeout: 15000 }).then(() => check(true, what));
const focused = (page, selector, what) => page.waitForFunction((s) => !!document.activeElement.closest(s), selector, { timeout: 15000 }).then(() => check(true, what));
// no hole where rows ought to be: from top to bottom of what scrolls the list there is a row at every point
const filled = (page, box, row) => page.waitForFunction(([box, row]) => {
  const b = document.querySelector(box).getBoundingClientRect(), bottom = Math.min(b.bottom, innerHeight) - 24;
  for (let y = Math.max(b.top, 0) + 40; y < bottom; y += 15) { const at = document.elementFromPoint(b.left + 90, y); if (!at || !at.closest(row)) return false; }
  return true;
}, [box, row], { timeout: 15000 });
const tagRow = (name) => `#ws-tags tbody tr[aria-rowindex="${Number(name.slice(1)) + 2}"]`;
const refreshed = (page) => page.waitForResponse((r) => r.url().includes("/Main/Big/values"), { timeout: 15000 });

async function run(page, base) {
  const asked = [];
  page.on("request", (r) => { if (r.url().includes("/api/v1/")) asked.push(decodeURIComponent(r.url().split("/api/v1/")[1])); });
  const go = (hash) => page.goto(base + "/ui/#/" + hash);

  // ---- the tree of the devices
  await page.waitForSelector('#tree-list li[data-key="dev:Plant/D0000"]');
  await bounded(page, "#tree-list > li", "the tree");
  const first = await page.locator('#tree-list li[data-key="dev:Plant/D0002"]').evaluate((li) => [li.getAttribute("aria-level"), li.getAttribute("aria-posinset"), li.getAttribute("aria-setsize")].join());
  check(first === `3,3,${DEVICES}`, "a device says which one of all it is: " + first);
  check(await page.locator("#tree-list > li.long-gap").evaluateAll((all) => all.every((li) => li.getAttribute("aria-hidden") === "true")), "what stands in for the others is hidden from a screen reader");
  await shot(page, "tree");
  await wheel(page, "#tree-list", 9000, onScreen, '#tree-list li[data-key="events"]', "the end of the tree");
  check(true, "the wheel reaches the end of the tree");
  await filled(page, ".ws-tree", "#tree-list > li:not(.long-gap)");
  await bounded(page, "#tree-list > li", "the tree at its end");
  await page.locator('#tree-list li[data-key="events"] a').focus();
  await page.keyboard.press("Home");
  await focused(page, 'li[data-key="root"]', "Home goes to the first row, which was not drawn");
  await seen(page, '#tree-list li[data-key="root"]', "and it is on the screen");
  await page.keyboard.press("End");
  await focused(page, 'li[data-key="events"]', "End goes to the last one");
  await page.keyboard.press("Home");
  for (let i = 0; i < 150; i += 1) await page.keyboard.press("ArrowDown");
  await focused(page, 'li[data-key="dev:Plant/D0148"]', "150 times down is 150 rows down");
  await wheel(page, "#tree-list", 9000, onScreen, '#tree-list li[data-key="events"]', "the end of the tree");
  check(await page.evaluate(() => document.activeElement.closest("li").getAttribute("data-key")) === "dev:Plant/D0148", "the row with the keyboard stays, wherever the tree is scrolled to");
  await page.keyboard.press("ArrowDown");
  await focused(page, 'li[data-key="dev:Plant/D0149"]', "the next key goes on from there");
  await seen(page, '#tree-list li[data-key="dev:Plant/D0149"]', "and brings it back on the screen");
  for (let i = 0; i < 40; i += 1) await page.keyboard.press("ArrowUp");
  await seen(page, '#tree-list li[data-key="dev:Plant/D0109"]', "a row that is reached upwards is not below the filter");
  check(await page.evaluate(onScreen, ".ws-tree input[type=search]"), "which stays in reach");
  await page.fill(".ws-tree input[type=search]", "D1999");
  await seen(page, '#tree-list li[data-key="dev:Plant/D1999"]', "the filter finds a device that was not drawn");
  await page.waitForFunction(() => [...document.querySelectorAll("#tree-list > li")].some((li) => /D1999\._System/.test(li.textContent)));
  check(asked.some((u) => u.startsWith("system/tags") && u.includes("q=d1999")), "and its system tags, for which the engine is asked");
  await page.fill(".ws-tree input[type=search]", "");

  // ---- the devices of a channel
  await go("tree/ch/Plant");
  await page.waitForSelector("#ws-devices tbody tr[tabindex]");
  await bounded(page, "#ws-devices tbody tr", "the devices of a channel");
  check((await page.getAttribute("#ws-devices", "aria-rowcount")) === String(DEVICES + 1), "the table says how many rows it has");
  const widths = () => page.$$eval("#ws-devices thead th", (all) => all.map((th) => Math.round(th.getBoundingClientRect().width)).join());
  const before = await widths();
  await wheel(page, "#ws-devices tbody", 9000, onScreen, `#ws-devices tbody tr[aria-rowindex="${DEVICES + 1}"]`, "the last device");
  check(true, "the wheel reaches the last device");
  await filled(page, ".ws-grid-wrap", "#ws-devices tr:not(.long-gap)");
  check((await widths()) === before, "the columns keep their widths");

  // ---- the tags of a large device, from a link to one of them
  asked.length = 0;
  await go("tree/tag/Main/Big/T4321");
  await seen(page, tagRow("T4321"), "a link to a tag shows its row");
  await seen(page, '#tree-list li[data-key="tag:Main/Big/T4321"]', "in the tree too");
  check((await page.locator(tagRow("T4321") + ".sel").count()) === 1, "it is the selected one");
  await page.waitForFunction((s) => document.querySelector(s).lastElementChild.textContent === "4321", tagRow("T4321"));
  check(true, "it has its value");
  await bounded(page, "#ws-tags tbody tr", "the tags of a device");
  await shot(page, "tags");
  // the first answer came before anybody knew how large the device is, or for the tags in view only
  await refreshed(page);
  const values = asked.filter((u) => u.startsWith("devices/Main/Big/values"));
  check(values.every((u) => u.includes("tag=T")), "only the values of tags in view are asked for");
  await page.waitForFunction(() => [...document.querySelectorAll("#ws-tags tbody tr[tabindex]")].every((r) => r.children[1].textContent === "T" + r.lastElementChild.textContent));
  await wheel(page, "#ws-tags tbody", 9000, onScreen, tagRow(last), "the last tag");
  await page.waitForFunction(() => [...document.querySelectorAll("#ws-tags tbody tr[tabindex]")].every((r) => r.children[1].textContent === "T" + r.lastElementChild.textContent));
  check(true, "every row that comes into view gets its value");

  // ---- the keyboard, a refresh, and a list that is scrolled away
  await page.click(tagRow(last));
  await page.keyboard.press("ArrowUp");
  await focused(page, tagRow(`T${TAGS - 2}`), "the arrows go from row to row");
  await wheel(page, "#ws-tags tbody", -20000, onScreen, tagRow("T0"), "the first tag");
  const top = () => page.$eval(".ws-grid-wrap", (el) => el.scrollTop);
  const was = await top();
  await refreshed(page); await refreshed(page);
  check((await top()) === was && await page.evaluate((s) => document.activeElement.matches(s), tagRow(`T${TAGS - 2}`)), "two refreshes later the list is where it was, and so is the keyboard");
  check(await page.evaluate(onScreen, tagRow("T0")), "with the first tag on the screen");
  await page.keyboard.press("ArrowUp");
  await seen(page, tagRow(`T${TAGS - 3}`), "the next key brings the list back to the row that has the keyboard");

  // ---- several tags at once, most of them not drawn
  const picked = (n) => page.waitForFunction((n) => document.querySelector(".ws-pane-head .picked").textContent.startsWith(String(n)), n).then(() => check(true, `${n} tags are selected`));
  await page.keyboard.press("Control+a");
  await picked(TAGS);
  await page.locator(tagRow(`T${TAGS - 3}`)).click();
  await wheel(page, "#ws-tags tbody", -20000, onScreen, tagRow("T10"), "the first tags");
  await page.locator(tagRow("T10")).click();
  await wheel(page, "#ws-tags tbody", 9000, onScreen, tagRow(`T${TAGS - 2}`), "the last tags");
  await page.locator(tagRow(`T${TAGS - 2}`)).click({ modifiers: ["Shift"] });
  await picked(TAGS - 11);
  await wheel(page, "#ws-tags tbody", -5000, (s) => !document.querySelector(s), tagRow(last), "rows in between");
  check((await page.locator("#ws-tags tbody tr[tabindex]:not(.sel)").count()) === 0, "the rows in between are drawn as selected ones");
  await shot(page, "tags-selected");
  await page.locator("#ws-tags tbody tr.sel").nth(40).click({ button: "right" });
  await page.locator("#ws-ctx button", { hasText: /^Disable/ }).click();
  const off = async () => (await http(w.port, "GET", "/api/v1/devices/Main/Big/tags", ADMIN)).json.tags.filter((t) => t.enabled === false).map((t) => t.name);
  await waitFor(async () => (await off()).length > 0, "the tags to be switched off");
  const gone = await off();
  check(gone.length === TAGS - 11 && gone[0] === "T10" && gone[gone.length - 1] === `T${TAGS - 2}`, "what is done to the selection is done to all of it: " + gone.length);
  await page.keyboard.press("Escape");

  // ---- the filter, and a cell that is being edited
  await page.fill(".ws-pane-filter", "T49");
  await page.waitForFunction(() => document.querySelector("#ws-tags").getAttribute("aria-rowcount") === "112");
  check(true, "the filter counts what it lets through");
  await page.fill(".ws-pane-filter", "T777");
  await page.waitForFunction(() => !document.querySelector("#ws-tags").hasAttribute("aria-rowcount"));
  check((await drawn(page, "#ws-tags tbody tr")) === 1 && (await page.locator("#ws-tags .long-gap").count()) === 0, "a short list is a plain table");
  await page.fill(".ws-pane-filter", "");
  await page.waitForSelector("#ws-tags[aria-rowcount]");
  await wheel(page, "#ws-tags tbody", -20000, onScreen, tagRow("T3"), "the first tags");
  await page.locator(tagRow("T3") + " td[data-col=description]").dblclick();
  await page.fill("#ws-cell-edit", "Changed out of sight");
  await wheel(page, "#ws-tags tbody", 9000, onScreen, tagRow(last), "the last tag");
  check((await page.inputValue("#ws-cell-edit")) === "Changed out of sight", "a cell that is being edited stays open while the list is scrolled");
  await page.keyboard.press("Enter");
  await waitFor(async () => (await http(w.port, "GET", "/api/v1/devices/Main/Big/tags", ADMIN)).json.tags[3].description === "Changed out of sight", "the edited cell to be saved");
  check(true, "and is saved");

  // ---- the system tags come a page at a time
  asked.length = 0;
  await go("tree/sys/Plant.D1500._System._Error");
  await seen(page, "#ws-sys tbody tr.sel", "a link to a system tag shows its row");
  check(/^Plant\.D1500\._System\._Error$/.test(await page.textContent("#ws-sys tbody tr.sel td:nth-child(2)")), "the right one");
  const total = Number(await page.getAttribute("#ws-sys", "aria-rowcount")) - 1;
  check(total > 50000 && (await page.textContent(".ws-pane-head")).includes(String(total)), `the number of all of them is known: ${total}`);
  await bounded(page, "#ws-sys tbody tr", "the system tags");
  await bounded(page, "#tree-list > li", "the tree with the system tags open");
  await shot(page, "system-tags");
  await page.locator("#ws-sys tbody tr.sel").click();
  await page.keyboard.press("ArrowDown");
  await page.waitForFunction(() => /^Plant\.D1500\._System\._ErrorCount/.test(document.activeElement.closest("tr").children[1].textContent));
  check(true, "the arrows go through the system tags");
  await page.evaluate(() => { const b = document.querySelector(".ws-grid-wrap"); b.scrollTop = b.scrollHeight; });
  await page.waitForFunction(() => { const rows = document.querySelectorAll("#ws-sys tbody tr[tabindex]"); return /^_System\./.test(rows[rows.length - 1].children[1].textContent); });
  check(true, "the last one is a tag of the node");
  await page.fill(".ws-pane-filter", "D0042._system");
  await page.waitForFunction(() => { const rows = [...document.querySelectorAll("#ws-sys tbody tr[tabindex]")]; return rows.length > 5 && rows.every((r) => /^Plant\.D0042\._System/.test(r.children[1].textContent)); });
  check(true, "the filter goes through all of them");
  await page.fill(".ws-pane-filter", "");
  const whole = asked.filter((u) => u.startsWith("system/tags") && !/[?&](limit|prefix)=/.test(u));
  check(whole.length === 0 && asked.some((u) => u.includes("limit=")), "the whole list is never asked for");

  // ---- the Quick Client
  await go("quick/Main/Big");
  await page.waitForSelector("#quick-values tbody tr[data-tag]");
  await bounded(page, "#quick-values tbody tr", "the Quick Client");
  await seen(page, ".quick-tree a[aria-current=true]", "the chosen device is on the screen");
  await bounded(page, ".quick-tree li", "its devices");
  check(await page.evaluate(onScreen, '#quick-values tr[data-tag="T0"]'), "and so is the first value: only the list of the devices is scrolled");
  check((await page.getAttribute("#quick-values", "aria-rowcount")) === String(TAGS + 1), "its table says how many tags there are");
  await page.evaluate(() => { const [a, b] = ["T1", "T10"].map((t) => document.querySelector(`#quick-values tr[data-tag="${t}"] code`).firstChild); document.getSelection().setBaseAndExtent(a, 0, b, 3); });
  await wheel(page, "main", 400, () => !!document.querySelector('#quick-values tr[aria-rowindex="150"]'), null, "further values");
  check(/^T1\b[^]*T10$/.test(await page.evaluate(() => document.getSelection().toString().trim())), "text that is selected stays selected while the list is scrolled");
  await page.evaluate(() => document.getSelection().removeAllRanges());
  await wheel(page, "#quick-values tbody", 9000, onScreen, '#quick-values tr[data-tag="T999"]', "the last value by name");
  check(true, "the page scrolls to the last value");
  await shot(page, "quick");
  await page.fill(".quick-main input[type=search]", "T4998");
  await seen(page, '#quick-values tr[data-tag="T4998"]', "the filter finds a value");

  // ---- the other pages with a row for each device or tag
  for (const [hash, row, end, what] of [
    ["dashboard", "#view-dashboard .dash-grid tbody tr", "Big", "the dashboard"],
    ["channel/Plant", "#view-channel table.responsive tbody tr", "D1999", "the page of a channel"],
    ["device/Main/Big", "#view-device table.values tbody tr", "T999", "the page of a device"],
    ["edit/Main/Big", "#tags-body tr", last, "the tags of the device editor"],
    ["check", "#view-check .cards + .table-wrap tbody tr", "Big", "the check page"]]) {
    await go(hash);
    await page.waitForSelector(row + ".long-gap", { state: "attached", timeout: 30000 });
    await bounded(page, row, what);
    await wheel(page, "main", 9000, ([row, end]) => {
      const rows = document.querySelectorAll(row + ":not(.long-gap)"), it = rows[rows.length - 1];
      return it.querySelector("td").textContent.trim() === end && it.getBoundingClientRect().top < innerHeight;
    }, [row, end], "the end of " + what);
    check(true, "the last row can be scrolled to: " + end);
  }

  // ---- the page of a device reads the values of the rows in view, and the counts from the status (D-817)
  await go("dashboard");
  await page.waitForSelector("#view-dashboard .dash-grid tbody tr:not(.long-gap)");
  await go("device/Main/Big");
  const live = "#view-device table.values tbody tr:not(.long-gap)";
  await page.waitForFunction((row) => { const r = document.querySelector(row); return r && r.cells[1].textContent === "0"; }, live);
  check(await page.locator("#view-device h2 small").first().textContent().then((t) => t.includes(`${TAGS} good`)), "the page of a device counts all its tags");
  const mark = asked.length;
  for (let i = 0; i < 2; i += 1) await refreshed(page);
  const reads = asked.slice(mark).filter((u) => u.startsWith("devices/Main/Big/values"));
  check(reads.length > 0 && reads.every((u) => u.includes("tag=T")), "after the first time it asks for the values in view only");
  await wheel(page, "main", 9000, (row) => { const all = document.querySelectorAll(row); return all[all.length - 1].cells[0].textContent.trim() === "T999"; }, live, "the last value of the device");
  await page.waitForFunction((row) => [...document.querySelectorAll(row)].every((r) => Number(r.cells[1].textContent.replace(/[^0-9.]/g, "")) === Number(r.cells[0].textContent.trim().slice(1)) && r.cells[2].textContent === "good" && /^\d{4}-/.test(r.cells[3].textContent)), live, { timeout: 15000 });
  check(true, "and the rows that came into view have their values");
  await go("edit/Main/Big");
  await page.locator("#tags-body button").first().click();
  await page.fill("#tags-body input[name=description]", "Typed");
  await page.locator("#tag-create input[name=name]").focus();
  await page.waitForFunction(() => !document.querySelector("#tags-body input") && document.querySelectorAll("#tags-body tr").length > 20);
  await seen(page, "#tag-create", "the form below the list stays on the screen when the rows above it are drawn");
  await wheel(page, "main", -20000, () => !!document.querySelector("#tags-body input[name=description]"), null, "the first tag");
  check((await page.inputValue("#tags-body input[name=description]")) === "Typed", "a tag that is being edited is still that when it comes back into view");

  // ---- the picker: a page at a time, and of those the rows in view
  await go("streamnew");
  await page.click("#stream-pick");
  for (const name of ["Main", "Main/Big"]) await page.locator(`#pick-tree [data-path="${name}"] .br-chev`).click();
  const at = (text) => page.waitForFunction((t) => (document.querySelector("#pick-tree .at") || document.body).textContent.includes(t), text, { timeout: 15000 });
  await page.waitForSelector("#pick-tree .long-gap", { state: "attached" });
  for (let n = 200; n <= 1000; n += 200) {
    await page.keyboard.press("End");
    await at(`(${TAGS - n} left)`);
    if (n < 1000) { await page.keyboard.press("Enter"); await at("T" + n); }      // the first one of the next page
  }
  await bounded(page, "#pick-tree .br-row", "the picker with 1,000 tags open");
  await page.keyboard.press("ArrowUp");
  await at("T999");
  await seen(page, "#pick-tree .at", "the row of the keyboard is on the screen");
  check(await page.evaluate(() => !!document.getElementById(document.querySelector("#pick-tree").getAttribute("aria-activedescendant"))), "and a screen reader finds it");
  await page.keyboard.press("Shift+Home");
  await page.waitForFunction(() => document.querySelector("#pick-count").textContent === "1003 picked");
  check(true, "Shift and Home pick everything on the way, drawn or not");
  await shot(page, "picker");
  await page.keyboard.press("Escape");

  // ---- a phone
  await page.setViewportSize({ width: 390, height: 844 });
  await go("dashboard");
  await page.waitForSelector("#view-dashboard .dash-grid tr.long-gap", { state: "attached" });
  await bounded(page, "#view-dashboard .dash-grid tbody tr", "the dashboard on a phone");
  await wheel(page, "main", 40000, () => [...document.querySelectorAll("#view-dashboard .dash-grid a")].some((a) => a.textContent === "Big"), null, "the last device on a phone");
  check(true, "every device can be scrolled to");
  await shot(page, "phone");
}

async function main() {
  w.makeTmp();
  w.port = await w.freePort();
  const dir = w.nodeConfig("long", w.port, []);
  fs.writeFileSync(path.join(dir, "project.json"), JSON.stringify(project()));
  w.startEngine("long", dir);
  const browser = await w.launch();
  try {
    await waitFor(async () => (await http(w.port, "GET", "/health/ready")).status === 200, "the engine", 120000);
    const page = await (await w.newContext(browser, false)).newPage();
    w.setShooting(true);
    w.watch(page, "long");
    await w.login(page, `http://127.0.0.1:${w.port}`);
    await run(page, `http://127.0.0.1:${w.port}`);
    check(problems.length === 0, "no console error or CSP violation: " + problems.join("; "));
    w.cleanup(0);
  } catch (e) {
    console.error(e);
    if (problems.length) console.error(problems.join("\n"));
    w.cleanup(1);
  }
}
main();
