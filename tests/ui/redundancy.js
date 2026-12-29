// Browser test of the pair banner (RFC 0003 phase R4), against two real engines that form a pair with a witness process:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/redundancy.js <opentag-engine binary> [screenshot-dir]
// The banner says which node is active and which stands by, names the other node's state, and offers an admin the
// switchover on the active node only; clicking it hands the duty over. With TLS it says whether the project is copied. Fails on any assertion, console error or
// Content-Security-Policy violation. No PLC: simulator devices.
"use strict";
process.argv.splice(3, 0, "unused");
const { execFileSync } = require("child_process");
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

// an authority and the certificates of the two nodes, made with openssl as the documentation of the pair shows it
const pki = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-pair-pki-"));
const file = (name) => path.join(pki, name);
const openssl = (...args) => execFileSync("openssl", args, { stdio: "ignore" });
const newKey = (key) => ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout", file(key)];
function authority() {
  openssl("req", "-x509", ...newKey("ca.key"), "-days", "30", "-subj", "/CN=OpenTag pair", "-out", file("ca.pem"));
  for (const n of ["node-a", "node-b"]) openssl("req", ...newKey(n + ".key"), "-subj", "/CN=" + n, "-out", file(n + ".csr"));
}
function sign(node, host) {
  fs.writeFileSync(file(node + ".ext"), `subjectAltName=DNS:${host}\nextendedKeyUsage=serverAuth,clientAuth\n`);
  openssl("x509", "-req", "-in", file(node + ".csr"), "-CA", file("ca.pem"), "-CAkey", file("ca.key"), "-CAcreateserial", "-days", "30",
    "-extfile", file(node + ".ext"), "-out", file(node + ".pem"));
}

async function addChannel(port, name) {
  const revision = (await http(port, "GET", "/api/v1/connections", ADMIN)).json.revision;
  const added = await fetch(`http://127.0.0.1:${port}/api/v1/channels`, { method: "POST", body: JSON.stringify({ name }),
    headers: Object.assign({ "Content-Type": "application/json", "If-Match": `"${revision}"` }, w.basic(ADMIN)) });
  check(added.status === 201, `the channel ${name} is added (${added.status})`);
}

async function node(name, primary, apiPort, mine, theirs, witness) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `opentag-ui-pair-${name}-`));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-pair-${name}\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-pair-${name}}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${apiPort}\n  audit_log: ${dir}/audit.jsonl\n` +
    `redundancy:\n  enabled: true\n  pair: plant-a\n  priority: ${primary ? "primary" : "secondary"}\n  peer: 127.0.0.1:${theirs}\n  listen: 127.0.0.1:${mine}\n  secret_env: PAIR_SECRET\n  heartbeat_ms: 200\n  takeover_ms: 1000\n  witness: {kind: host, host: '127.0.0.1:${witness}'}\n` +
    `  tls:\n    enabled: true\n    ca_file: ${file("ca.pem")}\n    certificate: ${file(`node-${name}.pem`)}\n    private_key: ${file(`node-${name}.key`)}\n    peer_name: ${primary ? "node-b" : "node-a"}\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin", vera: "viewer" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir,
    env: Object.assign({}, process.env, { PAIR_SECRET: SECRET }) }, "engine-" + name);
  return dir;
}

async function main() {
  const [apiA, apiB, ra, rb, rw] = [await w.freePort(), await w.freePort(), await w.freePort(), await w.freePort(), await w.freePort()];
  const wdir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-pair-witness-"));
  w.spawnLogged(engine, ["witness", "--pair", "plant-a", "--listen", `127.0.0.1:${rw}`, "--state-dir", wdir], { env: Object.assign({}, process.env, { OPENTAG_PAIR_SECRET: SECRET }) }, "witness");
  await new Promise((r) => setTimeout(r, 500));
  authority();
  sign("node-a", "node-a");
  sign("node-b", "node-b");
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

    // ---- the copy over TLS: both banners say so; when a certificate is refused both warn, and when it is right again they stop
    const tls = (p) => p.locator("#pair-tls").innerText();
    const isWarning = (p) => p.locator("#pair-banner").evaluate((b) => b.classList.contains("warn"));
    for (const p of [page, page2]) await waitFor(async () => (await tls(p)).includes("copied over TLS"), "a banner to say that TLS is used", 20000);
    check(!(await isWarning(page)), "the banner of the active node is no warning");
    sign("node-b", "node-c");
    await addChannel(apiA, "Line 2");
    await waitFor(async () => (await tls(page2)).includes("the other node refused the certificate"), "the standby to say that it is refused", 30000);
    await waitFor(async () => (await tls(page)).includes("not valid for name"), "the active node to say why", 30000);
    check((await tls(page)).includes("The project is not copied to the standby"), "and what that means: " + (await tls(page)));
    check(await isWarning(page), "the banner of the active node is a warning now");
    check(await page.locator("#pair-switch").isVisible(), "the duty can be handed over all the same");
    await shot(page, "pair-tls-refused");
    sign("node-b", "node-b");
    for (const p of [page, page2]) await waitFor(async () => (await tls(p)).includes("copied over TLS"), "a banner to say that TLS is used again", 60000);

    // ---- the settings: whether TLS is on and the name of the other node can be changed here, the files on the computer only
    await page.goto(baseA + "/ui/#/settings");
    await page.fill("#view-settings input[name=filter]", "redundancy.tls");
    const setting = (name) => page.locator(`.set-row[data-setting="redundancy.tls.${name}"]`);
    await setting("peer_name").waitFor({ state: "visible" });
    check((await setting("peer_name").locator("input").inputValue()) === "node-b", "the settings have the name of the other node");
    check(await setting("peer_name").locator("input").isEnabled(), "which can be changed");
    for (const name of ["ca_file", "certificate", "private_key"]) check(await setting(name).locator("input").isDisabled(), name + " is locked");
    await shot(page, "pair-tls-settings");

    // ---- the switchover from the active node's page: the duty moves, and both banners follow
    await page.click("#pair-switch");
    await waitFor(async () => (await role(apiB)) === "active" && (await role(apiA)) === "standby", "the duty to move to b", 30000);
    await waitFor(async () => (await page.locator("#pair-text").innerText()).includes("standby of its pair"), "a's banner to follow", 15000);
    await waitFor(async () => (await page2.locator("#pair-text").innerText()).includes("active node of its pair"), "b's banner to follow", 15000);
    await page.waitForSelector("#pair-switch", { state: "hidden" });
    await page2.waitForSelector("#pair-switch");
    check(true, "the button moved to the new active node");

    // ---- a viewer sees the banner and no button
    const vctx = await w.newContext(browser, false);
    const v = await vctx.newPage();
    watch(v, "viewer");
    await v.goto(baseB + "/ui/");
    await w.signIn(v, VIEWER);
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
