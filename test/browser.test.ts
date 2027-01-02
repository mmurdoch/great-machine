// What the dashboard displays, in Chrome, against controlled GitHub responses.
import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { type Browser, type Page, chromium } from "playwright-core";

import { type ControlledServer, startServer } from "../scripts/controlled-server.ts";

const LABEL = "needs human";
const REPOSITORY = "acme/repo-1";

let server: ControlledServer;
let browser: Browser;
let page: Page;
const errors: string[] = [];

before(async () => {
  server = await startServer("debug", ["--repositories", "2", "--issues", "0", "--no-selection"]);
  browser = await chromium.launch({ channel: "chrome" });
  page = await browser.newPage({ viewport: { width: 1280, height: 720 } });
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("console", (message) => {
    // The browser requests a favicon, which the application does not serve.
    if (message.type() === "error" && !message.location().url.endsWith("/favicon.ico")) {
      errors.push(message.text());
    }
  });

  const open = (title: string, daysAgo: number, labels = [LABEL]) =>
    server.control({ action: "open", repository: REPOSITORY, title, labels, daysAgo });
  const old = await open("Decide the storage format", 40);
  await open("Review the <img src=x onerror=alert(1)> wording", 2);
  const blocker = await open("Provision the account", 3, []);
  await server.control({ action: "block", repository: REPOSITORY, number: old["number"], by: blocker["number"] });
  for (let index = 0; index < 40; index += 1) {
    await open(`Backlog question ${index + 1}`, 10);
  }
  await open("Pick up the release notes", 1, ["in progress"]);
  await open("Write the setup guide", 40, ["ready"]);
  await open("Tidy the examples", 2, ["ready"]);
  await page.goto(server.app);
});

after(async () => {
  await browser?.close();
  await server?.stop();
});

const text = (selector: string) => page.locator(selector).innerText();

async function until(check: () => Promise<boolean>, what: string): Promise<void> {
  const deadline = Date.now() + 20_000;
  while (!(await check())) {
    assert.ok(Date.now() < deadline, `timed out waiting for ${what}`);
    await page.waitForTimeout(100);
  }
}

const value = (name: string) => text(`#metric-${name} .value`);

test("starts empty and selects repositories with the keyboard", async () => {
  await until(async () => (await text("#attention-empty")).includes("No repositories selected"), "empty state");
  assert.equal(await value("attention"), "—");

  await page.locator("#open-repositories").focus();
  await page.keyboard.press("Enter");
  await page.getByRole("button", { name: `Add ${REPOSITORY}` }).waitFor();
  await page.locator("#search").fill("repo-1");
  assert.equal(await page.locator("#available li").count(), 1);
  await page.getByRole("button", { name: `Add ${REPOSITORY}` }).focus();
  await page.keyboard.press("Enter");
  await until(async () => (await page.locator("#selected li").count()) === 1, "selection");

  await page.locator("#repository").fill("acme/nowhere");
  await page.keyboard.press("Enter");
  await until(async () => (await text("#dialog-error")).includes("not found"), "add error");
  await page.keyboard.press("Escape");
  assert.equal(await page.evaluate(() => document.activeElement?.id), "open-repositories");
});

test("shows counts, signed changes and blocking for the chosen period", async () => {
  await until(async () => (await value("attention")) === "42", "attention count");
  assert.equal(await value("closed"), "0");
  assert.equal(await value("inProgress"), "1");
  assert.equal(await value("available"), "2");
  assert.equal(await text("#metric-closed .detail"), "0.0 per day");
  assert.equal(await text("#metric-attention .detail"), "+41 since period start");
  assert.equal(await text("#metric-inProgress .detail"), "+1 since period start");
  assert.equal(await text("#metric-available .detail"), "+1 since period start");

  await page.getByRole("button", { name: "90 days" }).click();
  await until(async () => (await text("#metric-available .detail")) === "+2 since period start", "90-day change");
  await page.getByRole("button", { name: "30 days" }).click();
  await until(async () => (await text("#metric-available .detail")) === "+1 since period start", "30-day change");

  const first = page.locator("#attention li").first();
  assert.match(await first.innerText(), /Decide the storage format[\s\S]*Reason: needs human[\s\S]*Blocked/);
  assert.equal(
    await first.getByRole("link", { name: "Decide the storage format" }).getAttribute("href"),
    `https://github.com/${REPOSITORY}/issues/1`,
  );
  assert.match(await text("#attention"), /<img src=x onerror=alert\(1\)>/);
  assert.equal(await page.locator("#attention img").count(), 0);
});

test("fits both supported window sizes, scrolling only the issue list", async () => {
  for (const viewport of [{ width: 1280, height: 720 }, { width: 1920, height: 1080 }]) {
    await page.setViewportSize(viewport);
    const sizes = await page.evaluate(() => {
      const list = document.getElementById("attention")!;
      const root = document.documentElement;
      return {
        page: [root.scrollWidth, root.scrollHeight],
        list: [list.scrollHeight > list.clientHeight, list.clientHeight],
        foot: document.querySelector(".foot")!.getBoundingClientRect().bottom,
      };
    });
    assert.deepEqual(sizes.page, [viewport.width, viewport.height]);
    assert.equal(sizes.list[0], true, "the long list scrolls");
    assert.ok(Number(sizes.list[1]) > 250, "the list keeps useful height");
    assert.ok(sizes.foot <= viewport.height);
  }
  await page.setViewportSize({ width: 1280, height: 720 });
});

/** The lowest contrast between any visible text and its background. */
function lowestContrast(): { ratio: number; text: string } {
  const luminance = (colour: string) => {
    const [r = 0, g = 0, b = 0] = (colour.match(/[\d.]+/g) ?? []).slice(0, 3).map((part) => {
      const value = Number(part) / 255;
      return value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  let lowest = { ratio: 21, text: "" };
  for (const element of document.querySelectorAll<HTMLElement>("body *")) {
    const own = [...element.childNodes].some((n) => n.nodeType === 3 && n.textContent?.trim());
    if (!own || element.getClientRects().length === 0) continue;
    let background = "rgb(242, 245, 248)";
    for (let current: HTMLElement | null = element; current; current = current.parentElement) {
      const colour = getComputedStyle(current).backgroundColor;
      if (colour !== "rgba(0, 0, 0, 0)") {
        background = colour;
        break;
      }
    }
    const pair = [luminance(getComputedStyle(element).color), luminance(background)];
    const ratio = (Math.max(...pair) + 0.05) / (Math.min(...pair) + 0.05);
    if (ratio < lowest.ratio) lowest = { ratio, text: element.textContent ?? "" };
  }
  return lowest;
}

test("keeps text contrast at WCAG AA and focus visible", async () => {
  const main = await page.evaluate(lowestContrast);
  assert.ok(main.ratio >= 4.5, `${main.ratio.toFixed(2)} for ${main.text}`);
  await page.locator("#open-repositories").click();
  await page.locator("#selected li").first().waitFor();
  const dialog = await page.evaluate(lowestContrast);
  assert.ok(dialog.ratio >= 4.5, `${dialog.ratio.toFixed(2)} for ${dialog.text}`);
  await page.keyboard.press("Escape");

  await page.keyboard.press("Tab");
  const outline = await page.evaluate(() => getComputedStyle(document.activeElement!).outlineStyle);
  assert.equal(outline, "solid");
});

test("changes the labels with the keyboard", async () => {
  await server.control({ action: "open", repository: REPOSITORY, title: "Triage this", labels: ["triage"], daysAgo: 1 });
  const attention = page.getByLabel("Needs Human Attention", { exact: true }).and(page.locator("input"));
  const open = async () => {
    await page.locator("#open-labels").focus();
    await page.keyboard.press("Enter");
  };
  await open();
  assert.equal(await attention.inputValue(), LABEL);
  assert.equal(await page.getByLabel("In Progress", { exact: true }).inputValue(), "in progress");
  assert.equal(await page.getByLabel("Available", { exact: true }).inputValue(), "ready");
  const contrast = await page.evaluate(lowestContrast);
  assert.ok(contrast.ratio >= 4.5, `${contrast.ratio.toFixed(2)} for ${contrast.text}`);

  await attention.fill(" ");
  await page.keyboard.press("Enter");
  await until(async () => (await text("#labels-error")).includes("1 to 50 characters"), "label error");
  await attention.fill("triage");
  await page.keyboard.press("Enter");
  await until(async () => (await value("attention")) === "1", "issues with the new label");
  assert.match(await text("#attention"), /Triage this[\s\S]*Reason: triage/);
  assert.equal(await page.evaluate(() => document.activeElement?.id), "open-labels");

  await open();
  assert.equal(await attention.inputValue(), "triage");
  await attention.fill(LABEL);
  await page.keyboard.press("Enter");
  await until(async () => (await value("attention")) === "42", "issues with the original label");
});

test("marks stale data, hides denied data and restores it", async () => {
  await server.control({ action: "fail", path: `${REPOSITORY}/issues` });
  await until(async () => (await text("#status")).includes("Stale"), "stale warning");
  assert.match(await text("#metric-available .flags"), /Stale/);
  assert.match(await text("#attention li >> nth=0"), /Stale: last known/);
  await server.control({ action: "recover" });

  await server.control({ action: "deny", repository: REPOSITORY });
  await until(async () => (await text("#status")).includes("Access denied"), "denied warning");
  assert.equal(await value("available"), "—");
  assert.equal(await page.locator("#attention li").count(), 0);
  assert.match(await text("#attention-empty"), /does not mean there are no issues/);

  await server.control({ action: "allow", repository: REPOSITORY });
  await until(async () => (await value("available")) === "2", "restored data");
});

test("removes a repository and its data, and reports no script errors", async () => {
  await page.locator("#open-repositories").click();
  await page.getByRole("button", { name: `Remove ${REPOSITORY}` }).click();
  await until(async () => (await page.locator("#attention li").count()) === 0, "removal");
  await until(async () => (await page.locator("#selected li").count()) === 0, "empty selection");
  await page.keyboard.press("Escape");
  assert.equal(await value("attention"), "—");
  assert.deepEqual(errors.filter((error) => !error.includes("status of 400")), []);
});
