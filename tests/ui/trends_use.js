// Browser test: the Trends page in the hand of its user (docs/ui/screens.md): fingers, the keyboard, the search, the ways through the
// ranges, and what each role is told. What the charts say of the history is in trends.js and trends_truth.js.
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/trends_use.js <opentag-engine binary> [screenshot-dir]
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { P, startNode, trendPage, ranged } = require("./trend_page.js");
const { check, shot, watch, waitFor, problems } = w;

const SEC = 1000, MIN = 60 * SEC, HOUR = 60 * MIN;
// LEVEL and LEVEL_HIGH begin the same; nine tags are one more than the page takes
const NAMES = ["LEVEL", "LEVEL_HIGH", "T1", "T2", "T3", "T4", "T5", "T6", "T7"];

const LONG = "HEAT_EXCHANGER_OUTLET_TEMPERATURE_OF_LINE_7_IN_THE_BOILER_HOUSE";

function world() {
  const rows = [];
  for (let ago = 2 * HOUR; ago > 0; ago -= MIN) for (const name of NAMES) rows.push([ago, P + name, 20 + (ago / MIN) % 10, null, "good"]);
  return {
    tags: [...NAMES, "FREE", LONG].map((name) => ({ name, address: "CONST(5)", dtype: "float32", description: "Temperature behind the heat exchanger of line " + name + " in the boiler house" })),
    groups: [{ id: "all", name: "All values", select: { include: ["**"], exclude: [P + "FREE", P + LONG] }, trigger: { kind: "interval", every_ms: 60000 }, destination: "db", table: "all" }],
    tables: { all: rows },
  };
}
const crossed = async (page) => !(await page.locator("#trend-tip").isHidden());

// two fingers on a chart, the second one after the first
async function fingers(page, t, node) {
  await t.open(t.query("LEVEL") + "&" + ranged(node.now - HOUR, node.now - 10 * MIN));
  const cdp = await page.context().newCDPSession(page), plot = await t.plot("LEVEL"), at = (part, id) => ({ x: Math.round(plot.left + plot.width * part), y: Math.round(plot.top + plot.height / 2), id });
  const touch = async (type, ...touchPoints) => { await cdp.send("Input.dispatchTouchEvent", { type, touchPoints }); await t.painted(); };
  await cdp.send("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 2 });
  const url = page.url();
  await touch("touchStart", at(0.3, 0));
  await touch("touchStart", at(0.3, 0), at(0.7, 1));
  await touch("touchMove", at(0.3, 0), at(0.9, 1));
  await touch("touchEnd");
  for (const part of [0.2, 0.8]) { await touch("touchStart", at(part, 0)); await touch("touchEnd"); }
  check(page.url() === url && !problems.length, "a second finger chooses no range, and the taps after it only move the crosshair: " + problems.join());
  check(await crossed(page), "the values stay when the finger is lifted");
  const beside = await page.locator("#trend-span").boundingBox();
  await touch("touchStart", { x: Math.round(beside.x + 5), y: Math.round(beside.y + 5), id: 0 });
  await touch("touchEnd");
  check(!(await crossed(page)), "and go with a tap beside the chart");
  await touch("touchStart", at(0.3, 0));
  await touch("touchCancel");
  check(!(await crossed(page)), "and when the finger moves the page");
  await touch("touchStart", at(0.3, 0));
  for (const part of [0.4, 0.5, 0.6]) await touch("touchMove", at(part, 0));
  await touch("touchEnd");
  await waitFor(() => page.url() !== url, "the zoom");
  check(true, "one finger that is drawn along the chart does");
  await cdp.send("Emulation.setTouchEmulationEnabled", { enabled: false });
  await cdp.detach();
}

// a page that is scrolled: the values are in what can be seen of the charts
async function scrolled(page, t, node) {
  await t.open(t.query("LEVEL", "T1", "T2", "T3") + "&" + ranged(node.now - HOUR, node.now - 10 * MIN));
  await page.setViewportSize({ width: 1280, height: 600 });
  await t.settled();
  await page.locator("main").evaluate((e) => { e.scrollTop = 330; });
  await t.point("T2", 0.5);
  const tip = await page.locator("#trend-tip").boundingBox(), main = await page.locator("main").boundingBox();
  check(tip.y >= main.y && tip.y + tip.height <= main.y + main.height, `the values are not under the bar at the top: ${tip.y} and ${main.y}`);
  const time = await page.evaluate(() => { const b = document.querySelector(".tr-tip-time").getBoundingClientRect(), at = document.elementFromPoint(b.x + 5, b.y + 5); return !!at && !!at.closest("main"); });
  check(time, "and their time can be read");
  await page.setViewportSize({ width: 1280, height: 900 });
}

// the search with the keyboard
async function search(page, t) {
  const field = page.locator("#trend-add"), list = page.locator(".tr-options"), names = () => page.locator("#trend-options .tr-option-tag").allInnerTexts();
  const searches = [], heard = (r) => { if (/\/history\/tags\?limit=20&/.test(r.url())) searches.push(r); };
  // a search begins 0.2 s after the last key: this timer of the page is set after it, and is later
  const quiet = async () => { const before = searches.length; await page.evaluate(() => new Promise((done) => setTimeout(done, 300))); return searches.length === before; };
  page.on("request", heard);
  await t.open(t.query("T1"));
  await field.pressSequentially("LEVEL");
  await waitFor(async () => (await names()).length === 2, "the list");
  await page.keyboard.press("Escape");
  await list.waitFor({ state: "hidden" });
  check((await quiet()) && !(await list.isVisible()) && (await field.inputValue()) === "LEVEL", "Escape closes the list and leaves what was typed");
  await page.keyboard.press("Escape");
  check((await quiet()) && !(await list.isVisible()) && (await field.inputValue()) === "", "and once more empties the field");
  page.off("request", heard);
  await field.fill("T1");
  await list.waitFor();
  check((await names()).length === 0 && (await list.innerText()).includes("No other tag"), "a tag that is on the page already is not found again, and the list says so: " + (await list.innerText()));
  const member = (name) => t.member(name).waitFor();
  await field.fill("LEVEL");
  await waitFor(async () => (await names()).length === 2, "the list");
  await page.keyboard.press("Enter");
  await member("LEVEL");
  check((await page.locator(".tr-member").count()) === 2, "Enter takes the tag whose name was typed in full, though another begins the same");
  await field.fill(P + "T2");
  await page.keyboard.press("Enter");
  await member("T2");
  await list.waitFor({ state: "hidden" });
  check((await field.inputValue()) === "", "and does so when the list is not there yet");
}

// as many tags as the page takes
async function eight(page, t) {
  const field = page.locator("#trend-add"), focus = () => page.evaluate(() => document.activeElement.id), count = (n) => waitFor(async () => (await page.locator(".tr-member").count()) === n, n + " tags");
  await t.open(t.query(...NAMES.slice(0, 7)));
  await field.fill("T6");
  await page.keyboard.press("Enter");
  await count(8);
  await t.painted();
  check((await focus()) === "trend-add" && !(await field.isEditable()), "the keyboard stays at the search when the eighth tag is there");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Escape");
  check(!(await page.locator(".tr-options").isVisible()), "which finds no more");
  await t.member("T6").locator(".tr-remove").focus();
  await page.keyboard.press("Enter");
  await count(7);
  await t.painted();
  check((await focus()) === "trend-add" && (await field.isEditable()), "and when one of the eight is taken away");
}

// from range to range
async function ranges(page, t, node) {
  const length = async () => { const [a, b] = (await t.range()).match(/\d{4}-\d\d-\d\d \d\d:\d\d:\d\d/g).map((x) => Date.parse(x.replace(" ", "T"))); return Math.round((b - a) / SEC); };
  const click = async (id) => { await page.click(id); await t.painted(); await t.settled(); };
  await t.open(t.query("LEVEL") + "&range=15m");
  await click("#trend-pause");
  await t.mode("paused");
  await click("#trend-on");
  await t.mode("live");
  check(true, "Later goes on from a pause to what is now");

  await t.open(t.query("LEVEL") + "&range=1h");
  await t.drag("LEVEL", 0.4, 0.6);
  await page.mouse.up();
  await waitFor(async () => (await length()) < 13 * 60, "the zoom");
  const zoomed = await length();
  await click("#trend-out");
  check((await length()) === HOUR / SEC && page.url().includes("range=1h"), "Zoom out goes back to where the zoom began");
  await t.drag("LEVEL", 0.4, 0.6);
  await page.mouse.up();
  await waitFor(async () => (await length()) < 13 * 60, "the zoom");
  await click("#trend-back");
  await click("#trend-out");
  check(Math.abs((await length()) - 2 * zoomed) <= 2, `after Earlier it is twice what is on the screen: ${zoomed} s and ${await length()} s`);
  await page.goBack(); await page.goBack();
  await t.settled();
  await click("#trend-out");
  check((await length()) === HOUR / SEC, "and back at the zoom it is where that began");
}

async function back(page, t, base) {
  await page.goto(base + "/ui/#/dashboard");
  await page.reload(); // the page remembers its tags until then
  await page.waitForSelector("#view-dashboard");
  await page.click('.nav a[href="#/trends"]');
  await page.waitForSelector("#trend-add");
  await t.add("T3");
  await page.click("#trend-options li");
  await t.member("T3").waitFor();
  await page.goBack();
  await page.waitForSelector("#view-dashboard");
  check(true, "Back leaves the page after its first tag was added");
}

// a tag that no log group writes, for each role
async function roles(browser, page, t, base) {
  const link = (q) => q.locator('.tr-note a[href="#/logger"]');
  await t.open(t.query("FREE"));
  check(await link(page).isVisible(), "an administrator is sent to the Data Logger");
  const ctx = await w.newContext(browser), viewer = await ctx.newPage(), v = trendPage(viewer, base);
  watch(viewer, "viewer");
  await w.login(viewer, base, w.VIEWER);
  await v.open(v.query("FREE"));
  const outside = [];
  for (let width = 641; width <= 1401; width += 20) {
    await viewer.setViewportSize({ width, height: 800 });
    const right = await viewer.locator(".top a, .top button").evaluateAll((all) => Math.max(...all.map((e) => e.getBoundingClientRect().right)));
    if (right > width) outside.push(`${width}: ${Math.round(right)}`);
  }
  await viewer.setViewportSize({ width: 800, height: 800 });
  await shot(viewer, "trends-narrow");
  check(!outside.length, "nothing of the bar at the top is outside a window from 641 to 1401 pixels: " + outside.join(", "));
  check(!(await link(viewer).isVisible()) && (await v.notes()).includes("Somebody who may change the project can let a log group"), "a viewer is told who can do it: " + (await v.notes()));
  await ctx.close();
}

// all tags in one chart, each in the legend with its name, its value and the × in one row
async function legend(page, t) {
  for (const width of [1280, 1000, 700]) {
    await page.setViewportSize({ width, height: 900 });
    await t.open(t.query(...NAMES.slice(0, 8)) + "&range=1h&view=one");
    const rows = await page.locator(".tr-head").evaluateAll((heads) => heads.map((h) => {
      const middle = (c) => { const b = h.querySelector(c).getBoundingClientRect(); return b.top + b.height / 2; };
      return Math.max(...[".tr-tag", ".tr-now", ".tr-remove"].map(middle)) - Math.min(...[".tr-tag", ".tr-now", ".tr-remove"].map(middle));
    }));
    if (width === 1280) await shot(page, "trends-legend");
    check(rows.length === 8 && rows.every((r) => r < 8), `the legend of eight tags has a row for each at ${width} pixels: ${rows.map(Math.round)}`);
  }
  await page.setViewportSize({ width: 1280, height: 900 });
  await t.open(t.query("T1") + "&range=1h&view=one");
  const member = await t.member("T1").boundingBox(), box = await page.locator("#trend-charts").boundingBox();
  check(member.width > 0.9 * box.width && (await t.member("T1").locator(".tr-about").evaluate((e) => e.scrollWidth <= e.clientWidth)), "one tag has the whole width");
}

// the tags of a device in the project tree: a double click must meet the row that the first click met
async function projectTree(page, t, base) {
  const row = (name) => page.locator("#ws-tags tbody tr").filter({ has: page.getByText(name, { exact: true }) }), top = async () => (await row("T1").boundingBox()).y, moved = [];
  await page.goto(base + "/ui/#/tree/dev/" + encodeURIComponent("Plant A") + "/PLC1");
  await row("T1").waitFor();
  for (let width = 900; width <= 1700; width += 40) {
    await page.setViewportSize({ width, height: 900 });
    await page.goto(base + "/ui/#/tree/dev/" + encodeURIComponent("Plant A") + "/PLC1");
    await page.waitForSelector("#ws-tag-trend", { state: "hidden" });
    const before = await top();
    for (const name of ["T1", LONG]) {
      await row(name).click();
      await page.waitForSelector("#ws-tag-trend", { state: "visible" });
      await t.painted();
      if ((await top()) !== before) moved.push(`${width}: ${Math.round((await top()) - before)}`);
    }
  }
  check(!moved.length, "the rows stay where they are when one is chosen: " + moved.join(", "));
  for (const width of [1366, 1280, 1000]) {
    await page.setViewportSize({ width, height: 900 });
    await page.goto(base + "/ui/#/tree/dev/" + encodeURIComponent("Plant A") + "/PLC1");
    await page.waitForSelector("#ws-tag-trend", { state: "hidden" });
    await row("T3").getByText("T3", { exact: true }).dblclick();
    const dialog = page.locator("#ws-dlg");
    await dialog.waitFor();
    check(/PLC1 · T3$/.test(await dialog.getAttribute("aria-label")), `a double click opens the tag it was made on at ${width} pixels: ${await dialog.getAttribute("aria-label")}`);
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
  }
}

// a computer in Berlin, on the night the clocks went back: 02:30 came twice
async function clocks(browser, base) {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 900 }, timezoneId: "Europe/Berlin" }), page = await ctx.newPage(), t = trendPage(page, base);
  watch(page, "clocks");
  await w.login(page, base);
  await t.open(t.query("FREE") + "&from=2026-10-24T22:00:00.000Z&to=2026-10-25T01:30:00.000Z");
  check((await t.range()) === "2026-10-25 00:00:00 (UTC+02:00) to 2026-10-25 02:30:00 (UTC+01:00)", "each end of the range has its zone: " + (await t.range()));
  const url = page.url();
  await page.fill("input[name=trend-from]", "2026-10-25T01:00");
  await page.click("#trend-times button[type=submit]");
  await waitFor(() => page.url() !== url, "the range");
  check(page.url().includes("from=2026-10-24T23:00:00.000Z&to=2026-10-25T01:30:00.000Z"), "and the end that was not changed stays the second 02:30: " + page.url().split("&").slice(1).join("&"));
  await ctx.close();
}

async function main() {
  w.makeTmp();
  const node = await startNode("use", world()), browser = await w.launch();
  try {
    w.setShooting(true);
    const ctx = await w.newContext(browser), page = await ctx.newPage(), t = trendPage(page, node.base);
    watch(page, "use");
    await w.login(page, node.base);
    await page.setViewportSize({ width: 1280, height: 900 });
    await fingers(page, t, node);
    await scrolled(page, t, node);
    await search(page, t);
    await eight(page, t);
    await ranges(page, t, node);
    await back(page, t, node.base);
    await roles(browser, page, t, node.base);
    await legend(page, t);
    await clocks(browser, node.base);
    await projectTree(page, t, node.base);
  } finally {
    await browser.close();
  }
  if (problems.length) { console.error(problems.join("\n")); throw new Error(problems.length + " problem(s)"); }
  console.log("all checks passed");
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); w.cleanup(1); });
