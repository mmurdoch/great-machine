import assert from "node:assert/strict";
import { test } from "node:test";

import {
  type VerifiedDashboard,
  capsuleFlags,
  describeWarnings,
  emptyListText,
  formatChange,
  formatRate,
  formatValue,
  periodStart,
} from "../src/view.ts";

// Fixed so that the daylight-saving cases mean the same on every machine.
process.env["TZ"] = "Europe/London";

test("a period starts at local midnight, including across daylight-saving changes", () => {
  // The clocks went forward on 29 March 2026 and back on 25 October 2026.
  assert.equal(periodStart(new Date("2026-04-02T12:00:00+01:00"), 7), Date.parse("2026-03-27T00:00:00Z"));
  assert.equal(periodStart(new Date("2026-10-27T00:30:00Z"), 7), Date.parse("2026-10-21T00:00:00+01:00"));
  assert.equal(periodStart(new Date("2027-01-01T23:59:00Z"), 30), Date.parse("2026-12-03T00:00:00Z"));
});

test("unknown values are never shown as zero", () => {
  assert.equal(formatValue(null), "—");
  assert.equal(formatValue(0), "0");
  assert.equal(formatRate(null), "Rate unknown");
  assert.equal(formatChange({ value: 3, complete: true, change: null, changeNote: "history is still loading" }),
    "Change unknown: history is still loading");
  assert.equal(formatChange({ value: 3, complete: true, change: 2 }), "+2 since period start");
  assert.equal(formatChange({ value: 3, complete: true, change: -2 }), "-2 since period start");
  assert.equal(formatChange({ value: 3, complete: true, change: 0 }), "0 since period start");
});

const dashboard = (statuses: VerifiedDashboard["repositories"][number]["status"][]) =>
  ({
    repositories: statuses.map((status, index) => ({
      id: index,
      name: `acme/${status}`,
      status,
      detail: null,
      historyComplete: true,
      historyUnavailable: false,
      lastSuccessAt: null,
    })),
  }) as unknown as VerifiedDashboard;

test("incomplete, excluded and stale data are each stated in words", () => {
  const warnings = describeWarnings(dashboard(["ok", "denied", "stale"]), new Date());
  assert.match(warnings, /Access denied: data hidden for acme\/denied; excluded from totals\./);
  assert.match(warnings, /Stale, showing last-known data: acme\/stale\./);
  assert.equal(describeWarnings(dashboard(["ok"]), new Date()), "");
  assert.deepEqual(capsuleFlags({ value: 2, complete: false }, true), ["Incomplete", "Stale"]);
});

test("an empty list distinguishes no issues from no data", () => {
  assert.equal(emptyListText(dashboard(["ok"])), "No issues need human attention.");
  assert.match(emptyListText(dashboard(["denied"])), /does not mean there are no issues/);
  assert.match(emptyListText(dashboard(["loading"])), /Loading/);
  assert.match(emptyListText(dashboard(["ok", "unconfirmed"])), /excluded/);
  assert.match(emptyListText(dashboard([])), /No repositories selected/);
});
