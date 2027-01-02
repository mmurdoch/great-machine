export type RepositoryStatus = "loading" | "ok" | "stale" | "denied" | "unconfirmed";

export interface Repository {
  id: number;
  name: string;
  status: RepositoryStatus;
  detail: string | null;
  historyComplete: boolean;
  historyUnavailable: boolean;
  lastSuccessAt: number | null;
}

export interface Capsule {
  value: number | null;
  complete: boolean;
  perDay?: number | null;
  change?: number | null;
  changeNote?: string | null;
}

export type CapsuleName = "opened" | "closed" | "reopened" | "backlog" | "attention";

export interface Blocker {
  repository: string;
  number: number;
  title: string;
  url: string;
}

export interface AttentionIssue {
  repository: string;
  number: number;
  title: string;
  url: string;
  reason: string;
  stale: boolean;
  blocking: {
    status: "blocked" | "unblocked" | "unknown";
    blockers: Blocker[];
    detailsUnavailable: boolean;
  };
}

export interface Labels {
  needsHuman: string;
  inProgress: string;
  available: string;
}

export interface VerifiedDashboard {
  epoch: number;
  identity: { verified: true; login: string };
  labels: Labels;
  repositories: Repository[];
  summary: Record<CapsuleName, Capsule> & { stale: boolean; excluded: string[] };
  attention: AttentionIssue[];
}

export type Dashboard =
  | VerifiedDashboard
  | { epoch: number; identity: { verified: false; problem: string | null } };

/** Local midnight at the start of the first of `days` calendar dates ending today. */
export function periodStart(now: Date, days: number): number {
  return new Date(now.getFullYear(), now.getMonth(), now.getDate() - (days - 1)).getTime();
}

export function formatValue(value: number | null): string {
  return value === null ? "—" : value.toLocaleString("en-GB");
}

export function formatRate(perDay: number | null | undefined): string {
  return perDay === null || perDay === undefined ? "Rate unknown" : `${perDay.toFixed(1)} per day`;
}

export function formatChange(capsule: Capsule): string {
  if (capsule.change === null || capsule.change === undefined) {
    return `Change unknown: ${capsule.changeNote ?? "history is incomplete"}`;
  }
  const signed = new Intl.NumberFormat("en-GB", { signDisplay: "exceptZero" }).format(capsule.change);
  return `${signed} since period start`;
}

export function formatTime(at: number, now: Date): string {
  const time = new Date(at);
  return time.toDateString() === now.toDateString()
    ? time.toLocaleTimeString("en-GB")
    : time.toLocaleString("en-GB");
}

export function capsuleFlags(capsule: Capsule, stale: boolean): string[] {
  const flags: string[] = [];
  if (!capsule.complete) flags.push("Incomplete");
  if (stale && capsule.value !== null) flags.push("Stale");
  return flags;
}

const statusText: Record<RepositoryStatus, string> = {
  ok: "Up to date",
  loading: "Loading",
  stale: "Stale: last-known data",
  denied: "Access denied: data hidden",
  unconfirmed: "Access unconfirmed: data hidden",
};

export function describeRepository(repository: Repository, now: Date): string {
  const parts = [statusText[repository.status]];
  if (repository.detail) parts.push(repository.detail);
  if (repository.lastSuccessAt !== null) {
    parts.push(`last updated ${formatTime(repository.lastSuccessAt, now)}`);
  }
  if (repository.historyUnavailable) parts.push("history cannot be fully loaded");
  else if (["ok", "stale"].includes(repository.status) && !repository.historyComplete) {
    parts.push("history loading");
  }
  return parts.join(" · ");
}

/** The warning shown when figures are stale, incomplete or exclude repositories. */
export function describeWarnings(dashboard: VerifiedDashboard, now: Date): string {
  const sentences: string[] = [];
  const named = (status: RepositoryStatus) =>
    dashboard.repositories.filter((repository) => repository.status === status);
  for (const status of ["denied", "unconfirmed", "loading"] as const) {
    const repositories = named(status);
    if (repositories.length > 0) {
      const names = repositories.map((repository) => repository.name).join(", ");
      sentences.push(`${statusText[status]} for ${names}; excluded from totals.`);
    }
  }
  const stale = named("stale").map((repository) =>
    repository.lastSuccessAt === null
      ? repository.name
      : `${repository.name} (last updated ${formatTime(repository.lastSuccessAt, now)})`,
  );
  if (stale.length > 0) sentences.push(`Stale, showing last-known data: ${stale.join(", ")}.`);
  const historyLoading = dashboard.repositories.filter(
    (repository) =>
      ["ok", "stale"].includes(repository.status) &&
      !repository.historyComplete &&
      !repository.historyUnavailable,
  );
  if (historyLoading.length > 0) {
    sentences.push(`History is still loading for ${historyLoading.map((r) => r.name).join(", ")}.`);
  }
  return sentences.join(" ");
}

export function emptyListText(dashboard: VerifiedDashboard): string {
  const { repositories } = dashboard;
  if (repositories.length === 0) {
    return "No repositories selected. Choose Repositories... to add one.";
  }
  const shown = repositories.filter((r) => r.status === "ok" || r.status === "stale");
  if (shown.length === 0) {
    return repositories.some((r) => r.status === "loading")
      ? "Loading issues from GitHub…"
      : "No accessible repository data. This does not mean there are no issues.";
  }
  return shown.length === repositories.length
    ? "No issues need human attention."
    : "None in the repositories shown; other repositories are excluded.";
}
