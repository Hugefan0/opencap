// Browser test of "Stop all writes" (Tools, Writes…) on nodes that can and cannot keep the stop, against real engines:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/stop_writes.js <opentag-engine binary> [screenshot-dir]
// An engine that cannot create `writes.disabled` in its configuration folder (a container with the folder mounted read-only) stops the
// writes until it is restarted, and the person who stopped them has to know that. In English and in the pseudo language. Fails on any
// assertion, console error or Content-Security-Policy violation. Everybody is invented.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, path, check, shot, http, person, problems } = w;
const { shows, node, visitor } = require("./accounts_world.js");

const OTTO = person("otto");

async function stop(browser, pseudo, n, keeps) {
  const page = await visitor(browser, pseudo, n.name);
  await page.goto(n.base + "/ui/#/tree");
  await w.signIn(page, OTTO);
  await page.locator(".ws-menubar button[role=menuitem]", { hasText: "Tools" }).click();
  await page.locator(".ws-dropdown button[role=menuitem]", { hasText: "Requests and stop" }).click();
  await page.click("#ws-wp-stop");
  await page.click("#ws-wp-stop-confirm");
  await shows(page, "#ws-wp-note", "writes.stop_done", { n: 0 });
  await shows(page, "#ws-wp-status", "writes.stopped_long");
  if (keeps) check(!await page.isVisible("#ws-wp-warn"), "nothing to say about a stop that stays");
  else await shows(page, "#ws-wp-warn", "writes.stop_until_restart");
  await page.translated("#ws-wpdlg", "the window with the writes, stopped");
  await shot(page, "stop-" + (keeps ? "stays" : "until-restart"));
  await page.context().close();
}

async function main() {
  w.makeTmp();
  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      for (const keeps of [true, false]) {
        const n = await node(`${keeps ? "keeps" : "forgets"}${pseudo}`, { people: { otto: "operator" }, more: "writes: {enabled: true, interfaces: [rest]}\n" });
        // a file cannot be created at the end of a link into a folder that is not there
        if (!keeps) fs.symlinkSync(path.join(n.dir, "gone", "writes.disabled"), path.join(n.dir, "writes.disabled"));
        await stop(browser, pseudo, n, keeps);
        await n.stop();
        await n.start();
        const stopped = (await http(n.port, "GET", "/api/v1/writes/status", OTTO)).json.kill_switch;
        check(stopped === keeps, `after a restart the writes are ${keeps ? "still stopped" : "on again"}`);
        await n.stop();
      }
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
