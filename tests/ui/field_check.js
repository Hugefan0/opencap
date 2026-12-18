// Browser test of the field check dialog of a device (docs/commissioning/field-check.md), against a real engine with simulator
// devices only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/field_check.js <opencap-engine binary> [screenshot-dir]
// The tags pane of a device has a "Field check" button. The dialog asks for the read cycles and the expected values, refuses a cycle
// count outside 1 to 100 before any request, runs the check through POST /devices/{id}/field-check and shows one row per step with
// its verdict, the result, and downloads of the report as Markdown and JSON. Matching expected values give "pass"; a value that does
// not match fails the check, in the page as in the report. A second pass in the pseudo language checks that every string of the
// dialog comes from the table. Fails on any assertion, console error or Content-Security-Policy violation. No PLC, no broker.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, problems } = w;
const engine = path.resolve(process.argv[2]);

function project() {
  const dev = (n) => ({ id: `Sim/${n}`, channel: "Sim", name: n, driver: "simulator", host: "sim", port: 0, scan_ms: 200, min_scan_ms: 200,
    publish: { sub_device_id: "S_" + n }, tags: [{ name: "K", address: "CONST(5)", dtype: "float32" }] });
  return { version: 2, revision: 1, name: "field-check-ui", title: "Field check UI", channels: [{ name: "Sim", devices: [dev("S1")] }] };
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opencap-ui-fieldcheck-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await w.freePort();
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-fieldcheck\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-fieldcheck}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n  tokens:\n    - {name: ada, role: admin, token_env: UI_ADMIN}\n    - {name: vera, role: viewer, token_env: UI_VIEWER}\n`);
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir, env: Object.assign({}, process.env, { UI_ADMIN: ADMIN, UI_VIEWER: w.VIEWER }) }, "engine");
  const base = `http://127.0.0.1:${port}`;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");

  // the route on its own: a viewer is refused, an admin gets a report
  check((await http(port, "POST", "/api/v1/devices/Sim%2FS1/field-check", w.VIEWER, {})).status === 403, "a viewer may not run a field check");
  check((await http(port, "POST", "/api/v1/devices/Sim%2FNOPE/field-check", ADMIN, {})).status === 404, "an unknown device is a 404");
  check((await http(port, "POST", "/api/v1/devices/Sim%2FS1/field-check", ADMIN, { cycles: 101 })).status === 422, "101 cycles are refused");

  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const data = pseudo ? await w.collectData(page) : new Set();
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);
      await page.goto(base + "/ui/#/tree");
      await page.waitForSelector("#view-tree .ws-pane-title");
      await page.goto(base + "/ui/#/tree/dev/Sim/S1");
      await page.waitForSelector("#ws-tags tbody tr");

      // ---- open the dialog from the tags pane
      await page.click("button[name=field-check]");
      await page.waitForSelector("#ws-fcdlg", { state: "visible" });
      check(!(await page.locator("button[name=fc-run]").isDisabled()), "the dialog opens ready to run with ten cycles");
      check((await page.inputValue("input[name=fc-cycles]")) === "10", "the default is ten read cycles");
      check(!(await page.locator("#fc-result").isVisible()), "no result is shown before a run");
      await translated("#ws-fcdlg", "field-check-open");
      if (!pseudo) await shot(page, "field-check-open");

      // ---- the page's own refusal of the cycle count: the run button is off
      for (const bad of ["0", "101", "ten", ""]) {
        await page.fill("input[name=fc-cycles]", bad);
        check(await page.locator("button[name=fc-run]").isDisabled(), `a cycle count of ${JSON.stringify(bad)} cannot be run`);
      }

      // ---- a run with matching expected values passes, step by step
      await page.fill("input[name=fc-cycles]", "3");
      await page.fill("textarea[name=fc-expect]", "tag,expected\nK,5\n");
      await page.click("button[name=fc-run]");
      await page.waitForSelector("#fc-result", { state: "visible", timeout: 60000 });
      const rows = page.locator("#fc-steps tbody tr");
      check((await rows.count()) === 7, "one row per step: " + (await rows.count()));
      const text = await page.locator("#fc-result").innerText();
      if (!pseudo) {
        check(/Result: pass/.test(text), "the result is pass: " + text.slice(0, 200));
        const verdict = async (n) => (await rows.nth(n).locator("td").nth(1).innerText()).trim();
        check((await verdict(0)) === "pass" && (await verdict(1)) === "pass", "configuration and connect pass");
        check((await verdict(3)) === "pass", "the read cycles pass");
        check((await verdict(4)) === "pass", "the expected value 5 matches what the simulator reads");
        await shot(page, "field-check-pass");
      }
      check(await page.locator("button[name=fc-run]").isEnabled(), "it can run again");
      await translated("#ws-fcdlg", "field-check-pass");

      // ---- the report downloads as Markdown and as JSON
      const [md] = await Promise.all([page.waitForEvent("download"), page.click("button[name=fc-download-md]")]);
      check(md.suggestedFilename() === "Sim_S1-field-check.md", "the Markdown file is named for the device: " + md.suggestedFilename());
      const mdText = fs.readFileSync(await md.path(), "utf8");
      check(mdText.includes("opencap field check") || mdText.toLowerCase().includes("field check"), "the Markdown is the report");
      const [js] = await Promise.all([page.waitForEvent("download"), page.click("button[name=fc-download-json]")]);
      const report = JSON.parse(fs.readFileSync(await js.path(), "utf8"));
      check(report.report === "opencap-field-check" && report.result === "pass" && report.steps.length === 7, "the JSON is the report: " + report.result);

      // ---- an expected value that is wrong fails the check, and the page says so
      await page.fill("textarea[name=fc-expect]", "K,99\n");
      await page.click("button[name=fc-run]");
      await waitFor(async () => /FAIL|Result: /.test(await page.locator("#fc-result").innerText()) && (await page.locator("#fc-steps tbody tr").nth(4).locator("td").nth(1).innerText()).trim() !== "pass",
        "the expected-value row to fail", 60000);
      if (!pseudo) {
        check(/Result: FAIL/.test(await page.locator("#fc-result").innerText()), "the result is FAIL when an expected value does not match");
        await shot(page, "field-check-fail");
      }

      // ---- an expected-values text that does not parse is the server's refusal, shown in the dialog
      await page.fill("textarea[name=fc-expect]", "K,1,2,3\n");
      await page.click("button[name=fc-run]");
      await page.waitForSelector("#ws-fcdlg p.error:not([style*='display: none'])", { timeout: 30000 });
      if (!pseudo) check(/line 1/.test(await page.locator("#ws-fcdlg p.error").first().innerText()), "the error names the line of the expected values");

      // ---- Escape closes it
      await page.keyboard.press("Escape");
      await page.waitForSelector("#ws-fcdlg", { state: "hidden" });
      await ctx.close();
    }
  } finally {
    await browser.close();
  }
  if (problems.length) throw new Error("page problems:\n" + problems.join("\n"));
}
main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
