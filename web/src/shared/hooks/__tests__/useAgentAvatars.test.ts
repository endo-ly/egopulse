import { describe, it, expect, vi, afterEach, beforeEach } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { useAgentAvatars } from "../useAgentAvatars";
import type { AgentEntry } from "../../api/types";

function agent(overrides: Partial<AgentEntry>): AgentEntry {
  return {
    id: "lyre",
    label: "Lyre",
    is_default: true,
    voice_enabled: false,
    ...overrides,
  };
}

describe("useAgentAvatars", () => {
  let urlCounter = 0;

  beforeEach(() => {
    Object.assign(URL, {
      createObjectURL: vi.fn(() => `blob:${(urlCounter += 1)}`),
      revokeObjectURL: vi.fn(),
    });
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    urlCounter = 0;
  });

  it("resolves_authorized_avatar_urls_to_object_urls", async () => {
    const fetchMock = vi.fn(
      async (_path: string, _init?: RequestInit) =>
        new Response(new Blob(["img"], { type: "image/png" })),
    );
    vi.stubGlobal("fetch", fetchMock);

    const { result } = renderHook(() =>
      useAgentAvatars(
        [agent({ avatar_url: "/api/agents/lyre/avatar?v=1" }), agent({ id: "ace", label: "Ace", avatar_url: null })],
        "token",
      ),
    );

    await waitFor(() => expect(result.current["lyre"]).toBe("blob:1"));
    expect(result.current["ace"]).toBeUndefined();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [, init] = fetchMock.mock.calls[0];
    expect((init as RequestInit).headers).toMatchObject({
      Authorization: "Bearer token",
    });
  });

  it("refetches_when_version_changes_and_revokes_when_removed", async () => {
    const fetchMock = vi.fn(
      async () => new Response(new Blob(["img"], { type: "image/png" })),
    );
    vi.stubGlobal("fetch", fetchMock);

    const { result, rerender } = renderHook(
      ({ avatar_url }) => useAgentAvatars([agent({ avatar_url })], "token"),
      { initialProps: { avatar_url: "/api/agents/lyre/avatar?v=1" as string | null } },
    );

    await waitFor(() => expect(result.current["lyre"]).toBe("blob:1"));

    rerender({ avatar_url: "/api/agents/lyre/avatar?v=2" });
    await waitFor(() => expect(result.current["lyre"]).toBe("blob:2"));
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:1");

    rerender({ avatar_url: null });
    await waitFor(() => expect(result.current["lyre"]).toBeUndefined());
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:2");
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("keeps_retained_urls_and_revokes_once_on_unmount", async () => {
    const fetchMock = vi.fn(
      async () => new Response(new Blob(["img"], { type: "image/png" })),
    );
    vi.stubGlobal("fetch", fetchMock);

    const { result, rerender, unmount } = renderHook(
      ({ authToken }) =>
        useAgentAvatars([agent({ avatar_url: "/api/agents/lyre/avatar?v=1" })], authToken),
      { initialProps: { authToken: "token" } },
    );
    await waitFor(() => expect(result.current["lyre"]).toBe("blob:1"));

    rerender({ authToken: "token-2" });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(result.current["lyre"]).toBe("blob:1");
    expect(URL.revokeObjectURL).not.toHaveBeenCalled();

    unmount();
    expect(URL.revokeObjectURL).toHaveBeenCalledTimes(1);
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:1");
  });

  it("aborts_in_flight_fetches_and_revokes_partial_urls_on_unmount", async () => {
    const signals: AbortSignal[] = [];
    const fetchMock = vi.fn((path: string, init?: RequestInit) => {
      const signal = init?.signal as AbortSignal;
      signals.push(signal);
      if (path.includes("lyre")) {
        return Promise.resolve(
          new Response(new Blob(["img"], { type: "image/png" })),
        );
      }
      return new Promise<Response>((_resolve, reject) => {
        signal.addEventListener("abort", () => {
          reject(new DOMException("Aborted", "AbortError"));
        });
      });
    });
    vi.stubGlobal("fetch", fetchMock);

    const { unmount } = renderHook(() =>
      useAgentAvatars(
        [
          agent({ avatar_url: "/api/agents/lyre/avatar?v=1" }),
          agent({ id: "ace", label: "Ace", avatar_url: "/api/agents/ace/avatar?v=1" }),
        ],
        "token",
      ),
    );
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(2));

    unmount();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(signals.every((signal) => signal.aborted)).toBe(true);
    expect(URL.createObjectURL).toHaveBeenCalledTimes(1);
    expect(URL.revokeObjectURL).toHaveBeenCalledTimes(1);
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:1");
  });

  it("ignores_late_resolution_after_unmount_without_leaking_object_url", async () => {
    let resolveLate!: (response: Response) => void;
    const fetchMock = vi.fn(
      () =>
        new Promise<Response>((resolve) => {
          resolveLate = resolve;
        }),
    );
    vi.stubGlobal("fetch", fetchMock);

    const { unmount } = renderHook(() =>
      useAgentAvatars(
        [agent({ avatar_url: "/api/agents/lyre/avatar?v=1" })],
        "token",
      ),
    );
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));

    unmount();
    await act(async () => {
      resolveLate(new Response(new Blob(["late"], { type: "image/png" })));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(URL.createObjectURL).not.toHaveBeenCalled();
    expect(URL.revokeObjectURL).not.toHaveBeenCalled();
  });
});
