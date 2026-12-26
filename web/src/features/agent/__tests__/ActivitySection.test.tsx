import { afterEach, describe, it, expect, vi } from "vitest";
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";
import { AgentPanel } from "../AgentPanel";
import { AGENT_ACTIVITY, type AgentView } from "../../../app/router";
import type {
  AgentPulse,
  PulseIntention,
  PulseRun,
  PulseRunDetail,
  SessionEntry,
  SleepOutlook,
  SleepRun,
} from "../../../shared/api/types";

/** An instant `hours` before now, as ISO. */
function hoursAgo(hours: number): string {
  return new Date(Date.now() - hours * 3_600_000).toISOString();
}

function pulseRun(id: string, intentionId: string, hours: number, overrides: Partial<PulseRun> = {}): PulseRun {
  return {
    id,
    agent_id: "lyre",
    intention_id: intentionId,
    status: "success",
    started_at: hoursAgo(hours),
    finished_at: null,
    output_kind: "notify",
    output_text: "**Two** meetings today.",
    error_message: null,
    ...overrides,
  };
}

function sleepRun(id: string, hours: number, overrides: Partial<SleepRun> = {}): SleepRun {
  return {
    id,
    agent_id: "lyre",
    status: "success",
    trigger: "scheduled",
    started_at: hoursAgo(hours),
    finished_at: null,
    source_chats_json: "[]",
    source_digest_md: null,
    input_tokens: 0,
    output_tokens: 0,
    total_tokens: 0,
    error_message: null,
    session_count: 0,
    changed_memory: ["episodic", "semantic"],
    ...overrides,
  };
}

function intention(overrides: Partial<PulseIntention>): PulseIntention {
  return {
    id: "morning",
    enabled: true,
    schedule: { kind: "daily", at: "09:00" },
    attention: "Check the calendar.",
    delivery: null,
    target: { channel: "discord", session_key: "chat:7" },
    next: { state: "scheduled", at: new Date(Date.now() + 2 * 3_600_000).toISOString() },
    recent_runs: [],
    ...overrides,
  };
}

const PULSE: AgentPulse = {
  enabled: true,
  error: null,
  timezone: "Asia/Tokyo",
  default_delivery: { channel: "discord", external_chat_id: "123" },
  intentions: [
    intention({}),
    intention({
      id: "evening",
      attention: "Wrap up the day.",
      delivery: { channel: "telegram", external_chat_id: "987" },
      target: null,
      next: { state: "scheduled", at: new Date(Date.now() + 5 * 3_600_000).toISOString() },
      recent_runs: [{ id: "evening-fail", status: "failed", output_kind: null, started_at: hoursAgo(1) }],
    }),
  ],
};

const OUTLOOK: SleepOutlook = {
  scheduler_enabled: true,
  targeted: true,
  next_check_at: new Date(Date.now() + 3 * 3_600_000).toISOString(),
  pending_messages: 41,
  threshold: 64,
};

const SESSIONS: SessionEntry[] = [
  {
    session_key: "chat:7",
    chat_id: 7,
    name: "Team chat",
    channel: "discord",
    agent_id: "lyre",
    last_message_preview: "",
    last_message_time: 0,
    archived: false,
    pinned: false,
  },
];

interface Api {
  pulse?: AgentPulse;
  outlook?: SleepOutlook;
  pulseRuns?: PulseRun[];
  sleepRuns?: SleepRun[];
  pulseDetails?: Record<string, PulseRunDetail>;
}

/** One page of runs, as the listings serve it, keyed the same way they order. */
function pageOf<T extends { id: string; status: string; started_at: string }>(runs: T[], url: URL) {
  const statuses = url.searchParams.get("status")?.split(",") ?? null;
  const before = url.searchParams.get("before");
  const [beforeAt, beforeId] = before === null ? [] : before.split("|");
  const limit = Number(url.searchParams.get("limit") ?? "20");
  const matching = runs
    .filter((run) => statuses === null || statuses.includes(run.status))
    .filter(
      (run) =>
        beforeAt === undefined ||
        run.started_at < beforeAt ||
        (run.started_at === beforeAt && run.id < beforeId),
    );
  return { runs: matching.slice(0, limit), has_more: matching.length > limit };
}

/** Serves the Schedule APIs from fixtures and records requested URLs. */
function stubApi({
  pulse = PULSE,
  outlook = OUTLOOK,
  pulseRuns = [],
  sleepRuns = [],
  pulseDetails = {},
}: Api) {
  const requested: URL[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn().mockImplementation((input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost");
      requested.push(url);
      let body: unknown;
      if (url.pathname.endsWith("/pulse")) body = { ok: true, pulse };
      else if (url.pathname.endsWith("/sleep/next")) body = { ok: true, outlook };
      else if (url.pathname.endsWith("/memory")) body = { ok: true, memory: { episodic: "", semantic: "" } };
      else if (url.pathname.endsWith("/memory/history")) body = { ok: true, changes: [] };
      else if (url.pathname === "/api/pulse/runs") body = { ok: true, ...pageOf(pulseRuns, url) };
      else if (url.pathname === "/api/sleep/runs") body = { ok: true, ...pageOf(sleepRuns, url) };
      else if (url.pathname.startsWith("/api/pulse/runs/")) {
        body = { ok: true, run: pulseDetails[url.pathname.split("/").pop()!] };
      }
      return Promise.resolve({ ok: true, json: () => Promise.resolve(body) });
    }),
  );
  return requested;
}

function renderPanel(
  authToken: string,
  view: AgentView = AGENT_ACTIVITY,
  sessions: readonly SessionEntry[] = SESSIONS,
) {
  const onChangeView = vi.fn();
  const onOpenSession = vi.fn();
  const utils = render(
    <AgentPanel
      agentId="lyre"
      authToken={authToken}
      view={view}
      avatarUrl={undefined}
      sessions={[...sessions]}
      onChangeView={onChangeView}
      onOpenSession={onOpenSession}
      onAvatarChanged={vi.fn()}
    />,
  );
  return { ...utils, onChangeView, onOpenSession };
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("ActivitySection and PulseSection in AgentPanel", () => {
  it("lists_upcoming_firings_soonest_first_with_where_they_go", async () => {
    // Arrange
    stubApi({});

    // Act
    const { findByRole } = renderPanel("t-upcoming");

    // Assert
    const upcoming = await findByRole("region", { name: "Upcoming" });
    await waitFor(() => {
      expect(upcoming.querySelectorAll(".timeline-row")).toHaveLength(3);
    });
    const rows = Array.from(upcoming.querySelectorAll(".timeline-row"));
    // Intentions are named by id; the attention is read in the Pulse section.
    expect(rows.map((row) => row.querySelector(".timeline-title")!.textContent)).toEqual([
      "morning",
      "Sleep",
      "evening",
    ]);
    expect(rows[0].textContent).toContain("Every day 09:00 → Discord · Team chat");
    expect(rows[1].textContent).toContain("Likely to skip");
    expect(rows[1].textContent).toContain("41 of 65 new messages");
    expect(rows[2].textContent).toContain("Not deliverable");
  });

  it("merges_both_histories_by_day_and_collapses_quiet_runs_until_asked", async () => {
    // Keep the fixture runs inside one local day even when CI runs near midnight.
    vi.spyOn(Date, "now").mockReturnValue(new Date(2026, 10, 1, 12, 0, 0).getTime());
    // Arrange
    stubApi({
      pulseRuns: [
        pulseRun("notify", "morning", 0.2),
        pulseRun("silent", "morning", 0.4, { output_kind: "silent", output_text: "PULSE_OK" }),
      ],
      sleepRuns: [sleepRun("skip", 0.6, { status: "skipped", changed_memory: [], error_message: "only 3" })],
    });
    const { getByRole } = renderPanel("t-history");
    const history = getByRole("region", { name: "History" });
    await waitFor(() => {
      expect(history.querySelector(".timeline-row-quiet")).toBeTruthy();
    });

    // Act
    fireEvent.click(history.querySelector(".timeline-row-quiet")!);

    // Assert
    const rows = Array.from(history.querySelectorAll(".timeline-row"));
    expect(rows.map((row) => row.querySelector(".outcome")!.textContent)).toEqual([
      "Notified",
      "Silent",
      "Skipped",
    ]);
    expect(rows[0].textContent).toContain("Two meetings today.");
    expect(rows[2].textContent).toContain("only 3");
  });

  it("pages_back_through_the_history_without_gaps_or_duplicates", async () => {
    // Arrange: 45 runs, so the newest page of 20 leaves two older pages.
    const runs = Array.from({ length: 45 }, (_, index) =>
      pulseRun(`run-${String(index).padStart(2, "0")}`, "morning", index + 1),
    );
    const requested = stubApi({ pulseRuns: runs });
    const { getByRole, findByRole, queryByRole } = renderPanel("t-paging");
    const history = getByRole("region", { name: "History" });
    const stamps = () =>
      Array.from(history.querySelectorAll(".timeline-row time")).map((el) => el.getAttribute("datetime"));
    await waitFor(() => {
      expect(stamps()).toHaveLength(20);
    });

    // Act: page back twice, until the history runs out.
    fireEvent.click(await findByRole("button", { name: "Load earlier" }));
    await waitFor(() => {
      expect(stamps()).toHaveLength(40);
    });
    fireEvent.click(await findByRole("button", { name: "Load earlier" }));

    // Assert: every run shows up exactly once and the button goes away.
    await waitFor(() => {
      expect(stamps()).toHaveLength(45);
    });
    expect(new Set(stamps()).size).toBe(45);
    expect(queryByRole("button", { name: "Load earlier" })).toBeNull();

    // Assert: paused banner is visible while paged and Back to latest immediately refreshes the live head.
    const pausedBar = await findByRole("status");
    expect(pausedBar.textContent).toContain("Live updates paused");
    const pulseRequestsBefore = requested.filter((url) => url.pathname === "/api/pulse/runs").length;
    const sleepRequestsBefore = requested.filter((url) => url.pathname === "/api/sleep/runs").length;
    fireEvent.click(within(pausedBar).getByRole("button", { name: "Back to latest" }));
    await waitFor(() => {
      expect(stamps()).toHaveLength(20);
      expect(requested.filter((url) => url.pathname === "/api/pulse/runs").length).toBeGreaterThan(pulseRequestsBefore);
      expect(requested.filter((url) => url.pathname === "/api/sleep/runs").length).toBeGreaterThan(sleepRequestsBefore);
    });
  });

  it("filters_history_by_pulse_sleep_and_issues", async () => {
    // Arrange
    vi.spyOn(Date, "now").mockReturnValue(new Date(2026, 10, 1, 12, 0, 0).getTime());
    stubApi({
      pulseRuns: [
        pulseRun("p-ok", "morning", 0.2),
        pulseRun("p-fail", "morning", 0.3, { status: "failed", output_kind: null, error_message: "boom" }),
      ],
      sleepRuns: [sleepRun("s-ok", 0.4)],
    });
    const { getByRole } = renderPanel("t-history-filter");
    const history = getByRole("region", { name: "History" });
    await waitFor(() => expect(history.querySelectorAll(".timeline-row")).toHaveLength(3));
    const filters = within(history).getByRole("group", { name: "History filter" });

    // Act / Assert: Pulse only
    fireEvent.click(within(filters).getByRole("button", { name: "Pulse" }));
    expect(history.querySelectorAll(".timeline-row")).toHaveLength(2);

    // Act / Assert: Sleep only
    fireEvent.click(within(filters).getByRole("button", { name: "Sleep" }));
    expect(history.querySelectorAll(".timeline-row")).toHaveLength(1);
    expect(history.textContent).toContain("Sleep");

    // Act / Assert: Issues only
    fireEvent.click(within(filters).getByRole("button", { name: "Issues" }));
    expect(history.querySelectorAll(".timeline-row")).toHaveLength(1);
    expect(history.textContent).toContain("boom");
  });

  it("opens_a_run_beside_the_timeline_and_closes_it_again", async () => {
    // Arrange
    const run = pulseRun("notify", "morning", 0.2);
    const detail: PulseRunDetail = {
      ...run,
      attention_snapshot: "Check the calendar.",
      delivery: { channel: "discord", external_chat_id: "discord:1", session_key: "chat:7" },
    };
    stubApi({ pulseRuns: [run], pulseDetails: { notify: detail } });
    const view: AgentView = { section: "activity", run: { kind: "pulse", id: "notify" } };
    const { getByRole, onChangeView, onOpenSession } = renderPanel("t-detail", view);
    const pane = getByRole("complementary", { name: "Pulse run" });
    await waitFor(() => {
      expect(pane.querySelector(".message-card strong")?.textContent).toBe("Two");
    });

    // Act
    fireEvent.click(within(pane).getByRole("button", { name: "Open in Chat" }));
    fireEvent.click(within(pane).getByRole("button", { name: "Close" }));

    // Assert
    // The title is a way back to the intention, so it carries a glyph too.
    expect(pane.querySelector(".title-link")!.textContent).toContain("morning");
    expect(pane.textContent).toContain("Sent to Discord · Team chat");
    expect(onOpenSession).toHaveBeenCalledWith("chat:7");
    expect(onChangeView).toHaveBeenLastCalledWith({ section: "activity", run: null });
    const openRow = getByRole("region", { name: "History" }).querySelector("[aria-current]");
    expect(openRow).toBeTruthy();
  });

  it("flags_routines_whose_latest_run_went_wrong", async () => {
    // Arrange
    stubApi({ sleepRuns: [sleepRun("sleep-fail", 2, { status: "failed", changed_memory: [] })] });
    const { findByRole, onChangeView } = renderPanel("t-problems");
    const alert = await findByRole("alert");
    await waitFor(() => {
      expect(alert.querySelectorAll("li")).toHaveLength(2);
    });

    // Act
    fireEvent.click(within(alert.querySelectorAll("li")[0] as HTMLElement).getByRole("button", { name: "View" }));

    // Assert
    const items = Array.from(alert.querySelectorAll("li")).map((item) => item.textContent);
    expect(items[0]).toContain("evening failed on its last firing");
    expect(items[1]).toContain("Sleep failed on its last run");
    expect(onChangeView).toHaveBeenCalledWith({ section: "activity", run: { kind: "pulse", id: "evening-fail" } });
  });

  it("keeps_upcoming_to_what_comes_next", async () => {
    // Arrange
    stubApi({});

    // Act
    const { findByRole } = renderPanel("t-upcoming-static");

    // Assert
    const upcoming = await findByRole("region", { name: "Upcoming" });
    await waitFor(() => {
      expect(upcoming.querySelectorAll(".timeline-row")).toHaveLength(3);
    });
    // Upcoming is a plan, not history: its rows carry no run outcome.
    expect(upcoming.querySelector(".outcome")?.textContent).not.toBe("Notified");
  });

  it("opens_the_intention_or_the_sleep_setup_from_an_upcoming_row", async () => {
    // Arrange
    stubApi({});
    const { findByRole, onChangeView } = renderPanel("t-upcoming-nav");
    const upcoming = await findByRole("region", { name: "Upcoming" });
    await waitFor(() => {
      expect(upcoming.querySelectorAll(".timeline-row")).toHaveLength(3);
    });

    // Act
    fireEvent.click(within(upcoming).getByRole("button", { name: "Open intention morning in Pulse" }));
    fireEvent.click(within(upcoming).getByRole("button", { name: "Open Sleep in Memory" }));

    // Assert
    expect(onChangeView).toHaveBeenNthCalledWith(1, { section: "pulse", intentionId: "morning" });
    expect(onChangeView).toHaveBeenNthCalledWith(2, { section: "memory" });
  });

  it("opens_the_intention_a_pulse_run_fired", async () => {
    // Arrange
    const run = pulseRun("notify", "morning", 0.2);
    const detail: PulseRunDetail = { ...run, attention_snapshot: "Check the calendar.", delivery: null };
    stubApi({ pulseRuns: [run], pulseDetails: { notify: detail } });
    const view: AgentView = { section: "activity", run: { kind: "pulse", id: "notify" } };
    const { getByRole, onChangeView } = renderPanel("t-intention-nav", view);
    const pane = getByRole("complementary", { name: "Pulse run" });
    await waitFor(() => {
      expect(pane.querySelector(".title-link")).toBeTruthy();
    });

    // Act
    fireEvent.click(within(pane).getByRole("button", { name: "Open intention" }));

    // Assert
    expect(onChangeView).toHaveBeenCalledWith({ section: "pulse", intentionId: "morning" });
  });

  it("does_not_open_an_intention_that_was_removed", async () => {
    // Arrange
    const run = pulseRun("removed-run", "removed", 0.2);
    const detail: PulseRunDetail = { ...run, attention_snapshot: "Old attention.", delivery: null };
    stubApi({ pulseRuns: [run], pulseDetails: { "removed-run": detail } });
    const view: AgentView = { section: "activity", run: { kind: "pulse", id: "removed-run" } };
    const { getByRole } = renderPanel("t-removed-intention", view);
    const pane = getByRole("complementary", { name: "Pulse run" });
    await waitFor(() => {
      expect(pane.querySelector(".run-detail-line")).toBeTruthy();
    });

    // Act
    const line = pane.querySelector(".run-detail-line");

    // Assert
    expect(pane.querySelector(".title-link")).toBeNull();
    expect(within(pane).queryByRole("button", { name: "Open intention" })).toBeNull();
    expect(line?.textContent).toContain("This intention is no longer in PULSE.yaml.");
  });

  it("does_not_open_an_intention_when_pulse_yaml_cannot_be_read", async () => {
    // Arrange
    const run = pulseRun("unreadable-run", "morning", 0.2);
    const detail: PulseRunDetail = { ...run, attention_snapshot: "Check the calendar.", delivery: null };
    stubApi({
      pulse: { ...PULSE, enabled: null, error: "bad yaml", default_delivery: null, intentions: [] },
      pulseRuns: [run],
      pulseDetails: { "unreadable-run": detail },
    });
    const view: AgentView = { section: "activity", run: { kind: "pulse", id: "unreadable-run" } };
    const { getByRole } = renderPanel("t-unreadable-intention", view);
    const pane = getByRole("complementary", { name: "Pulse run" });
    await waitFor(() => {
      expect(pane.querySelector(".run-detail-line")).toBeTruthy();
    });

    // Act
    const line = pane.querySelector(".run-detail-line");

    // Assert
    expect(pane.querySelector(".title-link")).toBeNull();
    expect(within(pane).queryByRole("button", { name: "Open intention" })).toBeNull();
    expect(line?.textContent).toContain("PULSE.yaml could not be read, so this intention cannot be opened.");
    expect(line?.textContent).not.toContain("no longer in PULSE.yaml");
  });

  it("shows_each_intention_definition_in_the_pulse_section", async () => {
    // Arrange
    stubApi({});
    const onChangeView = vi.fn();
    const { findByRole, container } = render(
      <AgentPanel
        agentId="lyre"
        authToken="t-pulse"
        view={{ section: "pulse", intentionId: "evening" }}
        avatarUrl={undefined}
        sessions={[...SESSIONS]}
        onChangeView={onChangeView}
        onOpenSession={vi.fn()}
        onAvatarChanged={vi.fn()}
      />,
    );

    // Act
    const detail = await findByRole("region", { name: "evening" });
    fireEvent.click(container.querySelectorAll(".skill-row")[0]);

    // Assert
    const rows = Array.from(container.querySelectorAll(".skill-row"));
    expect(rows.map((row) => row.getAttribute("aria-current"))).toEqual([null, "true"]);
    expect(detail.textContent).toContain("Every day 09:00 (Asia/Tokyo)");
    expect(detail.querySelector(".run-detail-title")!.textContent).toBe("evening");
    expect(detail.textContent).toContain("Telegram · 987");
    expect(detail.querySelector(".field-warning")!.textContent).toContain("firings are skipped");
    expect(detail.querySelector(".doc-card")!.textContent).toContain("Wrap up the day.");
    expect(container.textContent).not.toContain("History");
    expect(onChangeView).toHaveBeenCalledWith({ section: "pulse", intentionId: "morning" });

    // Act: open a recent firing from Pulse detail
    const recent = within(detail).getByRole("region", { name: "Recent firings" });
    fireEvent.click(within(recent).getByRole("button", { name: /Failed/ }));

    // Assert
    expect(onChangeView).toHaveBeenCalledWith({ section: "activity", run: { kind: "pulse", id: "evening-fail" } });
  });

  it("shows_the_pulse_yaml_path_when_parsing_fails", async () => {
    // Arrange
    stubApi({
      pulse: { ...PULSE, enabled: null, error: "bad yaml", default_delivery: null, intentions: [] },
    });

    // Act
    const { findByRole } = renderPanel("t-pulse-path-error");

    // Assert
    const alert = await findByRole("alert");
    expect(alert.textContent).toContain("agents/lyre/PULSE.yaml");
  });

  it("reports_a_selection_that_is_no_longer_in_the_pulse_definition", async () => {
    // Arrange
    stubApi({});

    // Act
    const { findByText, queryByRole } = renderPanel("t-missing-intention", {
      section: "pulse",
      intentionId: "removed",
    });

    // Assert
    expect(await findByText("The selected intention is no longer in PULSE.yaml.")).toBeTruthy();
    expect(queryByRole("region", { name: "morning" })).toBeNull();
    expect(queryByRole("region", { name: "evening" })).toBeNull();
  });

  it("does_not_prefix_an_already_fired_intention_with_next", async () => {
    // Arrange
    stubApi({
      pulse: {
        ...PULSE,
        intentions: [
          intention({
            id: "once",
            schedule: { kind: "once", date: "2026-10-01", at: "10:00" },
            next: { state: "attempted_once", at: null },
          }),
        ],
      },
    });

    // Act
    const { findByRole, container } = renderPanel("t-once", { section: "pulse", intentionId: "once" });
    await findByRole("region", { name: "once" });

    // Assert
    const description = container.querySelector(".skill-row-description");
    expect(description?.textContent).toBe("Once on 2026-10-01 10:00 · already fired");
  });

  it("does_not_warn_about_delivery_for_an_off_intention", async () => {
    // Arrange
    stubApi({
      pulse: {
        ...PULSE,
        intentions: [PULSE.intentions[0], { ...PULSE.intentions[1], enabled: false }],
      },
    });

    // Act
    const { findByRole } = renderPanel("t-off-delivery", { section: "pulse", intentionId: "evening" });
    const detail = await findByRole("region", { name: "evening" });

    // Assert
    expect(detail.querySelector(".field-warning")).toBeNull();
    expect(detail.textContent).toContain("This destination will be resolved when it is active again.");
  });

  it("shows_only_the_destination_in_sends_to", async () => {
    // Arrange
    stubApi({});
    const sessions: SessionEntry[] = [
      { ...SESSIONS[0], name: null, last_message_preview: "Another intention's notification." },
    ];
    const { findByRole } = renderPanel("t-sends-to", { section: "pulse", intentionId: "morning" }, sessions);

    // Act
    const detail = await findByRole("region", { name: "morning" });
    const row = Array.from(detail.querySelectorAll(".agent-kv-row")).find(
      (candidate) => candidate.querySelector("dt")?.textContent === "Sends to",
    );

    // Assert
    expect(row?.querySelector("dd")?.textContent).toContain("Discord · 123");
    expect(detail.textContent).not.toContain("Another intention's notification.");
  });

  it("does_not_repeat_the_delivered_message_as_a_run_destination", async () => {
    // Arrange
    const output = "Two meetings today.";
    const run = pulseRun("notify", "morning", 0.2, { output_text: output });
    const detail: PulseRunDetail = {
      ...run,
      attention_snapshot: "Check the calendar.",
      delivery: { channel: "discord", external_chat_id: "discord:1:agent:lyre", session_key: "chat:7" },
    };
    stubApi({ pulseRuns: [run], pulseDetails: { notify: detail } });
    const sessions: SessionEntry[] = [{ ...SESSIONS[0], name: null, last_message_preview: output }];
    const { getByRole } = renderPanel(
      "t-run-destination",
      { section: "activity", run: { kind: "pulse", id: "notify" } },
      sessions,
    );
    const pane = getByRole("complementary", { name: "Pulse run" });
    await waitFor(() => {
      expect(pane.querySelector(".message-card")?.textContent).toBe(output);
    });

    // Act
    const line = pane.querySelector(".run-detail-line");

    // Assert
    expect(line?.textContent).toContain("Sent to Discord");
    expect(line?.textContent).not.toContain(output);
  });

  it("shows_the_sleep_outlook_in_the_memory_section", async () => {
    // Arrange
    stubApi({});

    // Act
    const { findByRole, container } = render(
      <AgentPanel
        agentId="lyre"
        authToken="t-sleep"
        view={{ section: "memory" }}
        avatarUrl={undefined}
        sessions={[...SESSIONS]}
        onChangeView={vi.fn()}
        onOpenSession={vi.fn()}
        onAvatarChanged={vi.fn()}
      />,
    );

    // Assert
    const meter = await findByRole("meter", { name: "New messages" });
    expect(meter.getAttribute("aria-valuenow")).toBe("41");
    expect(container.textContent).toContain("Likely to skip");
    expect(container.textContent).toContain("it runs when there are more than 64");
  });

  it("describes_the_sleep_outlook_as_manual_when_scheduled_sleep_is_off", async () => {
    // Arrange
    stubApi({
      outlook: { ...OUTLOOK, scheduler_enabled: false, next_check_at: null, pending_messages: 100 },
    });

    // Act
    const { findByRole, container } = render(
      <AgentPanel
        agentId="lyre"
        authToken="t-sleep-manual"
        view={{ section: "memory" }}
        avatarUrl={undefined}
        sessions={[...SESSIONS]}
        onChangeView={vi.fn()}
        onOpenSession={vi.fn()}
        onAvatarChanged={vi.fn()}
      />,
    );

    // Assert
    await findByRole("meter", { name: "New messages" });
    expect(container.textContent).toContain("Manual run would proceed");
    expect(container.textContent).not.toContain("Expected to run");
    expect(container.textContent).toContain("a manual run proceeds when there are more than 64");
  });

  it("describes_the_sleep_outlook_as_manual_when_the_agent_is_not_targeted", async () => {
    // Arrange
    stubApi({
      outlook: { ...OUTLOOK, targeted: false, next_check_at: null, pending_messages: 0 },
    });

    // Act
    const { findByRole, container } = render(
      <AgentPanel
        agentId="lyre"
        authToken="t-sleep-untargeted"
        view={{ section: "memory" }}
        avatarUrl={undefined}
        sessions={[...SESSIONS]}
        onChangeView={vi.fn()}
        onOpenSession={vi.fn()}
        onAvatarChanged={vi.fn()}
      />,
    );

    // Assert
    await findByRole("meter", { name: "New messages" });
    expect(container.textContent).toContain("This agent is not included in scheduled sleep.");
    expect(container.textContent).toContain("Manual run would skip");
    expect(container.textContent).not.toContain("Likely to skip");
  });
});
