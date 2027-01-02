// Freshness and rate-limit measurement: two browser sessions, five repositories of 100
// issues, against controlled GitHub responses. Writes docs/workload-measurement.md.
import { execFileSync } from "node:child_process";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";

import { type Page, chromium } from "playwright-core";

import { startServer } from "./controlled-server.ts";

const LABEL = "needs human";
const REPOSITORIES = 5;
const ISSUES = 100;
const KINDS = ["open", "close", "reopen", "unlabel", "label", "open in progress", "close"] as const;
const LIMIT_MS = 60_000;
const RETRY_AFTER_S = 45;

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
const seconds = (ms: number) => (ms / 1000).toFixed(1);

// The application keeps its database on disk, as in normal use.
const data = await mkdtemp(path.join(os.tmpdir(), "great-machine-measure-"));
const server = await startServer("release", [
  "--repositories", String(REPOSITORIES),
  "--issues", String(ISSUES),
  "--data-dir", data,
]);
const browser = await chromium.launch({ channel: "chrome" });
const errors: string[] = [];
const pages: Page[] = [];
for (const viewport of [{ width: 1280, height: 720 }, { width: 1920, height: 1080 }]) {
  const context = await browser.newContext({ viewport });
  const page = await context.newPage();
  page.on("pageerror", (error) => errors.push(error.message));
  await page.goto(server.app);
  pages.push(page);
}

const snapshot = (page: Page) =>
  page.evaluate(() => ({
    inProgress: document.querySelector("#metric-inProgress .value")!.textContent!,
    status: document.querySelector("#status")!.textContent!,
    listed: document.querySelectorAll("#attention li").length,
  }));

// Wait for every repository's current data and history.
for (const page of pages) {
  await page.waitForFunction(
    () =>
      document.querySelector("#metric-inProgress .value")!.textContent !== "—" &&
      document.querySelector<HTMLElement>("#status")!.hidden &&
      !document.querySelector("#metric-attention .detail")!.textContent!.startsWith("Change unknown"),
    undefined,
    { timeout: LIMIT_MS, polling: 100 },
  );
}
const initial = await snapshot(pages[0]!);

interface Expectation {
  title?: string;
  present?: boolean;
  inProgress?: string;
}

async function observe(page: Page, expected: Expectation, since: number): Promise<number | null> {
  try {
    await page.waitForFunction(
      ({ title, present, inProgress }: Expectation) => {
        if (inProgress !== undefined) {
          return document.querySelector("#metric-inProgress .value")!.textContent === inProgress;
        }
        const titles = [...document.querySelectorAll("#attention .issue-title")];
        return titles.some((element) => element.textContent === title) === present;
      },
      expected,
      { timeout: LIMIT_MS, polling: 50 },
    );
    return Date.now() - since;
  } catch {
    return null;
  }
}

interface Result {
  change: string;
  repository: string;
  sessions: (number | null)[];
}

const results: Result[] = [];
const numbers = new Map<string, number>();
const before = await server.control({ action: "stats" });
const began = Date.now();

for (const [step, kind] of KINDS.entries()) {
  for (let index = 1; index <= REPOSITORIES; index += 1) {
    const repository = `acme/repo-${index}`;
    const title = `Measured question ${index}`;
    // Spread injections across the polling cycle.
    await sleep(Math.random() * 5000);
    const inProgress = Number((await snapshot(pages[0]!)).inProgress);
    const expected: Expectation =
      kind === "open in progress"
        ? { inProgress: String(inProgress + 1) }
        : { title, present: ["open", "reopen", "label"].includes(kind) };

    const since = Date.now();
    const reply = await server.control({
      action: kind === "open in progress" ? "open" : kind,
      repository,
      number: numbers.get(repository),
      title: kind === "open" ? title : `Measured other ${index}-${step}`,
      labels: kind === "open" ? [LABEL] : kind === "open in progress" ? ["in progress"] : [],
      label: LABEL,
    });
    if (kind === "open") numbers.set(repository, reply["number"]!);
    const sessions = await Promise.all(pages.map((page) => observe(page, expected, since)));
    results.push({ change: kind, repository, sessions });
    console.log(`${results.length} ${kind} ${repository}: ${sessions.join(" / ")} ms`);
  }
}
const elapsed = Date.now() - began;
const after = await server.control({ action: "stats" });

// Rate limit: expect a warning, then all data hidden, then recovery without a retry storm.
const limited = Date.now();
await server.control({ action: "rate_limit", seconds: RETRY_AFTER_S });
const timeline = pages.map(() => ({
  warned: null as number | null,
  stale: null as number | null,
  hidden: null as number | null,
  recovered: null as number | null,
}));
let cleared: number | null = null;
while (Date.now() - limited < 180_000 && timeline.some((entry) => entry.recovered === null)) {
  if (cleared === null && Date.now() - limited > 40_000) {
    await server.control({ action: "rate_limit" });
    cleared = Date.now() - limited;
  }
  for (const [index, page] of pages.entries()) {
    const now = await snapshot(page);
    const entry = timeline[index]!;
    const at = Date.now() - limited;
    if (now.status !== "") entry.warned ??= at;
    if (now.status.includes("Stale")) entry.stale ??= at;
    if (now.inProgress === "—" && now.listed === 0) entry.hidden ??= at;
    if (entry.hidden !== null && now.status === "" && now.listed > 0) entry.recovered ??= at;
  }
  await sleep(250);
}
const finished = await server.control({ action: "stats" });

const version = browser.version();
await browser.close();
await server.stop();
await rm(data, { recursive: true, force: true });

const percentile = (sorted: number[], p: number) =>
  sorted[Math.min(sorted.length - 1, Math.ceil((p / 100) * sorted.length) - 1)]!;

function distribution(name: string, values: (number | null)[]): string {
  const seen = values.filter((value): value is number => value !== null).sort((a, b) => a - b);
  const mean = seen.reduce((sum, value) => sum + value, 0) / seen.length;
  const within = seen.filter((value) => value <= 10_000).length;
  const cells = [seen[0]!, percentile(seen, 50), mean, percentile(seen, 90), percentile(seen, 95), seen.at(-1)!];
  return `| ${name} | ${values.length} | ${values.length - seen.length} | ${cells.map(seconds).join(" | ")} | ${within}/${values.length} (${((100 * within) / values.length).toFixed(0)}%) |`;
}

const both = results.map((result) =>
  result.sessions.some((value) => value === null) ? null : Math.max(...(result.sessions as number[])),
);
const buckets = [0, 2, 4, 6, 8, 10, Infinity].slice(0, -1).map((from, index, all) => {
  const to = all[index + 1] ?? Infinity;
  const count = both.filter((v) => v !== null && v >= from * 1000 && v < to * 1000).length;
  return `| ${to === Infinity ? `${from} s or more` : `${from}–${to} s`} | ${count} |`;
});
const failures = results.filter((result) => result.sessions.includes(null));
const limitFailed = timeline.some((entry) => entry.hidden === null || entry.recovered === null);
const shown = (value: number | null) => (value === null ? "not observed" : `${seconds(value)} s`);
const full = after["fullResponses"]! - before["fullResponses"]!;
const conditional = after["notModified"]! - before["notModified"]!;

const report = `# Workload and freshness measurement

Generated by \`npm run measure\` on ${new Date().toISOString()}. GitHub responses are
controlled by a local simulation, so these figures exclude real GitHub latency and
propagation. The 10-second display figure is a target, not a release gate.

## Environment

- ${os.version()} ${os.release()} (${os.arch()})
- ${os.cpus()[0]!.model.trim()}, ${os.cpus().length} logical processors, ${Math.round(os.totalmem() / 2 ** 30)} GiB
- Chrome ${version} (headless), Node ${process.version}, ${execFileSync("rustc", ["--version"]).toString().trim()}
- Release build of the application with default timings

## Workload

Two browser sessions (1280 x 720 and 1920 x 1080), ${REPOSITORIES} selected repositories with ${ISSUES} issues
each, and ${results.length} injected changes spread evenly across the repositories. Change kinds:
${[...new Set(KINDS)].join(", ")}. Initially in progress: ${initial.inProgress}; ${initial.listed} issues listed.
Each injection was delayed by a random 0–5 s.

## Time from change to display

| Seconds | Changes | Not displayed | Min | Median | Mean | p90 | p95 | Max | Within 10 s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
${distribution("Session 1", results.map((r) => r.sessions[0]!))}
${distribution("Session 2", results.map((r) => r.sessions[1]!))}
${distribution("Both sessions", both)}

| Both sessions displayed after | Changes |
| --- | --- |
${buckets.join("\n")}

Failures (not displayed within ${seconds(LIMIT_MS)} s): ${failures.length === 0 ? "none" : failures.map((f) => `${f.change} in ${f.repository}`).join("; ")}.
Script errors: ${errors.length === 0 ? "none" : errors.join("; ")}.

## GitHub request volume

Over ${seconds(elapsed)} s of the change phase the simulation served ${full} full responses and
${conditional} \`304 Not Modified\` responses (${((100 * conditional) / (full + conditional)).toFixed(0)}% conditional). Only full responses count against
GitHub's primary limit: about ${Math.round((full / elapsed) * 3_600_000)} per hour at this change rate, against 5,000.
Conditional requests still count towards GitHub's secondary limits: about
${Math.round(((full + conditional) / elapsed) * 60_000)} requests per minute in total. Real GitHub behaviour may differ.

## Simulated rate limit

Every request returned \`403\` with \`Retry-After: ${RETRY_AFTER_S}\` from time 0 until ${shown(cleared)}.

| Session | First warning | Stale shown | All data hidden | Recovered |
| --- | --- | --- | --- | --- |
${timeline.map((t, i) => `| ${i + 1} | ${shown(t.warned)} | ${shown(t.stale)} | ${shown(t.hidden)} | ${shown(t.recovered)} |`).join("\n")}

Rate-limited requests received: ${finished["rateLimited"]! - after["rateLimited"]!}. A small number shows that the application backed off
instead of retrying continuously.
`;

await mkdir("docs", { recursive: true });
await writeFile("docs/workload-measurement.md", report);
console.log(report);
if (failures.length > 0 || limitFailed || errors.length > 0) process.exitCode = 1;
