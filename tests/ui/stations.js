"use strict";
// Access by station in a browser (RFC 0005 section 13): an admin ticks Read, Write and Edit for each station on the page Users, and
// what somebody with such an account is shown: their stations, the menus of what they may do at each, and no page about the node.
//
//   node tests/ui/stations.js <opentag-engine> [screenshot-dir]
process.argv.splice(3, 0, "-"); // live_world.js takes a simulator there, and this test has none
const w = require("./live_world.js");
const { words, shows, visible, hidden, fill, node, visitor, readable, fits } = require("./accounts_world.js");
const { check, shot, waitFor, http, problems, ADMIN, PASSWORD, person } = w;

const NORTH = "North", HIDDEN = "Harbour";

// an edit of the project, with the revision of now
async function edit(n, who, method, path, body) {
  const rev = (await http(n.port, "GET", "/api/v1/project/status", who)).json.revision;
  const r = await fetch(n.base + path, { method, headers: { "Content-Type": "application/json", "If-Match": rev, ...w.basic(who) }, body: JSON.stringify(body) });
  return { status: r.status, text: await r.text() };
}

// two more stations beside the one of the node, each with a device
async function stations(n) {
  const ask = async (method, path, body) => {
    const r = await edit(n, ADMIN, method, path, body);
    if (r.status >= 300) throw new Error(`${method} ${path}: ${r.status} ${r.text}`);
  };
  for (const name of [NORTH, HIDDEN]) {
    await ask("POST", "/api/v1/channels", { name });
    await ask("POST", `/api/v1/channels/${name}/devices`, { name: "PLC", driver: "simulator", host: "sim", port: 0, tags: [{ name: "Level", address: "COUNTER", dtype: "int32" }] });
  }
  await http(n.port, "POST", "/api/v1/reload", ADMIN);
}

async function gives(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "stations");
  for (const s of [NORTH, HIDDEN, "Sim", "sam", "stations"]) page.known.add(s);
  const box = (station, right) => page.locator(`#users-stations tr[data-station="${station}"] input[name=${right}]`);
  const submit = () => page.click("#users-dlg button[type=submit]");
  const account = async (name) => (await http(n.port, "GET", "/api/v1/users", ADMIN)).json.users.find((u) => u.name === name);
  await page.goto(n.base + "/ui/#/users");
  await w.signIn(page, ADMIN);
  await page.click("#users-add");
  await visible(page, "#users-stations tr[data-station=North]");
  check(await page.isChecked("#users-dlg input[value=stations]") && await box("*", "read").isChecked(), "a new user has access by station, and reads all of them until somebody says otherwise");
  check(await box(NORTH, "read").isChecked() && await box(NORTH, "read").isDisabled(), "what holds for all stations holds for each");
  await box("*", "read").uncheck();
  await fill(page, "#users-dlg", { "new-name": "sam", "new-password": PASSWORD, "new-password-again": PASSWORD });
  await submit();
  await shows(page, "#users-stations-error", "users.pick_station");
  check((await account("sam")) === undefined, "nobody is added without access to anything");
  await box(NORTH, "edit").check();
  check(await box(NORTH, "read").isChecked() && await box(NORTH, "read").isDisabled(), "whoever edits a station reads it");
  await box("Sim", "read").check();
  await page.uncheck("#users-dlg input[name=has-to-choose]");
  await readable(page, "#users-dlg", "access by station");
  await page.translated("#users-dlg", "access by station");
  await shot(page, "stations-add");
  await submit();
  await visible(page, "tr[data-user=sam]");
  check(JSON.stringify((await account("sam")).stations) === JSON.stringify({ North: ["read", "edit"], Sim: ["read"] }), "the account has what was ticked");
  const row = (await page.locator("tr[data-user=sam]").innerText()).replace(/[⟦⟧]/g, "");
  check(row.includes(NORTH) && row.includes("Sim") && !row.includes(HIDDEN), "the table says where somebody has access");
  check(!row.includes(words("users.none_found")) && !(await page.innerText("#view-users")).replace(/[⟦⟧]/g, "").includes(words("users.none_found")), "no word about a filter that finds nothing");
  await page.translated("#view-users", "the page Users with access by station");
  await shot(page, "stations-users");
  await page.setViewportSize({ width: 390, height: 844 });
  await page.locator("tr[data-user=sam]").getByRole("button", { name: words("users.title_role", { name: "sam" }) }).click();
  await visible(page, "#users-stations");
  check(await box(NORTH, "edit").isChecked() && !(await box(HIDDEN, "read").isChecked()), "the dialog shows what the account has");
  await fits(page, "#users-dlg", "access by station");
  await shot(page, "stations-phone");
  await page.context().close();
}

async function sees(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "sam");
  for (const s of [NORTH, "Sim", "sam", "stations", "PLC", "Level"]) page.known.add(s);
  await page.goto(n.base + "/ui/#/tree");
  await w.signIn(page, person("sam"));
  await visible(page, ".nav a[href='#/tree']");
  await waitFor(async () => (await page.innerText("main")).includes(NORTH), "the tree with the station", 15000);
  check(!(await page.innerText("main")).includes(HIDDEN), "a station without access is not in the tree");
  for (const there of ["dashboard", "quick", "alarms", "trends", "config"]) check(await page.isVisible(`.nav a[href='#/${there}']`), there + " is in the menu");
  for (const gone of ["streams", "logger", "opcua", "north", "import", "audit", "users", "roles", "settings", "history"]) check(!(await page.isVisible(`.nav a[href='#/${gone}']`)), gone + " is about the node, and not in the menu");
  const tree = (await page.innerText("#tree-list")).replace(/[⟦⟧]/g, "");
  check(["logger.nav", "opcua.nav", "north.nav", "ws.advanced", "ws.aliases"].every((k) => !tree.includes(words(k))) && tree.includes(words("trends.nav")), "nor are these in the tree");
  await shot(page, "stations-tree");
  await page.click("#who-button");
  check((await page.innerText("#who-role")).includes(NORTH), "the menu at the name says which stations");
  await page.keyboard.press("Escape");

  // ---- the forms open where they may be used
  await page.goto(n.base + "/ui/#/edit/North/PLC");
  await visible(page, "#tag-create");
  await page.goto(n.base + "/ui/#/edit/Sim/S1");
  await waitFor(async () => (await page.innerText("main")).includes("Count"), "the device of the other station", 15000);
  check(!(await page.isVisible("#tag-create")), "a station that is only read has no form for a tag");
  await page.goto(n.base + "/ui/#/channel/North");
  await waitFor(async () => (await page.innerText("main")).includes("PLC"), "the channel", 15000);
  check(!(await page.locator("main button.danger:visible").count()), "nobody deletes the station that they edit");
  await page.goto(n.base + "/ui/#/config");
  await waitFor(async () => (await page.innerText("main")).includes(NORTH), "the configuration", 15000);
  check(!(await page.isVisible("#channel-create")) && !(await page.innerText("main")).includes(HIDDEN), "nor makes another one");
  for (const view of ["dashboard", "quick/North/PLC", "device/Sim/S1", "alarms", "trends", "writes", "tree/ch/North", "tree/dev/North/PLC", "tree/tag/North/PLC/Level"]) {
    await page.goto(n.base + "/ui/#/" + view);
    await visible(page, "main section");
    await page.waitForLoadState("networkidle").catch(() => {});
    check(!(await page.innerText("main")).includes(HIDDEN), "nothing of another station on " + view);
  }
  await shot(page, "stations-tag");

  // ---- a change is made there, and put into force
  const tag = { name: "Flow", address: "COUNTER", dtype: "int32" };
  const made = await edit(n, person("sam"), "POST", "/api/v1/devices/North/PLC/tags", tag);
  check(made.status === 201, "sam adds a tag: " + made.text);
  await page.reload();
  await visible(page, "#pending button");
  await page.click("#pending button");
  await hidden(page, "#pending");
  await waitFor(async () => !!((await http(n.port, "GET", "/api/v1/devices/North/PLC/values", person("sam"))).json || {}).Flow, "the new tag is polled", 15000);
  check(true, "whoever edits a station puts the change into force");
  await page.context().close();
}

async function main() {
  w.makeTmp();
  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      console.log(pseudo ? "---- in the pseudo language" : "---- in English");
      const n = await node("stations" + pseudo, { people: { ada: "admin", vera: "viewer" } });
      await stations(n);
      await gives(browser, pseudo, n);
      await sees(browser, pseudo, n);
    }
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } catch (e) {
    await w.keepFailure();
    throw e;
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
