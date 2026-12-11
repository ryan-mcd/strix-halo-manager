import assert from "node:assert/strict";
import {readFile, mkdir} from "node:fs/promises";
import {join} from "node:path";
import {chromium} from "playwright";

const origin = process.env.STRIX_TEST_ORIGIN || "http://127.0.0.1:8090";
const output = process.env.STRIX_BROWSER_OUTPUT;
const fixture = (name) => readFile(process.env.STRIX_BROWSER_FIXTURES
  ? join(process.env.STRIX_BROWSER_FIXTURES, name) : new URL("../fixtures/" + name, import.meta.url), "utf8");
const credentials = {
  operator: (await readFile(process.env.STRIX_TEST_OPERATOR, "utf8")).trim(),
  viewer: (await readFile(process.env.STRIX_TEST_VIEWER, "utf8")).trim(),
};
const errors = [];
const browser = await chromium.launch({headless:true, executablePath:process.env.CHROMIUM_PATH});
async function session(role, viewport) {
  const page = await browser.newPage({viewport});
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto(origin);
  await page.getByLabel("Access token").fill(credentials[role]);
  await page.getByRole("button", {name:"Sign in"}).click();
  await page.getByRole("heading", {name:"Overview"}).waitFor();
  return page;
}

async function screenshot(page, filename) {
  if (output) {
    await mkdir(output, {recursive:true});
    await page.screenshot({path:output + "/" + filename, fullPage:true});
  }
}

try {
  const desktop = await session("operator", {width:1280, height:800});
  await desktop.getByRole("link", {name:"Library"}).click();
  await desktop.getByRole("button", {name:"Verify and import"}).click();
  await desktop.getByText("Verified", {exact:true}).waitFor();
  await desktop.getByRole("button", {name:"Use model"}).click();
  await desktop.locator('#profile-form select[name="runtime"]').selectOption({label:"Mock runtime"});
  await desktop.locator("#profile-form").getByLabel("Profile name").fill("browser-smoke");
  await desktop.locator("#profile-form").getByLabel("API alias").fill("browser-smoke");
  await desktop.getByRole("button", {name:"Preview", exact:true}).click();
  await desktop.locator("#preview").filter({hasText:/KV cache .*estimated/}).waitFor();
  await desktop.getByRole("button", {name:"Save profile"}).click();
  const saved = desktop.locator("#profile-list").getByRole("article");
  await saved.getByRole("button", {name:"Stage"}).click();
  await saved.getByRole("button", {name:"Activate"}).click();
  await desktop.getByRole("link", {name:"Overview"}).click();
  await desktop.locator("#active").filter({hasText:"browser-smoke"}).waitFor();
  await desktop.locator("#ready").filter({hasText:/^ready$/}).waitFor();
  await screenshot(desktop, "overview-desktop.png");
  await desktop.getByRole("link", {name:"Compare"}).click();
  await desktop.getByRole("button", {name:"Run benchmark"}).click();
  await desktop.getByText("5 J/token", {exact:true}).waitFor();
  await desktop.getByRole("link", {name:"Run a model"}).click();
  await desktop.locator("#profile-form").getByLabel("Profile name").fill("browser-failure");
  await desktop.locator("#profile-form").getByLabel("API alias").fill("fixture-failure");
  await desktop.getByRole("button", {name:"Save profile"}).click();
  await saved.filter({hasText:"browser-failure"}).getByRole("button", {name:"Activate"}).click();
  await desktop.getByRole("link", {name:"Overview"}).click();
  await desktop.locator("#failure").getByRole("button", {name:"View job log"}).click();
  const dialog = desktop.getByRole("dialog");
  await dialog.getByText("The previous profile is serving again", {exact:false}).waitFor();
  await screenshot(desktop, "failure-log.png");
  await dialog.getByRole("button", {name:"Close"}).click();

  const extensionModel = JSON.parse(await fixture("extension-model.json"));
  const extensionRuntime = JSON.parse(await fixture("extension-runtime.json"));
  await desktop.getByRole("link", {name:"Library"}).click();
  await desktop.getByText("Register a model manifest", {exact:true}).click();
  await desktop.getByLabel("Model manifest (JSON)").fill(JSON.stringify(extensionModel));
  await desktop.getByRole("button", {name:"Register model", exact:true}).click();
  const modelCard = desktop.locator("#model-list article").filter({hasText:extensionModel.name});
  await modelCard.getByRole("button", {name:"Use model"}).click();
  await desktop.getByRole("link", {name:"Runtimes"}).click();
  await desktop.getByText("Register a runtime manifest", {exact:true}).click();
  await desktop.getByLabel("Runtime manifest (JSON)").fill(JSON.stringify(extensionRuntime));
  await desktop.getByRole("button", {name:"Register runtime", exact:true}).click();
  await desktop.getByRole("link", {name:"Run a model"}).click();
  const runtime = desktop.locator('#profile-form select[name="runtime"]');
  const runtimeRef = extensionRuntime.reference.id + "@" + extensionRuntime.reference.revision;
  await runtime.selectOption(runtimeRef);
  await desktop.locator("#pairing").filter({hasText:"fixture benchmark"}).waitFor();
  await desktop.locator("#advanced summary").click();
  assert.equal(await desktop.locator('input[name="workers"]').inputValue(), "1");
  await desktop.locator("#profile-form").getByLabel("Profile name").fill("browser-extension");
  await desktop.locator("#profile-form").getByLabel("API alias").fill("browser-extension");
  await desktop.getByRole("button", {name:"Preview", exact:true}).click();
  await desktop.locator("#preview").filter({hasText:"target cpu"}).waitFor();
  const buttons = await desktop.locator("#profile-form .actions").boundingBox();
  const preview = await desktop.locator("#preview").boundingBox();
  assert(buttons && preview && preview.y >= buttons.y + buttons.height,
    "profile preview overlaps the action buttons");
  await screenshot(desktop, "extension-settings.png");

  const incompatible = {...extensionRuntime, name:"Incompatible fixture", formats:["gguf"],
    reference:{...extensionRuntime.reference, id:"incompatible-fixture"}};
  await desktop.getByRole("link", {name:"Runtimes"}).click();
  await desktop.getByLabel("Runtime manifest (JSON)").fill(JSON.stringify(incompatible));
  await desktop.getByRole("button", {name:"Register runtime", exact:true}).click();
  await desktop.getByRole("link", {name:"Run a model"}).click();
  await runtime.selectOption(incompatible.reference.id + "@" + incompatible.reference.revision);
  await desktop.locator("#pairing").filter({hasText:"cannot read the model"}).waitFor();
  await desktop.getByRole("button", {name:"Preview", exact:true}).click();
  await desktop.locator("#preview").filter({hasText:"cannot read the model"}).waitFor();

  await desktop.getByRole("link", {name:"Runtimes"}).click();
  const providerImage = "localhost/strix-strata-qwen4@sha256:" + "a".repeat(64);
  await desktop.getByLabel("Provider image at digest").fill(providerImage);
  await desktop.getByRole("button", {name:"Configure Strata", exact:true}).click();
  const plan = desktop.locator("#runtime-plan");
  await plan.getByLabel("Context (tokens)").fill("4096");
  await plan.getByRole("button", {name:"Check configuration"}).click();
  await plan.getByText("Administrator configuration required").waitFor();
  assert(await plan.getByRole("button", {name:"Save approved profile"}).isDisabled());
  const downloaded = desktop.waitForEvent("download");
  await plan.getByRole("button", {name:"Export approval"}).click();
  const exported = await downloaded;
  const path = await exported.path();
  const {plans: [approval]} = JSON.parse(await readFile(path, "utf8"));
  assert.equal(approval.runtime.image, providerImage);
  assert.equal(approval.profile.settings.context, 4096);
  const loaded = desktop.waitForResponse((response) => response.url().endsWith("/runtime-setup/check") && response.ok());
  await desktop.locator("#runtime-bundle").setInputFiles(path);
  await loaded;
  await plan.getByText("Approval check unavailable").waitFor();
  await screenshot(desktop, "runtime-plan.png");

  const phone = await session("viewer", {width:390, height:844});
  await phone.getByRole("link", {name:"Runtimes"}).click();
  await phone.getByRole("heading", {name:"Runtimes", exact:true}).waitFor();
  assert.equal(await phone.getByRole("button", {name:"Configure Strata", exact:true}).count(), 0);
  await phone.getByRole("link", {name:"Run a model"}).click();
  await phone.getByRole("heading", {name:"Run a model"}).waitFor();
  assert.equal(await phone.getByRole("button", {name:"Activate"}).count(), 0);
  await phone.getByRole("link", {name:"Overview"}).click();
  await phone.getByRole("heading", {name:"Overview"}).waitFor();
  assert(await phone.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await screenshot(phone, "overview-phone.png");
  assert.deepEqual(errors, []);
  console.log("PASS: operator lifecycle, extension and Strata configuration export; viewer access and phone layout");
} catch (error) {
  if (errors.length) console.error("Browser script errors:", errors);
  throw error;
} finally {
  await browser.close();
}
