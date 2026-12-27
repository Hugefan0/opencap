"use strict";
// The page Roles in a browser (RFC 0005 section 12): the table of what each role may do, making, changing and deleting one, and what
// somebody with such a role sees of the rest of the UI and may do through the API, with a session and with user:password alike.
//
//   node tests/ui/roles.js <opentag-engine> [screenshot-dir]
process.argv.splice(3, 0, "-"); // live_world.js takes a simulator there, and this test has none
const w = require("./live_world.js");
const { words, shows, visible, hidden, fill, node, visitor, readable, fits } = require("./accounts_world.js");
const { check, shot, waitFor, http, problems, ADMIN, PASSWORD, person } = w;

const has = (page, sel) => page.isVisible(sel);

async function rolesPage(browser, pseudo, n) {
  const page = await visitor(browser, pseudo, "roles");
  for (const s of ["shift-lead", "tag-editor", "mia", "opentag-engine role"]) page.known.add(s);
  const submit = () => page.click("#roles-dlg button[type=submit]");
  const role = async (name) => (await http(n.port, "GET", "/api/v1/roles", ADMIN)).json.roles.find((r) => r.name === name);
  const cell = (perm, name) => page.locator(`#roles-table tr[data-permission="${perm}"] td[data-role="${name}"]`).innerText();
  const act = (name, what) => page.locator(`.role-list li[data-role=${name}]`).getByRole("button", { name: words("roles.title_" + what, { name }) }).click();
  await page.goto(n.base + "/ui/#/tree");
  await w.signIn(page, ADMIN);
  await page.click(".nav a[href='#/roles']");
  await visible(page, "#roles-table td[data-role=admin]");
  check((await cell("project.edit", "admin")) === "✓" && (await cell("project.edit", "operator")) === "–" && (await cell("plc.write", "operator")) === "✓", "the table says what the built-in roles may do");
  for (const r of ["viewer", "operator", "admin"]) check((await cell("read", r)) === "✓" && (await cell("writes.switch", r)) === (r === "admin" ? "✓" : "–"), r + " reads, and only an admin turns writes on for the node");
  await shows(page, "#roles-none", "roles.none");
  await page.translated("#view-roles", "the page Roles");
  await shot(page, "roles");

  // ---- add
  await page.click("#roles-add");
  await visible(page, "#roles-dlg");
  check(await page.isEnabled("#roles-dlg input[name='writes.switch']") && await page.isDisabled("#roles-dlg input[name=read]") && await page.isChecked("#roles-dlg input[name=read]"), "an admin can give everything, and every role reads");
  await readable(page, "#roles-dlg", "adding a role");
  await page.translated("#roles-dlg", "adding a role");
  await fill(page, "#roles-dlg", { "role-name": "tag-editor", "role-description": "" });
  await page.check("#roles-dlg input[name='project.edit']");
  await shot(page, "roles-add");
  await submit();
  await hidden(page, "#roles-dlg");
  await shows(page, "#flash", "roles.done_add", { name: "tag-editor" });
  await visible(page, ".role-list li[data-role=tag-editor]");
  check(JSON.stringify((await role("tag-editor")).permissions) === '["read","project.edit"]', "the role has what was ticked");
  await page.click("#roles-add");
  await fill(page, "#roles-dlg", { "role-name": "tag-editor" });
  await submit();
  await shows(page, "#roles-error", "roles.refused_role_taken", { name: "tag-editor" });
  await page.keyboard.press("Escape");
  await hidden(page, "#roles-dlg");

  // ---- give it to somebody on the page Users
  await page.click(".nav a[href='#/users']");
  await page.click("#users-add");
  await page.check("#users-dlg input[value=tag-editor]");
  await page.uncheck("#users-dlg input[name=has-to-choose]");
  await fill(page, "#users-dlg", { "new-name": "mia", "new-password": PASSWORD, "new-password-again": PASSWORD });
  await page.click("#users-dlg button[type=submit]");
  await visible(page, "tr[data-user=mia]");
  await page.translated("#view-users", "the page Users with a role of its own");

  // ---- what she sees
  const mia = await visitor(browser, pseudo, "mia");
  await mia.goto(n.base + "/ui/#/tree");
  await w.signIn(mia, person("mia"));
  await visible(mia, "#tree-list");
  check(!(await has(mia, ".nav a[href='#/users']")) && !(await has(mia, ".nav a[href='#/roles']")), "somebody who may not manage accounts has no way there");
  await waitFor(() => mia.isEnabled("button[name=new_channel], .ws-toolbar button >> nth=0"), "the buttons of the project", 15000);
  await mia.goto(n.base + "/ui/#/streams/connections");
  await visible(mia, "#connections-empty");
  check(!(await has(mia, "#connections-first")), "the settings of the node are not hers");
  await mia.goto(n.base + "/ui/#/roles");
  await shows(mia, "#roles-not-yours", "users.for_admins");

  // ---- the same through the API, with user:password
  const as = (method, path, body) => http(n.port, method, path, person("mia"), body);
  const revision = (await as("GET", "/api/v1/connections")).json.revision;
  const added = await fetch(n.base + "/api/v1/channels", {
    method: "POST", headers: Object.assign({ "Content-Type": "application/json", "If-Match": `"${revision}"` }, w.basic(person("mia"))), body: JSON.stringify({ name: "Line 9" }),
  });
  check(added.status === 201, "she adds a channel with user:password (" + added.status + ")");
  const refusals = [["POST", "/api/v1/reload"], ["GET", "/api/v1/users"], ["PUT", "/api/v1/devices/Sim/S1/writes"], ["POST", "/api/v1/devices/Sim/S1/read-once"], ["POST", "/api/v1/connections"]];
  for (const [method, path] of refusals) {
    const r = await as(method, path, method === "GET" ? undefined : {});
    check(r.status === 403 && r.json.reason === "role", `${method} ${path} is not hers`);
  }

  // ---- change: she is signed out, and has more after it
  await page.click(".nav a[href='#/roles']");
  await visible(page, ".role-list li[data-role=tag-editor]");
  await act("tag-editor", "change");
  await shows(page, "#roles-dlg", "roles.effect_change");
  check(await page.isChecked("#roles-dlg input[name='project.edit']"), "the dialog begins with what the role has");
  await page.check("#roles-dlg input[name='node.operate']");
  await page.translated("#roles-dlg", "changing a role");
  await submit();
  await hidden(page, "#roles-dlg");
  await visible(mia, "#again");
  check((await as("POST", "/api/v1/reload")).status === 200, "she may load the configuration now");

  // ---- delete: only once nobody has it
  check((await page.locator(".role-list li[data-role=tag-editor] button.danger:visible").count()) === 0, "a role that somebody has cannot be deleted");
  check((await http(n.port, "DELETE", "/api/v1/users/mia", ADMIN)).status === 200, "mia leaves");
  await visible(page, ".role-list li[data-role=tag-editor] button.danger");
  await act("tag-editor", "delete");
  await page.translated("#roles-dlg", "deleting a role");
  await submit();
  await hidden(page, "#roles-dlg");
  check((await role("tag-editor")) === undefined, "the role is deleted");
  for (const p of [page, mia]) await p.context().close();
}

async function phone(browser, n) {
  const page = await visitor(browser, false, "phone", { size: { width: 390, height: 844 } });
  await page.goto(n.base + "/ui/#/roles");
  await w.signIn(page, ADMIN);
  await visible(page, "#roles-table");
  await fits(page, "#view-roles", "the page Roles");
  await page.click("#roles-add");
  await fits(page, "#roles-dlg", "adding a role");
  await page.click("#roles-dlg button[type=submit]", { trial: true });
  await page.context().close();
}

async function main() {
  w.makeTmp();
  const browser = await w.launch();
  try {
    for (const pseudo of [false, true]) {
      w.setShooting(!pseudo);
      console.log(pseudo ? "---- in the pseudo language" : "---- in English");
      const n = await node("roles" + pseudo, { people: { ada: "admin", vera: "viewer" } });
      await rolesPage(browser, pseudo, n);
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
