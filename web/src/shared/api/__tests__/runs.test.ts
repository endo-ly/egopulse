import { beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({ apiFetch: vi.fn() }));

vi.mock("../client", () => ({ apiFetch: mocks.apiFetch }));

import { fetchPulseRuns } from "../pulse";
import { fetchSleepRuns } from "../sleep";

describe.each([
  ["fetchPulseRuns", fetchPulseRuns],
  ["fetchSleepRuns", fetchSleepRuns],
])("%s", (_name, fetchRuns) => {
  beforeEach(() => {
    mocks.apiFetch.mockReset();
    mocks.apiFetch.mockResolvedValue({ ok: true, runs: [], has_more: false });
  });

  const requestedParams = () =>
    new URL(mocks.apiFetch.mock.calls[0][0] as string, "http://localhost").searchParams;

  it("leaves the page size to the server unless one is given", async () => {
    // Act
    await fetchRuns("lyre", "token");

    // Assert
    expect([...requestedParams()]).toEqual([["agent_id", "lyre"]]);
  });

  it("sends an explicit page size along with the cursor", async () => {
    // Act
    await fetchRuns("lyre", "token", { limit: 5, before: "2026-07-04T03:00:00Z|run-1" });

    // Assert
    expect(requestedParams().get("limit")).toBe("5");
    expect(requestedParams().get("before")).toBe("2026-07-04T03:00:00Z|run-1");
  });
});
