// Browser test of the pair banner (RFC 0003 phase R4), against two real engines that form a pair with a witness process:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/redundancy.js <opencap-engine binary> [screenshot-dir]
// The banner says which node is active and which stands by, names the other node's state, and offers an admin the
// switchover on the active node only; clicking it hands the duty over. Fails on any assertion, console error or
// Content-Security-Policy violation. No PLC: simulator devices.
"use strict";
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const engine = path.resolve(process.argv[2]);
const SECRET = "ui-pair-secret";

function project() {
  return { version: 2, revision: 1, name: "pair-ui", title: "Pair UI",
    channels: [{ name: "Plant A", devices: [{ id: "Plant A/PLC1", channel: "Plant A", name: "PLC1", driver: "simulator", host: "sim", port: 0,
      scan_ms: 200, min_scan_ms: 200, publish: { sub_device_id: "SIM_PLC1" },
      tags: [{ name: "LEVEL", address: "SINE(20000, 50, 40)", dtype: "float32" }] }] }] };
}

async function node(name, primary, apiPort, mine, theirs, witness) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `opencap-ui-pair-${name}-`));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-pair-${name}\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-pair-${name}}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${apiPort}\n  audit_log: ${dir}/audit.jsonl\n  tokens:\n    - {name: ada, role: admin, token_env: UI_ADMIN}\n    - {name: vera, role: viewer, token_env: UI_VIEWER}\n` +
    `redundancy:\n  enabled: true\n  pair: plant-a\n  priority: ${primary ? "primary" : "secondary"}\n  peer: 127.0.0.1:${theirs}\n  listen: 127.0.0.1:${mine}\n  secret_env: PAIR_SECRET\n  heartbeat_ms: 200\n  takeover_ms: 1000\n  witness: {kind: host, host: '127.0.0.1:${witness}'}\n`);
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir,
    env: Object.assign({}, process.env, { UI_ADMIN: ADMIN, UI_VIEWER: VIEWER, PAIR_SECRET: SECRET }) }, "engine-" + name);
  return dir;
}

async function main() {
  const [apiA, apiB, ra, rb, rw] = [await w.freePort(), await w.freePort(), await w.freePort(), await w.freePort(), await w.freePort()];
  const wdir = fs.mkdtempSync(path.join(os.tmpdir(), "opencap-ui-pair-witness-"));
  w.spawnLogged(engine, ["witness", "--pair", "plant-a", "--listen", `127.0.0.1:${rw}`, "--state-dir", wdir], { env: Object.assign({}, process.env, { OPENCAP_PAIR_SECRET: SECRET }) }, "witness");
  await new Promise((r) => setTimeout(r, 500));
  await node("a", true, apiA, ra, rb, rw);
  await node("b", false, apiB, rb, ra, rw);
  const role = async (port) => ((await http(port, "GET", "/health")).json || {}).role;
  await waitFor(async () => (await role(apiA)) === "active" && (await role(apiB)) === "standby", "a active and b standby", 60000);
  const baseA = `http://127.0.0.1:${apiA}`, baseB = `http://127.0.0.1:${apiB}`;

  const browser = await w.launch();
  try {
    const ctx = await w.newContext(browser, false);
    const page = await ctx.newPage();
    watch(page, "en");
    page.on("dialog", (d) => d.accept());

    // ---- the active node: its banner, and the switchover button for an admin
    await w.login(page, baseA);
    await page.waitForSelector("#pair-banner", { state: "visible", timeout: 15000 });
    await waitFor(async () => (await page.locator("#pair-text").innerText()).includes("up, standby"), "the banner to know its peer", 15000);
    let text = await page.locator("#pair-text").innerText();
    check(text.includes("active node of its pair"), "the active node says it is the active one: " + text);
    check(await page.locator("#pair-switch").isVisible(), "an admin is offered the switchover on the active node");
    await shot(page, "pair-active");

    // ---- the standby: its banner says to change things on the active node, and offers no switchover
    const page2 = await ctx.newPage();
    watch(page2, "en");
    await w.login(page2, baseB);
    await page2.waitForSelector("#pair-banner", { state: "visible", timeout: 15000 });
    await waitFor(async () => (await page2.locator("#pair-text").innerText()).includes("standby of its pair"), "the standby's banner", 15000);
    text = await page2.locator("#pair-text").innerText();
    check(text.includes("make changes there") && text.includes("up, active"), "the standby says where to make changes and that its peer is active: " + text);
    check(!(await page2.locator("#pair-switch").isVisible()), "the standby offers no switchover");
    await shot(page2, "pair-standby");

    // ---- the switchover from the active node's page: the duty moves, and both banners follow
    await page.click("#pair-switch");
    await waitFor(async () => (await role(apiB)) === "active" && (await role(apiA)) === "standby", "the duty to move to b", 30000);
    await waitFor(async () => (await page.locator("#pair-text").innerText()).includes("standby of its pair"), "a's banner to follow", 15000);
    await waitFor(async () => (await page2.locator("#pair-text").innerText()).includes("active node of its pair"), "b's banner to follow", 15000);
    check(!(await page.locator("#pair-switch").isVisible()) && (await page2.locator("#pair-switch").isVisible()), "the button moved to the new active node");

    // ---- a viewer sees the banner and no button
    const vctx = await w.newContext(browser, false);
    const v = await vctx.newPage();
    watch(v, "viewer");
    await v.goto(baseB + "/ui/");
    await v.waitForSelector("#view-login");
    await v.fill("#view-login input[name=token]", VIEWER);
    await v.click("#view-login button[type=submit]");
    await v.waitForSelector("#pair-banner", { state: "visible", timeout: 15000 });
    check(!(await v.locator("#pair-switch").isVisible()), "a viewer is offered no switchover");
    await vctx.close();
    await ctx.close();
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
