import assert from "node:assert/strict";
import {readFile} from "node:fs/promises";
import {chromium} from "playwright";

const {STRIX_TEST_ORIGIN, STRIX_TEST_OPERATOR, STRIX_RUNTIME_APPROVAL, STRIX_RUNTIME_TEST_LIFECYCLE,
  STRIX_RUNTIME_TEST_PROFILE, CHROMIUM_PATH} = process.env;
const [approved] = JSON.parse(await readFile(STRIX_RUNTIME_APPROVAL, "utf8")).plans;
const token = (await readFile(STRIX_TEST_OPERATOR, "utf8")).trim();
const browser = await chromium.launch({headless: true, executablePath: CHROMIUM_PATH});

try {
  const page = await browser.newPage();
  await page.goto(STRIX_TEST_ORIGIN);
  await page.getByLabel("Access token").fill(token);
  await page.getByRole("button", {name: "Sign in"}).click();
  await page.getByRole("link", {name: "Runtimes"}).click();
  await page.getByLabel("Load approval JSON", {exact:true}).setInputFiles(STRIX_RUNTIME_APPROVAL);

  const form = page.locator("#runtime-plan");
  const alias = form.getByLabel("API alias");
  const check = form.getByRole("button", {name: "Check configuration"});
  const save = form.getByRole("button", {name: "Save profile", exact:true});
  const id = STRIX_RUNTIME_TEST_PROFILE || "browser-runtime-setup";
  await form.getByLabel("Profile name").fill(id);
  await alias.fill(id);
  await check.click();
  await form.getByText("Ready to save", {exact: true}).waitFor();
  assert(await save.isEnabled());

  const download = page.waitForEvent("download");
  await form.getByRole("button", {name: "Download configuration"}).click();
  const exported = await download;
  const plan = {...approved, profile:{...approved.profile,id,alias:id}};
  assert.deepEqual(JSON.parse(await readFile(await exported.path(), "utf8")), {plans: [plan]});
  await save.click();
  await form.getByText("Saved", {exact: true}).waitFor();
  console.log("PASS: browser registered a new profile directly with the platform driver");
  if (STRIX_RUNTIME_TEST_LIFECYCLE === "1") {
    const future = structuredClone(approved);
    future.runtime.reference.revision = "e".repeat(64);
    future.profile.runtime = future.runtime.reference;
    future.profile.id = id + "-future";
    await page.getByLabel("Load approval JSON", {exact:true}).setInputFiles({
      name:"future.json", mimeType:"application/json", buffer:Buffer.from(JSON.stringify({plans:[future]}))
    });
    await page.waitForFunction((name) => document.querySelector('#runtime-plan input[name="id"]').value === name, future.profile.id);
    await form.getByRole("button", {name:"Customize settings",exact:true}).click();
    const tuning = page.locator("#tuning-form");
    const context = tuning.getByRole("spinbutton", {name:"Context size (tokens)"});
    assert.equal(await tuning.getByLabel("Configuration to tune").inputValue(), "future");
    await context.fill(String(approved.profile.settings.context + 256));
    await tuning.getByRole("button", {name:"Save for later",exact:true}).click();
    await tuning.getByText("Future profile saved.", {exact:true}).waitFor();
    assert.equal(await tuning.locator('select[name="profile"]').inputValue(), id + "-future");
    await page.locator("#tuning-active").filter({hasText:"No active profile."}).waitFor();
    console.log("PASS: browser tuned an unsaved runtime and saved it for later");

    await page.getByRole("link", {name:"Library",exact:true}).click();
    const model = page.locator("#model-list article").filter({hasText:approved.model.name});
    await model.waitFor();
    const verify = model.getByRole("button", {name:"Verify and import",exact:true});
    if (await verify.isVisible()) await verify.click();
    await model.getByText("Verified", {exact:true}).waitFor({timeout:120000});
    await page.getByRole("link", {name:"Run a model",exact:true}).click();
    const row = page.locator("#profile-list article").filter({has:page.getByText(id, {exact:true})});
    await row.getByRole("button", {name:"Activate",exact:true}).click();
    await page.getByRole("link", {name:"Overview",exact:true}).click();
    await page.locator("#ready").filter({hasText:/^ready$/}).waitFor({timeout:120000});
    await page.locator("#active").filter({hasText:id}).waitFor();
    console.log("PASS: browser verified the model and activated the newly registered profile");
    await page.getByRole("link", {name:"Customize",exact:true}).click();
    assert.equal(await tuning.getByLabel("Configuration to tune").inputValue(), "running");
    await tuning.locator("#tuning-target").filter({hasText:id}).waitFor();
    await tuning.getByRole("button", {name:"Edit settings",exact:true}).click();
    await tuning.getByLabel("New profile name").fill(id + "-running");
    const updatedContext = approved.profile.settings.context + 128;
    await context.fill(String(updatedContext));
    page.once("dialog", (dialog) => dialog.accept());
    await tuning.getByRole("button", {name:"Save and restart"}).click();
    await page.locator("#tuning-active").filter({hasText:id + "-running"}).waitFor({timeout:120000});
    const expected = new Intl.NumberFormat().format(updatedContext) + " tokens";
    await page.locator("#tuning-active-values").getByText(expected, {exact:true}).waitFor();
    console.log("PASS: browser changed the running profile and showed the new context after restart");
  }
} finally {
  await browser.close();
}
