// Browser test of looking for devices from the web UI (D-755, docs/configuration/discovery.md), against a real engine and a simulated
// drive that answers List Identity on loopback:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/discover.js <opentag-engine binary> <enip_sim binary> [screenshot-dir]
// An admin searches from the menu of a channel, closes the dialog and finds the search again, ends one, adds a device under another
// name; the engine refuses a range, a name and a second search, and the page says so where it helps; a long list keeps what was typed
// and ticked while it fills; somebody else searches, or deletes the channel; the engine goes away and comes back; who is no admin has
// no such entry. Both languages. Every address is loopback.
"use strict";
const w = require("./live_world.js");
const { fs, path, check, shot, waitFor, http, ADMIN, VIEWER, problems } = w;
const { GONE, words, shows, visible, hidden, keyboardAt, visitor, readable, fits, expecting } = require("./accounts_world.js");

const LIST = "#ds-list tbody tr", LINE = "/api/v1/channels/Line%201", STATUS = "#ds-status[role=status]";
const row = (host) => `${LIST}[data-host="${host}"]`;
const nameOf = (host) => `${row(host)} input[type=text]`, tickOf = (host) => `${row(host)} input[type=checkbox]`;

// an engine with two channels, and the drive that is there to be found
async function world(name, simPort) {
  const port = await w.freePort(), tags = [{ name: "Count", address: "COUNTER", dtype: "int32" }];
  const device = (id) => ({ id, driver: "simulator", host: "sim", port: 0, tags });
  const dir = w.nodeConfig(name, port, [device("Line 1/Mixer"), device("Line 2/Press")]);
  const n = { port, dir, simPort, base: `http://127.0.0.1:${port}`, one: `127.0.0.1:${simPort}`, many: `127.0.0.1-60:${simPort}` };
  n.start = async () => { n.child = w.startEngine(name, dir); await waitFor(async () => (await http(port, "GET", "/health")).status === 200, "the engine " + name); };
  n.stop = () => new Promise((gone) => { n.child.once("exit", gone); n.child.kill("SIGKILL"); });
  n.search = async (channel, method = "GET", body) => (await http(port, method, `/api/v1/channels/${channel}/discover`, ADMIN, body)).json;
  n.devices = async () => (await http(port, "GET", LINE + "/devices", ADMIN)).json.devices.map((d) => d.name).sort().join();
  // a change of the project by somebody else
  n.change = async (method, url, body) => {
    const { revision } = (await http(port, "GET", "/api/v1/project", ADMIN)).json;
    const answer = await fetch(n.base + url, { method, headers: { ...w.basic(ADMIN), "Content-Type": "application/json", "If-Match": `"${revision}"` }, body: body && JSON.stringify(body) });
    check(answer.ok, `somebody else changes the project: ${method} ${answer.status}`);
  };
  await n.start();
  return n;
}

// the page of an admin at a channel; `asked` has what the page asks of the search, `started` the searches it starts, `added` the
// devices it sends
async function admin(browser, n, pseudo, label, size) {
  const page = await visitor(browser, pseudo, label, { size });
  page.asked = []; page.started = []; page.added = [];
  page.on("request", (r) => {
    if (r.url().endsWith("/discover")) page.asked.push(r.method());
    if (r.url().endsWith("/discover") && r.method() === "POST") page.started.push(r.postDataJSON());
    if (r.method() === "POST" && r.url().endsWith("/devices")) page.added.push({ body: r.postDataJSON(), over: r.headers()["if-match"] });
  });
  await w.login(page, n.base);
  await open(page, "Line 1");
  return page;
}
// the dialog, from the menu that the right mouse button opens on the channel
async function open(page, channel) {
  await page.goto(page.url().replace(/\/ui\/.*/, "/ui/#/tree/ch/" + encodeURIComponent(channel)));
  await page.locator(".ws-tree .tree-link", { hasText: channel }).first().click({ button: "right" });
  await page.locator("#ws-ctx button", { hasText: words("disc.menu") }).click();
  await visible(page, "#ws-dsdlg");
  await shows(page, "#ws-dsdlg h2", "disc.title", { channel });
}
const close = async (page) => { await page.keyboard.press("Escape"); await hidden(page, "#ws-dsdlg"); };
const search = async (page, range) => { await page.fill("#ds-range", range); await page.keyboard.press("Enter"); };
const said = async (page, selector) => (await page.innerText(selector)).replace(/[⟦⟧]/g, "");
const state = (page, key, vars) => shows(page, STATUS, key, vars);
// The page asks for the pair every 3 s, whatever it shows. After two of those questions a dialog that asks every second has asked.
const aWhile = async (page) => { for (let i = 0; i < 2; i += 1) await page.waitForRequest((r) => r.url().endsWith("/api/v1/redundancy")); };
// whether a person can read all of it: nothing cuts it off or lies over it
const inSight = (page, selector) => page.locator(selector).evaluate((e) => [...e.getClientRects()].every((b) =>
  [b.top + 2, b.bottom - 2].every((y) => e.contains(document.elementFromPoint(b.left + 2, y)))));

async function searchAndAdd(browser, n, pseudo) {
  const page = await admin(browser, n, pseudo, pseudo ? "pseudo" : "en");
  await keyboardAt(page, "#ds-range");
  check((await page.inputValue("#ds-range")) === "", "the dialog opens with the keyboard at the range, and no range is filled in");
  check((await page.locator("[name=ds-driver] option").allInnerTexts()).join() === "ab_logix,enip", "only the drivers that can look for devices are offered");
  check(await page.isDisabled("[name=ds-add]") && await page.isDisabled("[name=ds-cancel]"), "there is nothing to add and nothing to end yet");
  await page.translated("#ws-dsdlg", "the dialog before a search");

  // ---- what cannot be searched is refused at its field
  await page.keyboard.press("Enter");
  await shows(page, "#ds-range-error", "ws.field_required");
  await search(page, "127.0.0.300");
  await waitFor(async () => /127\.0\.0\.300/.test(await page.innerText("#ds-range-error")), "the words of the engine at the range", 15000);
  check((await page.getAttribute("#ds-range", "aria-invalid")) === "true" && !(await page.innerText("#ws-dsdlg")).includes("422"), "a range that is none is refused at its field, in the words of the engine");
  await readable(page, "#ws-dsdlg form", "a range that is refused");
  await shot(page, "a-bad-range");

  // ---- a search of 60 addresses: the drive is found long before it ends
  await search(page, n.many);
  await visible(page, row("127.0.0.1"));
  const asked = await said(page, "#ds-asked");
  check(/^Asked \d+ of 60 addresses\. The two rounds take up to 41 s\.$/.test(asked) && page.started.at(-1).timeout_ms === 2500, "the dialog says how far it is and what it takes at most: " + asked);
  await state(page, "disc.found", { n: 1 });
  check((await page.innerText(row("127.0.0.1"))).includes("PowerFlex 525 (3.11)") && (await page.inputValue(nameOf("127.0.0.1"))) === "PowerFlex_1", "a device is there with what it says it is and a name");
  check(await page.isChecked(tickOf("127.0.0.1")), "a device that the project does not have is ticked");
  await page.translated("#ws-dsdlg", "a search that runs");
  await shot(page, "searching");

  // ---- closing the dialog ends nothing, and it asks no more
  await shows(page, "#ds-notes", "disc.goes_on");
  await close(page);
  const before = page.asked.length;
  await waitFor(async () => (await n.search("Line%201")).asked > 20, "the search to go on without the page", 30000);
  check(page.asked.length === before, "a closed dialog asks the engine nothing, and the search goes on");
  await open(page, "Line 1");
  await visible(page, row("127.0.0.1"));
  check((await page.inputValue("#ds-range")) === n.many && /up to 46 s/.test(await said(page, "#ds-asked")), "opened again, the dialog shows the search that runs");

  // ---- one search at a time
  await close(page);
  await open(page, "Line 2");
  await search(page, n.one);
  await waitFor(async () => /running for channel "Line 1"/.test(await page.innerText("#ds-error")), "the reason why a second search is refused", 15000);
  check((await page.locator(LIST).count()) === 0, "a channel shows its own search only, and says where the other one runs");
  await page.keyboard.press("Escape");
  await open(page, "Line 1");
  await visible(page, row("127.0.0.1"));
  await page.fill(nameOf("127.0.0.1"), "Fan");
  await page.click("[name=ds-cancel]");
  await waitFor(async () => /The search was ended after \d+ of 60 addresses\. Found: 1\./.test(await said(page, STATUS)), "the end of the search", 15000);
  await keyboardAt(page, "[name=ds-cancel]");
  await page.keyboard.press("Enter");
  check((await n.search("Line%201")).state === "cancelled" && (await page.inputValue(nameOf("127.0.0.1"))) === "Fan", "Cancel ends the search, and what was found stays, with the name that was typed");
  await page.translated("#ws-dsdlg", "a search that was ended");

  // ---- a search to its end; a name that is taken stands at its row; the double click adds one device
  await search(page, n.one);
  await state(page, "disc.done", { addresses: 1, n: 1 });
  await shows(page, "#ds-notes", "disc.no_proof");
  check((await page.inputValue(nameOf("127.0.0.1"))) === "PowerFlex_1", "a new search begins with a new list");
  check(page.asked.filter((method) => method === "DELETE").length === 1, "the keyboard stays at Cancel, which does nothing when no search runs");
  await page.fill(nameOf("127.0.0.1"), "Mixer");
  await shows(page, "[name=ds-add]", "disc.add_n", { n: 1 });
  await page.click("[name=ds-add]");
  await waitFor(async () => /Mixer/.test(await page.innerText(row("127.0.0.1") + " .field-error")), "the refusal at the row", 15000);
  await keyboardAt(page, nameOf("127.0.0.1"));
  const why = await page.locator(nameOf("127.0.0.1")).evaluate((e) => document.getElementById(e.getAttribute("aria-describedby")).innerText);
  check((await page.getAttribute(nameOf("127.0.0.1"), "aria-invalid")) === "true" && /Mixer/.test(why), "a name that is taken is refused at its row, and the keyboard is there");
  await shot(page, "a-name-that-is-taken");
  page.added.length = 0;
  await page.fill(nameOf("127.0.0.1"), "Fan");
  await page.dblclick("[name=ds-add]");
  await shows(page, "#ds-added", "disc.added", { n: 1 });
  await shows(page, row("127.0.0.1"), "disc.row_added");
  check(page.added.length === 1 && (await n.devices()) === "Fan,Mixer", "a double click adds the device once");
  const sent = page.added[0].body;
  check(sent.driver === "enip" && sent.host === "127.0.0.1" && sent.port === n.simPort && Array.isArray(sent.tags) && !sent.tags.length, "it gets the driver and the address of the answer, and no tags");
  check(await page.isDisabled(tickOf("127.0.0.1")) && await page.isDisabled("[name=ds-add]"), "what was added cannot be added again");
  await keyboardAt(page, "[name=ds-add]");
  await page.translated("#ws-dsdlg", "a device that was added");
  await shot(page, pseudo ? "pseudo" : "added");
  await close(page);
  await page.locator("button", { hasText: words("shell.reload_now") }).first().waitFor();
  await page.locator(".ws-tree .tree-link", { hasText: "Fan" }).first().waitFor();
  check(true, "the device is in the tree, and the page offers the reload that starts it");

  // ---- another page and back: now the project has it
  await page.goto(n.base + "/ui/#/dashboard");
  await visible(page, "#view-dashboard");
  await open(page, "Line 1");
  await shows(page, row("127.0.0.1"), "disc.row_present", { id: "Line 1/Fan" });
  check(!(await page.isChecked(tickOf("127.0.0.1"))), "a device that the project has is not ticked, and the row says where it is");
  await page.translated("#ws-dsdlg", "a device that is in the project");

  // ---- the range of the last search stands there: whoever holds Enter on the menu entry a little too long starts nothing
  await keyboardAt(page, "#ws-dsdlg");
  const atRest = page.asked.length;
  for (const key of ["Enter", "Delete", "F2"]) await page.keyboard.press(key);
  await aWhile(page);
  check(!(await page.isVisible("#ws-wdlg")) && !(await page.isVisible("#ws-dlg")), "a key does nothing to the channel behind the dialog");
  check((await page.inputValue("#ds-range")) === n.one && page.asked.length === atRest, "the last search is shown with its range, not started again, and not asked for again");
  await page.context().close();
}

// ---- a long list from an engine that says what this test wants

const found = (i, more) => Object.assign({ host: "127.0.1." + i, port: 9, driver: "enip", name: "Drive_" + i, params: {}, hint: null, present: null,
  identity: { vendor: "Example Drives", product_name: "Drive " + i, product_code: 1, device_type: 2, revision: "1.2", serial: i } }, more);
const answer = (more) => Object.assign({ channel: "Line 1", state: "running", driver: "enip", range: "127.0.1.0/24", started_at: "2026-01-02T03:04:05Z", elapsed_ms: 900,
  addresses: 256, asked: 40, limit_reached: false, error: null, devices: [] }, more);

async function aLongList(browser, n) {
  const page = await admin(browser, n, false, "long");
  await close(page);
  let says = answer({ limit_reached: true, devices: [found(1), found(2, { driver: "ab_logix", hint: "slot" }), found(3, { driver: "future_plc" }),
    found(4, { present: "Line 2/Press", identity: { product_name: "   ", vendor: "Example Drives" } }),
    found(5, { identity: { product_name: "<img src=x onerror=alert(1)><b>bold</b>", revision: "1.1" } })] });
  // `says` is the search, null an engine that does not answer; `refuses` is what it says to a start, or to everything
  let refuses = null;
  const json = (route, status, body) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) });
  await page.route("**/channels/*/discover", (route) => {
    const method = route.request().method();
    if (!says) return route.abort("connectionrefused");
    if (refuses && (method === "POST" || refuses.all)) return json(route, refuses.status, { detail: refuses.detail });
    return json(route, 200, method === "DELETE" ? Object.assign({}, says, { state: "cancelled", warning: "not written to the audit log: disk full" }) : says);
  });
  await open(page, "Line 1");
  await visible(page, row("127.0.1.5"));
  await shows(page, row("127.0.1.2"), "disc.row_slot");
  await shows(page, row("127.0.1.3"), "disc.row_missing", { driver: "future_plc" });
  check(await page.isDisabled(tickOf("127.0.1.3")) && !(await page.isChecked(tickOf("127.0.1.3"))), "a device whose driver this build does not have cannot be ticked, and the row says why");
  await shows(page, row("127.0.1.4"), "disc.row_present", { id: "Line 2/Press" });
  check((await page.innerText(row("127.0.1.4"))).includes("Example Drives"), "a device that gives no name is shown with its maker");
  check((await page.innerText(row("127.0.1.5"))).includes("<img src=x onerror=alert(1)><b>bold</b> (1.1)") && !(await page.locator("#ds-list img, #ds-list b").count()), "what a device says is text, never HTML");
  await shot(page, "rows");

  // ---- the list grows under somebody who works in it
  await page.uncheck(tickOf("127.0.1.1"));
  await page.check(tickOf("127.0.1.4"));
  await page.fill(nameOf("127.0.1.2"), "Oven");
  // meanwhile the project gets the device 5
  const first = says.devices.map((d) => d.host === "127.0.1.5" ? Object.assign({}, d, { present: "Line 2/Oven" }) : d);
  const placeOf = async (selector) => Math.round((await page.locator(selector).boundingBox()).y);
  const places = async () => [await placeOf(tickOf("127.0.1.1")), await placeOf("[name=ds-cancel]")].join();
  const placed = await places();
  says = answer({ asked: 200, limit_reached: true, devices: first.concat(Array.from({ length: 100 }, (_, i) => found(i + 6, i ? {} : { params: { micro800: true } }))) });
  await state(page, "disc.found", { n: 105 });
  await shows(page, "#ds-notes", "disc.limit", { n: 256 });
  check((await places()) === placed, "the ticks and Cancel do not move away from the mouse while devices are found: " + placed);
  await shows(page, row("127.0.1.5"), "disc.row_present", { id: "Line 2/Oven" });
  check(!(await page.isChecked(tickOf("127.0.1.5"))), "a device that somebody else has added meanwhile is not ticked any more");
  const box = page.locator("#ws-dsdlg .br-review");
  await box.evaluate((e) => { e.scrollTop = 300; });
  const top = await box.evaluate((e) => e.scrollTop);
  says = answer({ asked: 250, limit_reached: true, state: "done", devices: first.concat(Array.from({ length: 235 }, (_, i) => found(i + 6))) });
  await state(page, "disc.done", { addresses: 250, n: 240 });
  await shows(page, "#ds-notes", "disc.not_asked", { n: 6 });
  check((await box.evaluate((e) => e.scrollTop)) === top && await page.evaluate((s) => document.activeElement.matches(s), nameOf("127.0.1.2")), "the list does not move, and the keyboard stays, while it grows to 240 rows");
  check(!(await page.isChecked(tickOf("127.0.1.1"))) && await page.isChecked(tickOf("127.0.1.4")) && (await page.inputValue(nameOf("127.0.1.2"))) === "Oven", "nor are ticks and names lost");
  await shows(page, "[name=ds-add]", "disc.add_n", { n: 237 });
  await shot(page, "240-rows");

  // ---- the tick in the head is for all that the project does not have; one after the other, until the engine refuses one
  await page.check("[name=ds-all]");
  await shows(page, "[name=ds-add]", "disc.add_n", { n: 238 });
  await page.uncheck("[name=ds-all]");
  await shows(page, "[name=ds-add]", "disc.add_n", { n: 1 });
  await page.uncheck(tickOf("127.0.1.4"));
  for (const i of [1, 2, 6]) await page.check(tickOf("127.0.1." + i));
  await page.fill(nameOf("127.0.1.2"), "Drive_1");
  page.added.length = 0;
  // at 200 %, with the field at the lower edge of what can be seen, and the place for the reason below it
  await page.setViewportSize({ width: 640, height: 400 });
  await page.locator(nameOf("127.0.1.2")).evaluate((field) => {
    const list = field.closest(".br-review"), body = list.closest(".ws-dlg-body");
    list.scrollTop = body.scrollTop = 0;
    body.scrollTop = field.getBoundingClientRect().bottom + 20 - body.getBoundingClientRect().bottom;
  });
  await page.click("[name=ds-add]");
  await visible(page, row("127.0.1.2") + " .field-error");
  await keyboardAt(page, nameOf("127.0.1.2"));
  check(await inSight(page, row("127.0.1.2") + " .field-error"), "the reason of a refusal is scrolled into sight");
  await shot(page, "refused-at-200-percent");
  await page.setViewportSize({ width: 1360, height: 900 });
  check(page.added.length === 2 && page.added[0].over !== page.added[1].over && (await n.devices()) === "Drive_1,Fan,Mixer", "the first refusal stops, and each device is added over the revision that the one before led to");
  await shows(page, "#ds-added", "disc.added", { n: 1 });
  await shows(page, row("127.0.1.1"), "disc.row_added");

  // ---- somebody else changes the project: it is refused once, and then goes on with what is left
  await page.fill(nameOf("127.0.1.2"), "Oven");
  await n.change("POST", LINE + "/devices", { name: "Other", driver: "simulator", host: "sim", port: 0, tags: [] });
  await waitFor(async () => {
    if (await page.isEnabled("[name=ds-add]")) await page.click("[name=ds-add]");
    return (await n.devices()) === "Drive_1,Drive_6,Fan,Mixer,Other,Oven";
  }, "the rest of the devices", 30000);
  await shows(page, "#ds-added", "disc.added", { n: 3 });
  check(new Set(page.added.map((a) => a.over)).size >= 3, "what was added stays added, and the rest follows after somebody else has changed the project");
  const params = page.added.map((a) => JSON.stringify([a.body.name, a.body.params]));
  check(params.includes('["Oven",{}]') && params.includes('["Drive_6",{"micro800":true}]'), "a device gets the parameters that the search found for it");

  // ---- who presses Add and closes the dialog gets what was ticked, until the engine refuses one
  for (const i of [7, 8, 9]) await page.check(tickOf("127.0.1." + i));
  await page.fill(nameOf("127.0.1.9"), "Drive_1");
  let closed;
  const untilClosed = new Promise((done) => { closed = done; });
  await page.route("**/channels/*/devices", async (route) => { await untilClosed; await route.continue(); });
  await page.click("[name=ds-add]");
  await waitFor(() => page.isDisabled(tickOf("127.0.1.8")), "the list to be fixed", 15000);
  check(await page.isDisabled("[name=ds-all]") && (await page.getAttribute(nameOf("127.0.1.8"), "readonly")) !== null, "no tick and no name changes while the devices are added");
  await search(page, "127.0.1.9");
  check(!page.started.length && await page.isDisabled("[name=ds-search]"), "nor does a search begin, which would take the list away");
  await close(page);
  closed();
  await shows(page, ".ws-status", "disc.added", { n: 2 });
  check(/Drive_1\W/.test(await page.innerText(".ws-status")), "a dialog that is closed meanwhile adds what was ticked, and the status bar says how many it were and why it ended");
  check((await n.devices()) === "Drive_1,Drive_6,Drive_7,Drive_8,Fan,Mixer,Other,Oven", "what comes after a refusal is not added");

  // ---- the engine does not answer for a moment
  says = answer({ devices: first });
  await open(page, "Line 1");
  await visible(page, row("127.0.1.5"));
  await page.uncheck("[name=ds-all]");
  await expecting(GONE, async () => {
    says = null;
    await shows(page, "#ds-trouble", "login.no_answer_wait");
    check((await page.locator(LIST).count()) === 5, "when the engine does not answer the dialog says so and keeps its rows");
    says = answer({ asked: 77, devices: first.concat(found(6)) });
    await hidden(page, "#ds-trouble");
  });
  await waitFor(async () => /Asked 77 of 256/.test(await page.innerText("#ds-asked")), "the next answer", 15000);
  check(true, "and it goes on by itself with the next answer");
  await visible(page, row("127.0.1.6"));
  check(!(await page.locator(LIST + " input:checked").count()) && await page.isDisabled("[name=ds-add]"), "who has unticked all of them gets no tick with a device that is found later");
  says = answer({ asked: 256, devices: first });
  await shows(page, "#ds-asked", "disc.asked_all", { addresses: 256, time: "2 min 44 s" });

  // ---- meanwhile somebody else has ended this search and begun another one in the same channel
  says = answer({ range: "127.0.1.9", started_at: "2026-01-02T03:09:00Z", addresses: 1, asked: 1, devices: [found(9)] });
  await visible(page, row("127.0.1.9"));
  check((await page.locator(LIST).count()) === 1 && (await page.inputValue("#ds-range")) === "127.0.1.9", "another search has a list of its own, and the form says what it asks");
  check(await page.isChecked(tickOf("127.0.1.9")), "and its devices are ticked again");

  // ---- the end of a search that cannot be recorded
  await page.click("[name=ds-cancel]");
  await waitFor(async () => (await page.innerText("#ds-error")) === "not written to the audit log: disk full", "the warning of the engine", 15000);
  await state(page, "disc.cancelled", { asked: 1, addresses: 1, n: 1 });
  check(true, "a search that was ended without an entry in the audit log says so");

  // ---- no audit log, no search: 503 in the words of the engine
  says = Object.assign({}, says, { state: "cancelled" });
  refuses = { status: 503, detail: "this node keeps no audit log, so it does not look for devices" };
  await expecting(/status of 503/, async () => {
    await search(page, "127.0.1.0/24");
    await waitFor(async () => (await page.innerText("#ds-error")) === refuses.detail, "the reason of the engine", 15000);
  });
  await state(page, "disc.cancelled", { asked: 1, addresses: 1, n: 1 });
  check((await page.inputValue("#ds-range")) === "127.0.1.0/24", "a node without an audit log says why it does not search, and the range that was typed stays");

  // ---- a search that failed, a role that is gone, a page that is left
  says = Object.assign({}, says, { state: "failed", error: "no question could be sent: no route" });
  await close(page);
  await open(page, "Line 1");
  await shows(page, "#ds-error", "disc.failed", { error: says.error });
  check(true, "a search that failed says why");
  await close(page);
  refuses = { status: 403, detail: "for an admin", all: true };
  await open(page, "Line 1");
  await shows(page, "#ds-trouble", "ws.write_forbidden");
  let asked = page.asked.length;
  await aWhile(page);
  check(page.asked.length === asked, "a dialog that may not read the search does not go on asking");
  await close(page);
  refuses = null; says = answer({ devices: first });
  await open(page, "Line 1");
  await visible(page, row("127.0.1.5"));
  await page.goto(n.base + "/ui/#/dashboard");
  await visible(page, "#view-dashboard");
  asked = page.asked.length;
  await aWhile(page);
  check(page.asked.length === asked, "nor does one whose page was left");
  await page.context().close();
}

// somebody else searches in the same channel; the answer to a start is lost; the channel is deleted under its search
async function whatElseHappens(browser, n) {
  const page = await admin(browser, n, false, "others");
  await waitFor(async () => (await page.innerText(STATUS)) !== "", "the last search", 15000);
  await n.search("Line%201", "POST", { driver: "enip", range: n.many });
  await search(page, n.one);
  await waitFor(async () => /running for channel "Line 1"/.test(await page.innerText("#ds-error")), "the reason why it does not start", 15000);
  await waitFor(async () => /of 60 addresses/.test(await page.innerText("#ds-asked")), "the search of somebody else", 15000);
  check((await page.inputValue("#ds-range")) === n.many && await page.isEnabled("[name=ds-cancel]"), "a search that somebody else has started in this channel is shown, with the reason why there is no other");
  await n.search("Line%201", "DELETE");
  await waitFor(async () => /The search was ended/.test(await page.innerText(STATUS)), "the end of the search", 15000);
  check(!(await page.isVisible("#ds-error")), "the reason goes when that search has ended");

  // ---- the engine starts the search, and its answer does not come
  // It stays until the page has shown the search: taken away in the middle, it can hold up the question that follows.
  const unanswered = async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    await route.fetch();
    return route.abort("connectionreset");
  };
  await page.route("**/channels/*/discover", unanswered);
  await expecting(GONE, async () => {
    await search(page, n.many);
    await waitFor(async () => /Asked \d+ of 60/.test(await page.innerText("#ds-asked")), "the search that runs", 15000);
  });
  check(await page.isEnabled("[name=ds-cancel]") && !(await page.isVisible("#ds-error")), "a search whose start got no answer is found, and can be ended");
  await page.unroute("**/channels/*/discover", unanswered);
  await page.click("[name=ds-cancel]");
  await waitFor(async () => /The search was ended/.test(await page.innerText(STATUS)), "the end of the search", 15000);

  // ---- a channel that is gone
  await close(page);
  await open(page, "Line 2");
  await search(page, n.many);
  await visible(page, row("127.0.0.1"));
  await n.change("DELETE", "/api/v1/channels/Line%202");
  await waitFor(async () => /Line 2/.test(await page.innerText("#ds-trouble")), "that there is no such channel", 15000);
  check((await http(n.port, "POST", LINE + "/discover", ADMIN, { driver: "enip", range: n.one })).status === 409, "the search of a channel that was deleted goes on, and no other can start");
  await page.click("[name=ds-cancel]");
  await waitFor(async () => /The search was ended after \d+ of 60/.test(await page.innerText(STATUS)), "the end of the search", 15000);
  check(!(await page.isVisible("#ds-trouble")), "and the dialog can end it");
  await page.context().close();
}

// the search dies with the engine; whoever is signed in again hears that
async function theEngineStartsAgain(browser, n) {
  const page = await admin(browser, n, false, "again");
  await search(page, n.many);
  // the drive is in the list of the search before this one too, so first the new search has to be there
  await waitFor(async () => /of 60 addresses/.test(await said(page, "#ds-asked")), "the search to run", 15000);
  await visible(page, row("127.0.0.1"));
  await expecting(GONE, async () => { await n.stop(); await n.start(); await visible(page, "#again"); });
  const asked = page.asked.length;
  await page.fill("#again input[name=password]", w.PASSWORD);
  await page.keyboard.press("Enter");
  await hidden(page, "#again");
  await state(page, "disc.lost");
  check((await page.locator(LIST).count()) === 1, "an engine that was started again knows the search no longer: the dialog says so and keeps what was found");
  check(page.asked.length <= asked + 2, `the dialog waited for the password with its next question: ${page.asked.length - asked} since the engine is back`);
  await page.context().close();
}

async function looks(browser, n) {
  const page = await admin(browser, n, false, "phone", { width: 360, height: 780 });
  await search(page, n.one);
  await visible(page, row("127.0.0.1"));
  await fits(page, "#ws-dsdlg", "looking for devices");
  check(await page.locator("#ws-dsdlg .ws-dlg-body").evaluate((e) => e.scrollWidth <= e.clientWidth), "nor does anything stick out of the dialog");
  await shot(page, "phone");
  await page.setViewportSize({ width: 1360, height: 900 });
  await page.evaluate(() => document.documentElement.setAttribute("data-theme", "dark"));
  await state(page, "disc.done", { addresses: 1, n: 1 });
  await shot(page, "dark");
  await page.context().close();
}

async function whoMayNot(browser, n) {
  const page = await visitor(browser, false, "viewer");
  const menu = async () => {
    await page.goto(n.base + "/ui/#/tree/ch/Line%201");
    await page.locator(".ws-tree .tree-link", { hasText: "Line 1" }).first().click({ button: "right" });
    await page.locator("#ws-ctx button", { hasText: words("ws.new_device") }).waitFor();
  };
  await w.login(page, n.base, VIEWER);
  await menu();
  check(!(await page.locator("#ws-ctx button", { hasText: words("disc.menu") }).count()), "a viewer has no such entry in the menu of a channel");
  await page.keyboard.press("Escape");
  await page.locator(".ws-menubar button[role=menuitem]", { hasText: /^\s*Edit\s*$/ }).first().click();
  await page.locator(".ws-dropdown button", { hasText: words("ws.new_device") }).waitFor();
  check(!(await page.locator(".ws-dropdown button", { hasText: words("disc.menu") }).count()), "nor in the Edit menu");

  // ---- an admin whose engine cannot save the project, and does not answer the first question for its drivers
  let drivers = 0;
  await page.route("**/api/v1/drivers", (route) => (drivers += 1) > 1 ? route.continue() : route.fulfill({ status: 503, contentType: "application/json", body: '{"detail": "busy"}' }));
  await page.evaluate(() => sessionStorage.clear());
  await page.route("**/api/v1/whoami", async (route) => {
    const answer = await route.fetch();
    await route.fulfill({ response: answer, json: Object.assign(await answer.json(), { config_writable: false, config_writable_reason: "no space left" }) });
  });
  await page.reload();
  await expecting(/status of 503/, async () => {
    await w.signIn(page, ADMIN);
    await waitFor(() => drivers > 1, "the page to ask for the drivers again", 30000);
  });
  await page.waitForSelector("#view-dashboard, #view-tree", { state: "attached" });
  await menu();
  const entry = page.locator("#ws-ctx button", { hasText: words("disc.menu") });
  await entry.waitFor();
  check(await entry.isDisabled() && (await entry.getAttribute("title")).includes("no space left"), "where the project cannot be saved the entry is off and says why");
  await page.context().close();
}

async function main() {
  w.makeTmp();
  const sim = w.spawnLogged(w.simBin, [], {}, "enip");
  const simPort = parseInt((await waitFor(() => /listening on 127\.0\.0\.1:(\d+)/.exec(sim.out), "the drive"))[1], 10);
  const n = await world("main", simPort), second = await world("pseudo", simPort);
  const browser = await w.launch();
  try {
    w.setShooting(true);
    await searchAndAdd(browser, n, false);
    await aLongList(browser, n);
    await whatElseHappens(browser, n);
    await theEngineStartsAgain(browser, n);
    await looks(browser, n);
    await whoMayNot(browser, n);
    await searchAndAdd(browser, second, true);
  } catch (e) {
    await w.keepFailure();
    throw e;
  } finally {
    await browser.close();
  }
  check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
}
main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
