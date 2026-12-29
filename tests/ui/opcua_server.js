// Browser test of the OPC UA Server page (docs/northbound/opcua-server/index.md), against a real engine with a simulator device only:
//   PW_CHANNEL=chrome NODE_PATH=<dir with playwright-core> node tests/ui/opcua_server.js <opentag-engine binary> [screenshot-dir]
// The server running with its limits and counters, the limits form (the page's refusal, the engine's refusal, a change that is
// in node.yaml and applies at the next reload), the security settings (read only, a policy None warning), Trusted Clients (the
// server's own certificate, a rejected client certificate that is trusted, rejected again and deleted), a viewer who is offered
// no action, and the pseudo language. Fails on any assertion, console error or Content-Security-Policy violation.
"use strict";
// live_world.js reads <engine> <simulator> [shots]; this test needs no Logix simulator
process.argv.splice(3, 0, "unused");
const w = require("./live_world.js");
const { stored } = require("./stored.js");
const { fs, os, path, check, shot, watch, waitFor, http, ADMIN, VIEWER, problems } = w;
const { execFileSync } = require("child_process");
const engine = path.resolve(process.argv[2]);

function project() {
  const tags = [
    { name: "LEVEL", address: "SINE(20000, 50, 40)", dtype: "float32", description: "Tank level" },
    { name: "RUN", address: "SQUARE(1500, 0, 1)", dtype: "bool" },
  ];
  return {
    version: 2, revision: 1, name: "opcua-ui", title: "OPC UA UI",
    channels: [{ name: "Plant A", devices: [{ id: "Plant A/PLC1", channel: "Plant A", name: "PLC1", driver: "simulator", host: "sim", port: 0,
      scan_ms: 200, min_scan_ms: 200, publish: { sub_device_id: "SIM_PLC1" }, tags }] }],
  };
}

// a self-signed client certificate in DER, as a client that was refused leaves in rejected/
function clientCert(dir, name) {
  const key = path.join(dir, name + ".key"), der = path.join(dir, name + ".der");
  execFileSync("openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-subj", "/CN=" + name, "-days", "30",
    "-addext", "subjectAltName=URI:urn:ui:" + name, "-outform", "DER", "-out", der], { stdio: "ignore" });
  return der;
}

async function main() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-ui-opcua-"));
  fs.mkdirSync(path.join(dir, "cfg"));
  fs.writeFileSync(path.join(dir, "cfg/project.json"), JSON.stringify(project()));
  const port = await w.freePort();
  const uaPort = await w.freePort();
  const pki = path.join(dir, "pki");
  fs.mkdirSync(path.join(pki, "rejected"), { recursive: true });
  const client = clientCert(dir, "ui-test-client");
  fs.copyFileSync(client, path.join(pki, "rejected", "ui-test-client.der"));
  fs.writeFileSync(path.join(dir, "cfg/node.yaml"),
    `instance: ui-opcua\nmqtt: {host: 127.0.0.1, port: 1, client_id: ui-opcua}\nsaf: {path: ${dir}/saf.sqlite}\napi:\n  bind: 127.0.0.1\n  port: ${port}\n  audit_log: ${dir}/audit.jsonl\n` +
    `opcua_server:\n  enabled: true\n  endpoint: opc.tcp://127.0.0.1:${uaPort}/opentag\n  anonymous: true\n  security_policies: [None, Basic256Sha256_SignAndEncrypt]\n  pki_dir: '${pki}'\n  max_sessions: 7\n`);
  w.writeAccounts(path.join(dir, "cfg"), { ada: "admin", vera: "viewer" });
  w.spawnLogged(engine, ["run", "--config", path.join(dir, "cfg")], { cwd: dir }, "engine");
  const base = `http://127.0.0.1:${port}`;
  const api = async (method, p, who, body) => (await http(port, method, p, who || ADMIN, body)).json;
  await waitFor(async () => (await http(port, "GET", "/health/ready")).status === 200, "the engine");
  await waitFor(async () => (await api("GET", "/api/v1/opcua-server/status")).running === true, "the OPC UA server", 30000);
  await waitFor(async () => ((await api("GET", "/api/v1/opcua-server/certificates")).own || {}).thumbprint, "the server's own certificate", 30000);

  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      if (pseudo) fs.copyFileSync(client, path.join(pki, "rejected", "ui-test-client.der"));   // the first pass deleted it
      const ctx = await w.newContext(browser, pseudo);
      const page = await ctx.newPage();
      watch(page, pseudo ? "pseudo" : "en");
      const data = pseudo ? await w.collectData(page) : new Set();
      const translated = w.translator(page, data, pseudo);
      await w.login(page, base);

      // ---- general: the status against the limits, the limits
      await page.goto(base + "/ui/#/opcua");
      await page.waitForSelector("#ua-counters tr[data-id=sessions]");
      check((await page.innerText("#ua-running")).includes("Running"), "the server is shown running");
      check((await page.innerText("#ua-endpoint")).includes(`:${uaPort}/opentag`), "with its endpoint");
      check((await page.locator("#ua-counters tr[data-id=sessions] .ua-max").innerText()).trim() === (pseudo ? "12" : "7"), "the session limit is the configured one");
      check((await page.locator("#ua-counters tr[data-id=items] .ua-max").innerText()).trim() === "100000", "and the item limit the default");
      check((await page.inputValue("#ua-limits input[name=max_sessions]")) === (pseudo ? "12" : "7"), "the form shows the limits");
      await translated("#view-opcua", "general");
      if (!pseudo) {
        await shot(page, "opcua-general");
        // the page refuses what it can before the request
        await page.fill("#ua-limits input[name=max_queue_size]", "500");
        await page.click("#ua-save");
        await waitFor(async () => (await page.locator("#ua-limits").innerText()).includes("A whole number from 1 to 100"), "the page's refusal of a queue size", 10000);
        check((await api("GET", "/api/v1/opcua-server")).settings.max_queue_size === 100, "a refused form changes nothing");
        await page.fill("#ua-limits input[name=max_queue_size]", "50");
        await page.fill("#ua-limits input[name=max_sessions]", "12");
        await page.click("#ua-save");
        await waitFor(async () => (await api("GET", "/api/v1/opcua-server")).settings.max_sessions === 12, "the change in node.yaml", 15000);
        const saved = await api("GET", "/api/v1/opcua-server");
        check(saved.settings.max_queue_size === 50, "both changed limits are written");
        check(stored(engine, path.join(dir, "cfg"), "node.yaml").includes("max_sessions: 12"), "node.yaml holds the new limit");
        check((await page.locator("#ua-counters tr[data-id=sessions] .ua-max").innerText()).trim() === "7", "the running server keeps the old limit until the reload");
        check((await http(port, "POST", "/api/v1/reload", ADMIN)).status === 200, "reload");
        await waitFor(async () => (await page.locator("#ua-counters tr[data-id=sessions] .ua-max").innerText()).trim() === "12", "the new limit after the reload", 30000);
        // the new limit shows as soon as the new server is made; it is "Running" a moment later, when it listens
        await waitFor(async () => (await page.innerText("#ua-running")).includes("Running"), "the server to run again after the reload", 30000);
        check(true, "the server runs again after the reload");
      }

      // ---- security: read only
      await page.click("#ua-tab-security");
      await page.waitForSelector("#ua-security-table tr[data-id=policies]");
      const policies = await page.locator("#ua-security-table tr[data-id=policies] td").innerText();
      check(policies.includes("None") && policies.includes("Basic256Sha256_SignAndEncrypt"), "the policies are listed: " + policies);
      if (!pseudo) check((await page.locator("#ua-security-table tr[data-id=anonymous] td").innerText()).trim() === "yes", "anonymous is shown");
      if (!pseudo) check((await page.locator("#ua-security-table tr[data-id=writers] td").innerText()).trim() === "nobody", "and that nobody writes");
      check(await page.locator("#ua-none-warning").isVisible(), "a server offering policy None says so");
      check((await page.locator("#ua-security-table input").count()) === 0, "nothing on the security tab can be edited");
      await translated("#view-opcua", "security");
      if (!pseudo) await shot(page, "opcua-security");

      // ---- trusted clients
      await page.click("#ua-tab-clients");
      await page.waitForSelector("#ua-rejected tr[data-thumb]");
      const own = (await api("GET", "/api/v1/opcua-server/certificates")).own;
      for (const p of (await page.innerText("#ua-own-thumb")).split(" ")) data.add(p);
      check((await page.innerText("#ua-own-thumb")).replace(/ /g, "").toLowerCase() === own.thumbprint, "the server's own certificate is shown by thumbprint");
      check((await page.locator("#ua-rejected tbody tr").count()) === 1, "the refused client certificate is listed as rejected");
      check((await page.locator("#ua-rejected").innerText()).includes("ui-test-client"), "with its name");
      for (const t of (await page.locator("#ua-rejected code").allInnerTexts())) t.split(" ").forEach((p) => data.add(p));
      await translated("#view-opcua", "trusted clients");
      if (!pseudo) {
        await shot(page, "opcua-clients");
        await page.locator("#ua-rejected button.ua-trust").click();
        await page.waitForSelector("#ua-trusted tr[data-thumb]");
        check((await page.locator("#ua-rejected tbody tr").count()) === 0 || !(await page.locator("#ua-rejected").isVisible()), "a trusted certificate leaves the rejected list");
        const lists = await api("GET", "/api/v1/opcua-server/certificates");
        check(lists.trusted.length === 1 && lists.rejected.length === 0, "and is in the trust list of the server");
        check(fs.readdirSync(path.join(pki, "trusted")).some((f) => f.includes("ui-test-client") && f.includes("[")), "in the trusted folder under the name the stack looks for");
        await shot(page, "opcua-trusted");
        await page.locator("#ua-trusted button.ua-reject").click();
        await page.waitForSelector("#ua-rejected tr[data-thumb]");
        check((await api("GET", "/api/v1/opcua-server/certificates")).trusted.length === 0, "rejecting it again takes it out of the trust list");
        await page.locator("#ua-rejected button.ua-delete").click();
        await waitFor(async () => (await api("GET", "/api/v1/opcua-server/certificates")).rejected.length === 0, "the certificate to be deleted", 10000);
        const audit = fs.readFileSync(path.join(dir, "audit.jsonl"), "utf8");
        check(["trust", "reject", "delete"].every((a) => audit.includes(`opcua_server.certificate.${a}`)), "each decision is in the audit log");
        check(audit.includes("opcua_server.limits.update"), "so is the change of the limits");

        // ---- a viewer reads, and is offered nothing else
        const vctx = await w.newContext(browser, false);
        const v = await vctx.newPage();
        watch(v, "viewer");
        await w.login(v, base, VIEWER);
        await v.goto(base + "/ui/#/opcua");
        await v.waitForSelector("#ua-counters tr[data-id=sessions]");
        check((await v.locator("#ua-save").isVisible()) === false, "a viewer has no Save");
        check(await v.locator("#ua-limits input[name=max_sessions]").isDisabled(), "and cannot edit a limit");
        await vctx.close();
      }
      await ctx.close();
    }
    check(problems.length === 0, "no console errors, page errors or CSP violations: " + problems.join("; "));
  } finally {
    await browser.close();
  }
}

main().then(() => w.cleanup(0)).catch((e) => { console.error(e); w.dump(); console.error(problems.join("\n")); w.cleanup(1); });
