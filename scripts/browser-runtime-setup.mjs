import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import {chromium} from "playwright";

const {STRIX_TEST_ORIGIN, STRIX_TEST_OPERATOR, STRIX_RUNTIME_APPROVAL, CHROMIUM_PATH} = process.env;
const [approved] = JSON.parse(await readFile(STRIX_RUNTIME_APPROVAL, "utf8")).plans;
const token = (await readFile(STRIX_TEST_OPERATOR, "utf8")).trim();
const browser = await chromium.launch({headless: true, executablePath: CHROMIUM_PATH});

try {
  const page = await browser.newPage();
  await page.goto(STRIX_TEST_ORIGIN);
  await page.getByLabel("Access token").fill(token);
  await page.getByRole("button", {name: "Sign in"}).click();
  await page.getByRole("link", {name: "Runtimes"}).click();
  await page.getByLabel("Provider image at digest").fill(approved.runtime.image);
  await page.getByRole("button", {name: "Configure Strata", exact: true}).click();

  const form = page.locator("#runtime-plan");
  const alias = form.getByLabel("API alias");
  const check = form.getByRole("button", {name: "Check configuration"});
  const save = form.getByRole("button", {name: "Save approved profile"});
  await alias.fill("unapproved-alias");
  await check.click();
  await form.getByText("Awaiting driver approval", {exact: true}).waitFor();
  assert(await save.isDisabled());

  await alias.fill(approved.profile.alias);
  const download = page.waitForEvent("download");
  await form.getByRole("button", {name: "Export approval"}).click();
  const exported = await download;
  assert.deepEqual(JSON.parse(await readFile(await exported.path(), "utf8")), {plans: [approved]});
  await form.getByText("Driver approved", {exact: true}).waitFor();
  await save.click();
  await form.getByText("Saved", {exact: true}).waitFor();
  console.log("PASS: browser exported the exact Strata plan, rejected a changed alias, and saved the approved profile");
} finally {
  await browser.close();
}
