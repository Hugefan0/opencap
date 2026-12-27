"use strict";
// Shared by the tests of the user accounts (signing_in.js, users.js): a node with the accounts that a test wants, a visitor with a
// browser of their own, and what a person sees of the page. Not a test.
const w = require("./live_world.js");
const { fs, path, check, watch, waitFor, http, problems } = w;
const TEXTS = JSON.parse(fs.readFileSync(path.join(__dirname, "../../engine/ui/i18n/en.json"), "utf8"));
// what a browser says while an engine is not there
const GONE = /ERR_CONNECTION_REFUSED|ERR_CONNECTION_RESET|ERR_EMPTY_RESPONSE|WebSocket connection/;
const NEW_PASSWORD = "chosen by myself", DEVICE = { id: "Sim/S1", driver: "simulator", host: "sim", port: 0, tags: [{ name: "Count", address: "COUNTER", dtype: "int32" }] };

// the English words of a key, as a reader sees them
const words = (key, vars = {}) => TEXTS[key].replace(/<\/?\w+>/g, "").replace(/\{(\w+)\}/g, (_, k) => vars[k]);
const shows = (page, scope, key, vars) =>
  waitFor(async () => await page.isVisible(scope) && (await page.locator(scope).innerText()).replace(/[⟦⟧]/g, "").replace(/\s+/g, " ").includes(words(key, vars)), `"${words(key, vars)}" in ${scope}`, 15000);
const visible = (page, selector) => page.waitForSelector(selector, { state: "visible", timeout: 15000 });
const hidden = (page, selector) => page.waitForSelector(selector, { state: "hidden", timeout: 15000 });
const session = (page) => page.evaluate(() => sessionStorage.getItem("opentag.session"));
const keyboardAt = (page, selector) => waitFor(() => page.evaluate((s) => document.activeElement.matches(s), selector), "the keyboard at " + selector, 15000);
const fill = async (page, scope, fields) => { for (const [name, value] of Object.entries(fields)) await page.fill(`${scope} input[name=${name}]`, value); };

// `people` as in writeAccounts, or null for a node without accounts; `settings` is more of `api:` in node.yaml, `more` more of the
// file. Whoever listens on the `network` lets nobody read without an account.
async function node(name, { people, settings = "", more = "", network = false }) {
  const port = await w.freePort(), dir = w.nodeConfig(name, port, [DEVICE], more), file = path.join(dir, "node.yaml");
  const yaml = fs.readFileSync(file, "utf8").replace("api:\n", "api:\n" + settings);
  fs.writeFileSync(file, network ? yaml.replace("bind: 127.0.0.1", "bind: 0.0.0.0") : yaml);
  if (people) w.writeAccounts(dir, people); else fs.rmSync(path.join(dir, "users.json"));
  const n = { name, port, dir, base: `http://127.0.0.1:${port}` };
  n.start = async () => { n.child = w.startEngine(name, dir); await waitFor(async () => (await http(port, "GET", "/health")).status === 200, "the engine " + name); };
  n.stop = () => new Promise((gone) => { n.child.once("exit", gone); n.child.kill("SIGKILL"); });
  await n.start();
  return n;
}

// A browser of its own. `page.translated(scope, what)` is for the pseudo language, `page.alone()` ends the listening it needs.
async function visitor(browser, pseudo, label, { size, headers } = {}) {
  const ctx = await w.newContext(browser, pseudo);
  if (headers) await ctx.setExtraHTTPHeaders(headers);
  const page = await ctx.newPage();
  if (size) await page.setViewportSize(size);
  watch(page, label);
  const data = pseudo ? await w.collectData(page) : new Set();
  for (const s of ["admin", "operator", "viewer", "OPENTAG_ADMIN_PASSWORD", "opentag-engine user add NAME --role admin --config FOLDER", "node.yaml", "http://localhost", "/ui/", "ada", "vera"]) data.add(s);
  page.known = data;
  page.translated = w.translator(page, data, pseudo);
  page.alone = () => page.unroute("**/api/v1/**");
  return page;
}

// every field that is shown has a name for a screen reader, and one with an error points to its words
async function readable(page, scope, what) {
  const bad = await page.evaluate((s) => [...document.querySelectorAll(`${s} input`)].filter((i) => i.checkVisibility()).filter((i) => {
    const said = (i.getAttribute("aria-describedby") || "").split(" ").map((id) => document.getElementById(id)).filter((e) => e && e.checkVisibility() && e.innerText.trim());
    return (!i.ariaLabel && ![...i.labels].some((l) => l.innerText.trim())) || (i.getAttribute("aria-invalid") === "true" && !said.length);
  }).map((i) => i.name), scope);
  check(bad.length === 0, `a screen reader has a name for every field and the words of each error: ${what} ${bad.join()}`);
}
async function fits(page, scope, what) {
  await visible(page, scope);
  const over = await page.evaluate((s) => Math.max(document.documentElement.scrollWidth, document.querySelector(s).getBoundingClientRect().right) - window.innerWidth, scope);
  check(over <= 1, "nothing is wider than a phone: " + what);
}

// what the browser reports in these steps is expected when it is about `what`
async function expecting(what, steps) {
  const before = problems.length;
  await steps();
  problems.push(...problems.splice(before).filter((p) => !what.test(p)));
}

module.exports = { GONE, NEW_PASSWORD, words, shows, visible, hidden, session, keyboardAt, fill, node, visitor, readable, fits, expecting };
