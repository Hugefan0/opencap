// The tag picker (picker.js, D-775) as a test uses it. The script is fetched when the picker opens for the first time.
"use strict";

// opens the levels above `path`, one after the other
async function openTo(page, path) {
  const names = path.split("/");
  const above = [];
  if (names.length > 1) above.push(names[0]);
  if (names.length > 2) {
    above.push(names[0] + "/" + names[1]);
    const groups = names.slice(2).join("/").split(".").slice(0, -1);
    groups.forEach((_, i) => above.push(names[0] + "/" + names[1] + "/" + groups.slice(0, i + 1).join(".")));
  }
  for (const branch of above) {
    const row = page.locator(`#pick-tree [data-path="${branch}"]`);
    await row.waitFor();
    if ((await row.getAttribute("aria-expanded")) !== "true") await row.locator(".br-chev").click();
  }
  await page.locator(`#pick-tree [data-path="${path}"]`).waitFor();
}

// what `button` opens, with these paths picked
async function pick(page, button, ...paths) {
  await page.click(button);
  await page.waitForSelector("#pick-dlg");
  let first = true;
  for (const path of paths) {
    await openTo(page, path);
    await page.click(`#pick-tree [data-path="${path}"] .br-name`, first ? {} : { modifiers: ["Control"] });
    first = false;
  }
  await page.click("#pick-ok");
  await page.waitForSelector("#pick-dlg", { state: "detached" });
}

module.exports = { openTo, pick };
