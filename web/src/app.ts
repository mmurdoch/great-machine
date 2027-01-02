import {
  type AttentionIssue,
  type CapsuleName,
  type Dashboard,
  type Labels,
  type Repository,
  type VerifiedDashboard,
  capsuleFlags,
  describeRepository,
  describeWarnings,
  emptyListText,
  formatChange,
  formatRate,
  formatTime,
  formatValue,
  periodStart,
} from "./view.ts";

const POLL_MS = 2000;
const REQUEST_TIMEOUT_MS = 4000;
const LIST_LIMIT = 100;

interface Available {
  id: number;
  name: string;
  private: boolean;
  selected: boolean;
}

function byId<T extends HTMLElement = HTMLElement>(id: string): T {
  const element = document.getElementById(id);
  if (!element) throw new Error(`Missing element ${id}`);
  return element as T;
}

function node<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  text = "",
  className = "",
): HTMLElementTagNameMap[K] {
  const element = document.createElement(tag);
  element.textContent = text;
  element.className = className;
  return element;
}

const dialog = byId<HTMLDialogElement>("repositories");
const repositoryInput = byId<HTMLInputElement>("repository");
const search = byId<HTMLInputElement>("search");
const labelsDialog = byId<HTMLDialogElement>("labels");
const labelInputs: Record<keyof Labels, HTMLInputElement> = {
  needsHuman: byId<HTMLInputElement>("label-needs-human"),
  inProgress: byId<HTMLInputElement>("label-in-progress"),
  available: byId<HTMLInputElement>("label-available"),
};
const labelNames = Object.keys(labelInputs) as (keyof Labels)[];

let days = 30;
let latestRequest = 0;
let timer: number | undefined;
let lastResponseAt = 0;
let epoch: number | null = null;
let selected: Repository[] = [];
let available: Available[] | null = null;
let labels: Labels | null = null;
const signatures = new Map<HTMLElement, string>();

/** Rebuilds a list only when its content changes, keeping keyboard focus and scroll. */
function renderList(list: HTMLElement, signature: string, build: () => HTMLElement[]): void {
  if (signatures.get(list) === signature) return;
  signatures.set(list, signature);
  const focused = document.activeElement;
  const key = focused && list.contains(focused) ? (focused as HTMLElement).dataset["key"] : undefined;
  const scroll = list.scrollTop;
  list.replaceChildren(...build());
  list.scrollTop = scroll;
  if (key !== undefined) {
    const replacement = list.querySelector<HTMLElement>(`[data-key="${CSS.escape(key)}"]`);
    if (replacement) replacement.focus();
    else list.focus();
  }
}

function link(url: string, text: string, key: string): HTMLElement {
  if (!url.startsWith("https://github.com/")) return node("span", text);
  const anchor = node("a", text);
  anchor.href = url;
  anchor.target = "_blank";
  anchor.rel = "noopener noreferrer";
  anchor.dataset["key"] = key;
  return anchor;
}

function issueRow(issue: AttentionIssue): HTMLElement {
  const name = `${issue.repository}#${issue.number}`;
  const main = node("div", "", "row-main");
  const title = link(issue.url, issue.title, name);
  title.classList.add("issue-title");
  const stale = issue.stale ? " · Stale: last known" : "";
  main.append(
    title,
    node("small", `${name} · Reason: ${issue.reason}${stale}`),
  );

  const side = node("div", "", "row-side");
  const { status, blockers, detailsUnavailable } = issue.blocking;
  const labels = { blocked: "Blocked", unblocked: "Unblocked", unknown: "Blocking unknown" };
  side.append(node("span", labels[status], status === "blocked" ? "tag warn" : "tag"));
  for (const blocker of blockers) {
    const line = node("small", "by ");
    const target = `${blocker.repository}#${blocker.number}`;
    const anchor = link(blocker.url, target, `${name}>${target}`);
    anchor.title = blocker.title;
    line.append(anchor);
    side.append(line);
  }
  if (detailsUnavailable) side.append(node("small", "Blocker details unavailable"));

  const row = node("li", "", "row");
  row.append(main, side);
  return row;
}

function renderCapsules(dashboard: VerifiedDashboard | null): void {
  const names: CapsuleName[] = ["opened", "closed", "reopened", "backlog", "attention"];
  for (const name of names) {
    const card = byId(`metric-${name}`);
    const capsule = dashboard?.summary[name];
    const level = name === "backlog" || name === "attention";
    const detail = !capsule ? "" : level ? formatChange(capsule) : formatRate(capsule.perDay);
    const value = formatValue(capsule?.value ?? null);
    card.querySelector(".value")!.textContent = value;
    card.classList.toggle("long", value.length > 3);
    card.querySelector(".detail")!.textContent = detail;
    const flags =
      capsule && dashboard.repositories.length > 0
        ? capsuleFlags(capsule, dashboard.summary.stale)
        : [];
    card.querySelector(".flags")!.textContent = flags.join(" · ");
  }
}

function render(dashboard: Dashboard | null, problem = ""): void {
  const now = new Date();
  const verified = dashboard?.identity.verified ? (dashboard as VerifiedDashboard) : null;

  // A different account or application instance must not inherit anything on screen.
  if (epoch !== null && verified?.epoch !== epoch) {
    available = null;
    if (dialog.open) dialog.close();
    if (labelsDialog.open) labelsDialog.close();
  }
  epoch = verified?.epoch ?? null;
  selected = verified?.repositories ?? [];
  labels = verified?.labels ?? null;
  byId("open-labels").setAttribute("aria-disabled", String(labels === null));

  if (dashboard && !dashboard.identity.verified) {
    problem = dashboard.identity.problem ?? "Verifying the GitHub account…";
  }
  byId("account").textContent = verified ? `GitHub: ${verified.identity.login}` : "";

  const updates = selected.flatMap((r) => (r.lastSuccessAt === null ? [] : [r.lastSuccessAt]));
  byId("period-note").textContent =
    `Last ${days} calendar days · Today is partial` +
    (updates.length ? ` · Updated ${formatTime(Math.min(...updates), now)}` : "");

  const warnings = verified ? describeWarnings(verified, now) : problem;
  const status = byId("status");
  status.hidden = warnings === "";
  if (status.textContent !== warnings) status.textContent = warnings;

  renderCapsules(verified);

  const issues = verified?.attention ?? [];
  renderList(byId("attention"), JSON.stringify(issues), () => issues.map(issueRow));
  const empty = byId("attention-empty");
  empty.hidden = issues.length > 0;
  empty.textContent = verified ? emptyListText(verified) : "No data to show.";
  const hasData = selected.some((r) => r.status === "ok" || r.status === "stale");
  byId("attention-count").textContent = hasData
    ? `${issues.length} shown${verified?.summary.stale ? " · includes last known" : ""}`
    : "";

  renderDialog();
}

function renderDialog(): void {
  const now = new Date();
  renderList(
    byId("selected"),
    JSON.stringify(selected.map((r) => [r.id, r.name, describeRepository(r, now)])),
    () =>
      selected.map((repository) => {
        const row = node("li", "", "row");
        const main = node("div", "", "row-main");
        main.append(node("strong", repository.name), node("small", describeRepository(repository, now)));
        const remove = node("button", "Remove");
        remove.type = "button";
        remove.dataset["key"] = `remove-${repository.id}`;
        remove.setAttribute("aria-label", `Remove ${repository.name}`);
        remove.addEventListener("click", () => {
          repositoryInput.focus();
          void change("DELETE", `/api/repositories/${repository.id}`);
        });
        row.append(main, remove);
        return row;
      }),
  );
  byId("selected-empty").hidden = selected.length > 0;

  const chosen = new Set(selected.map((repository) => repository.id));
  const query = search.value.trim().toLowerCase();
  const matches = (available ?? []).filter((r) => r.name.toLowerCase().includes(query));
  byId("available-note").textContent =
    available === null
      ? "Loading your repositories…"
      : matches.length > LIST_LIMIT
        ? `Showing ${LIST_LIMIT} of ${matches.length}; search to narrow the list.`
        : matches.length === 0
          ? "No matching repositories."
          : "";
  const shown = matches.slice(0, LIST_LIMIT);
  renderList(
    byId("available"),
    JSON.stringify(shown.map((r) => [r.id, r.name, r.private, chosen.has(r.id)])),
    () =>
      shown.map((repository) => {
        const row = node("li", "", "row");
        const name = node("span", `${repository.name}${repository.private ? " (private)" : ""}`);
        const add = node("button", chosen.has(repository.id) ? "Selected" : "Add");
        add.type = "button";
        add.dataset["key"] = `add-${repository.id}`;
        add.setAttribute("aria-label", `${add.textContent} ${repository.name}`);
        add.setAttribute("aria-disabled", String(chosen.has(repository.id)));
        add.addEventListener("click", () => {
          if (add.getAttribute("aria-disabled") === "true") return;
          void change("POST", "/api/repositories", { repository: repository.name });
        });
        row.append(name, add);
        return row;
      }),
  );
}

async function request(path: string, init: RequestInit = {}): Promise<unknown> {
  const response = await fetch(path, { cache: "no-store", ...init });
  const body = (await response.json()) as { error?: string };
  if (!response.ok) throw new Error(body.error ?? `Request failed (${response.status})`);
  return body;
}

async function poll(): Promise<void> {
  window.clearTimeout(timer);
  const sequence = ++latestRequest;
  const path = `/api/dashboard?days=${days}&start=${periodStart(new Date(), days)}`;
  try {
    const body = await request(path, { signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS) });
    if (sequence !== latestRequest) return;
    lastResponseAt = Date.now();
    render(body as Dashboard);
  } catch {
    if (sequence !== latestRequest) return;
    // Without the application, access cannot be confirmed, so nothing stays visible.
    render(null, "The local application is not responding. Data is hidden until it does.");
  }
  timer = window.setTimeout(() => void poll(), POLL_MS);
}

async function send(
  method: "POST" | "PUT" | "DELETE",
  path: string,
  body?: object,
): Promise<void> {
  await request(path, {
    method,
    headers: { "x-great-machine": "1", "content-type": "application/json" },
    ...(body ? { body: JSON.stringify(body) } : {}),
  });
}

async function change(method: "POST" | "DELETE", path: string, body?: object): Promise<void> {
  const error = byId("dialog-error");
  error.textContent = "";
  try {
    await send(method, path, body);
    if (method === "POST") repositoryInput.value = "";
    await poll();
  } catch (failure) {
    error.textContent = failure instanceof Error ? failure.message : "The change failed.";
  }
}

async function saveLabels(): Promise<void> {
  const error = byId("labels-error");
  error.textContent = "";
  try {
    const entries = labelNames.map((name) => [name, labelInputs[name].value]);
    await send("PUT", "/api/labels", Object.fromEntries(entries));
    labelsDialog.close();
    await poll();
  } catch (failure) {
    error.textContent = failure instanceof Error ? failure.message : "The change failed.";
  }
}

async function loadAvailable(): Promise<void> {
  const requested = epoch;
  try {
    const repositories = (await request("/api/repositories/available")) as Available[];
    if (requested === epoch) available = repositories;
    renderDialog();
  } catch (failure) {
    available = [];
    renderDialog();
    byId("available-note").textContent =
      failure instanceof Error ? failure.message : "Your repositories could not be listed.";
  }
}

for (const button of document.querySelectorAll<HTMLButtonElement>("[data-days]")) {
  button.addEventListener("click", () => {
    days = Number(button.dataset["days"]);
    for (const other of document.querySelectorAll<HTMLButtonElement>("[data-days]")) {
      other.setAttribute("aria-pressed", String(other === button));
    }
    // Figures for the previous period must not appear under the new label.
    renderCapsules(null);
    void poll();
  });
}
byId("open-repositories").addEventListener("click", () => {
  byId("dialog-error").textContent = "";
  available = null;
  search.value = "";
  dialog.showModal();
  renderDialog();
  void loadAvailable();
});
byId("close-repositories").addEventListener("click", () => dialog.close());
byId("open-labels").addEventListener("click", () => {
  if (!labels) return;
  byId("labels-error").textContent = "";
  for (const name of labelNames) labelInputs[name].value = labels[name];
  labelsDialog.showModal();
});
byId("close-labels").addEventListener("click", () => labelsDialog.close());
byId<HTMLFormElement>("labels-form").addEventListener("submit", (event) => {
  event.preventDefault();
  void saveLabels();
});
byId<HTMLFormElement>("add-form").addEventListener("submit", (event) => {
  event.preventDefault();
  void change("POST", "/api/repositories", { repository: repositoryInput.value });
});
search.addEventListener("input", renderDialog);
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState !== "visible") return;
  // Background tabs are throttled, so what is on screen may no longer be authorized.
  if (Date.now() - lastResponseAt > 2 * POLL_MS) render(null, "Refreshing…");
  void poll();
});

void poll();
