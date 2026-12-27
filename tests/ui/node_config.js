"use strict";
// The pages Settings and History in a browser (ADR-0024), and the switch of PLC writes for whoever has the permission. A real engine on
// free ports of this computer, whose only device is a simulator that is made in the test.
//
//   node tests/ui/node_config.js <opentag-engine> [screenshot-dir]
const { execFileSync } = require("child_process");
process.argv.splice(3, 0, "-"); // live_world.js takes a simulator there, and this test has none
const w = require("./live_world.js");
const { words, shows, visible, hidden, fill, node, visitor, fits } = require("./accounts_world.js");
const { check, path, shot, waitFor, http, problems, ADMIN, PASSWORD, person } = w;

const engine = path.resolve(process.argv[2]);
const cli = (n, ...args) => execFileSync(engine, [...args, "--config", n.dir], { input: PASSWORD + "\n", encoding: "utf8" });

async function settings(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "settings");
  const get = async (name) => (await http(n.port, "GET", "/api/v1/node/settings", ADMIN)).json.settings.find((s) => s.path === name).value;
  const row = (name) => page.locator(`.set-row[data-setting="${name}"]`);
  const open = (block) => page.click(`.set-block[data-block=${block}] summary`);
  const saved = async () => { await page.click("#settings-save"); await hidden(page, "#settings-save"); };
  await page.goto(n.base + "/ui/#/tree");
  await w.signIn(page, ADMIN);
  await page.click(".nav a[href='#/settings']");
  await visible(page, ".set-block[data-block=node]");
  check(!(await page.isVisible("#settings-save")), "there is nothing to save yet");
  await open("node");
  await row("log_level").locator("input").fill("DEBUG");
  await open("payload");
  await row("payload.float_decimals").locator("input").fill("4");
  await shot(page, "settings");
  await saved();
  check((await get("log_level")) === "DEBUG" && (await get("payload.float_decimals")) === 4, "two settings are changed together");
  await page.fill("#view-settings input[name=filter]", "users_file");
  check(await row("api.users_file").locator("input").isDisabled(), "where the accounts are is locked");
  check((await row("api.users_file").innerText()).replace(/[⟦⟧]/g, "").includes(words("settings.locked_accounts")), "and says why");
  await page.fill("#view-settings input[name=filter]", "float_decimals");
  await row("payload.float_decimals").locator("input").fill("many");
  await page.click("#settings-save");
  await visible(page, "#settings-error");
  check((await get("payload.float_decimals")) === 4, "what is no number is refused, and what was typed stays");
  await page.click("#settings-discard");
  await page.fill("#view-settings input[name=filter]", "");
  await page.click("#set-text");
  const text = await page.inputValue("#set-yaml");
  check(text.includes("log_level: DEBUG"), "the text has them too");
  await page.fill("#set-yaml", "# a word about this node\n" + text.replace("log_level: DEBUG", "log_level: INFO"));
  await saved();
  await waitFor(async () => (await page.inputValue("#set-yaml")).startsWith("# a word"), "the new text", 15000);
  check((await get("log_level")) === "INFO", "and is changed as a text");
  await shot(page, "settings-text");
  await page.context().close();
}

async function history(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "history");
  const rows = async () => (await http(n.port, "GET", "/api/v1/config/versions", ADMIN)).json.versions;
  await page.goto(n.base + "/ui/#/history");
  await w.signIn(page, ADMIN);
  await visible(page, "#history-table tbody tr");
  const before = await rows();
  check(before[0].who === "ada" && before[before.length - 1].action === "config.move_in", "the first version is what came from the files");
  await shot(page, "history");
  await page.click(`tr[data-version="${before[1].id}"] button`);
  await visible(page, ".history-changes li");
  check((await page.innerText(".history-changes")).includes("log_level"), "it says what a version changed");
  await page.click("#history-back");
  await visible(page, "#history-restore");
  await shot(page, "history-back");
  await page.click("#history-restore");
  await hidden(page, "#history-dlg");
  await waitFor(async () => (await rows()).length === before.length + 1, "the new version", 15000);
  const now = (await http(n.port, "GET", "/api/v1/node/settings", ADMIN)).json.text;
  check(now.includes("log_level: DEBUG") && !now.includes("a word about"), "the settings are those of then");
  await page.context().close();
}

async function writeSwitch(browser, pseudo, n) {
  const ada = await visitor(browser, pseudo, "an admin");
  await ada.goto(n.base + "/ui/#/writes");
  await w.signIn(ada, ADMIN);
  await shows(ada, "#wr-notice", "writes.off_how");
  await visible(ada, "#wr-switch");
  await ada.goto(n.base + "/ui/#/settings");
  await visible(ada, ".set-block[data-block=writes]");
  await ada.fill("#view-settings input[name=filter]", "writes.enabled");
  const locked = ada.locator('.set-row[data-setting="writes.enabled"]');
  check((await locked.innerText()).replace(/[⟦⟧]/g, "").includes(words("writes.locked_password")), "an admin turns writes on on the page Writes, and not among the settings");
  await ada.context().close();
  cli(n, "role", "add", "chief", "--may", "writes.switch,writes.grant,node.operate,plc.write");
  cli(n, "user", "add", "zoe", "--role", "chief", "--password-stdin", "--keep-password");
  // asked as the admin: signing in as zoe too early counts as wrong passwords, and then the right one has to wait
  await waitFor(async () => JSON.stringify((await http(n.port, "GET", "/api/v1/users", ADMIN)).json).includes('"zoe"'), "the engine to see zoe", 15000);
  const zoe = await visitor(browser, pseudo, "a chief");
  await zoe.goto(n.base + "/ui/#/writes");
  await w.signIn(zoe, person("zoe"));
  await visible(zoe, "#wr-switch");
  await fill(zoe, "#wr-switch", { "switch-password": "not the password" });
  await zoe.click("#wr-switch button");
  await shows(zoe, "#wr-switch .error", "writes.switch_wrong");
  await fill(zoe, "#wr-switch", { "switch-password": PASSWORD });
  await shot(zoe, "writes-switch");
  await zoe.click("#wr-switch button");
  await hidden(zoe, "#wr-switch");
  const status = async () => (await http(n.port, "GET", "/api/v1/writes/status", ADMIN)).json;
  check((await status()).enabled === true, "writes are on, with the password once more");
  await http(n.port, "POST", "/api/v1/writes/off", person("zoe"), {});
  await visible(zoe, "#wr-switch");
  await fill(zoe, "#wr-switch", { "switch-password": PASSWORD });
  await zoe.click("#wr-switch button");
  await hidden(zoe, "#wr-switch");
  check((await status()).kill_switch === false, "and the kill switch is taken away the same way");
  await zoe.context().close();
}

async function phone(browser, n) {
  const page = await visitor(browser, false, "phone", { size: { width: 390, height: 844 } });
  await page.goto(n.base + "/ui/#/settings");
  await w.signIn(page, ADMIN);
  await visible(page, ".set-block[data-block=node]");
  await page.click(".set-block[data-block=mqtt] summary");
  await fits(page, "#view-settings", "the page Settings");
  await page.goto(n.base + "/ui/#/history");
  await visible(page, "#history-table");
  await fits(page, "#view-history", "the page History");
  await page.context().close();
}

async function main() {
  w.makeTmp();
  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      console.log(pseudo ? "---- in the pseudo language" : "---- in English");
      const n = await node("config" + pseudo, { people: { ada: "admin", vera: "viewer" } });
      await settings(browser, pseudo, n);
      await history(browser, pseudo, n);
      await writeSwitch(browser, pseudo, n);
      if (!pseudo) await phone(browser, n);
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
