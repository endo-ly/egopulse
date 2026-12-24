import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { releaseSpeechAudio, useMessageSpeech } from "../useMessageSpeech";
import { FakeAudioContext, plan, stubSpeechApi, type SpeechRequest } from "./speechTestUtils";

let requests: SpeechRequest[];

beforeEach(() => {
  requests = stubSpeechApi();
});

afterEach(() => {
  cleanup();
  releaseSpeechAudio();
  vi.unstubAllGlobals();
});

const flush = () => act(async () => new Promise<void>((resolve) => setTimeout(resolve, 0)));

async function respond(index: number, body: unknown, status?: number) {
  requests[index].respond(body, status);
  await flush();
}

function renderMessage(id: string) {
  return renderHook(() => useMessageSpeech(id)).result;
}

type Message = ReturnType<typeof renderMessage>;

async function play(message: Message) {
  act(() => message.current.play(7, "token"));
  await flush();
}

const context = () => FakeAudioContext.instances[0];
const source = (index: number) => context().sources[index];

async function finish(index: number) {
  source(index).finish();
  await flush();
}

describe("useMessageSpeech", () => {
  it("creates_and_resumes_one_shared_context_inside_the_click", async () => {
    // Arrange
    const first = renderMessage("m1");
    const second = renderMessage("m2");

    // Act: nothing is awaited between the click and the assertions.
    act(() => first.current.play(7, "token"));

    // Assert
    expect(FakeAudioContext.instances).toHaveLength(1);
    expect(context().resume).toHaveBeenCalledTimes(1);

    act(() => second.current.play(7, "token"));
    expect(FakeAudioContext.instances).toHaveLength(1);
  });

  it("schedules_each_chunk_on_the_previous_end_and_prefetches_only_one_ahead", async () => {
    // Arrange
    const message = renderMessage("m1");
    await play(message);
    await respond(0, plan(3));
    context().currentTime = 10;

    // Act: the first chunk arrives.
    await respond(1, 4);

    // Assert: it plays, and only the second chunk is being fetched.
    expect(source(0).startedAt).toBe(10);
    expect(message.current.playback).toMatchObject({ status: "playing", chunkIndex: 0, chunkTotal: 3 });
    expect(requests).toHaveLength(3);

    // Act: the second arrives while the first still plays.
    await respond(2, 6);

    // Assert: it is already scheduled where the first ends.
    expect(source(1).startedAt).toBe(14);
    expect(requests).toHaveLength(3);
    expect(message.current.playback.chunkIndex).toBe(0);

    await finish(0);
    expect(message.current.playback.chunkIndex).toBe(1);
    await respond(3, 2);
    expect(source(2).startedAt).toBe(20);
    await finish(1);
    await finish(2);
    expect(message.current.playback.status).toBe("idle");
  });

  it("starts_a_late_chunk_immediately", async () => {
    // Arrange
    const message = renderMessage("m1");
    await play(message);
    await respond(0, plan(2));
    await respond(1, 4);

    // Act: synthesis of the second chunk outlasts the first.
    context().currentTime = 9;
    await finish(0);
    await respond(2, 4);

    // Assert
    expect(source(1).startedAt).toBe(9);
  });

  it.each(["planning", "fetching", "decoding", "playing"])(
    "stays_silent_and_idle_when_stopped_while_%s",
    async (phase) => {
      // Arrange
      let decoded = () => {};
      if (phase === "decoding") {
        FakeAudioContext.decode = () => new Promise((resolve) => (decoded = () => resolve({ duration: 1 })));
      }
      const message = renderMessage("m1");
      await play(message);
      if (phase !== "planning") await respond(0, plan(2));
      if (phase === "decoding" || phase === "playing") await respond(1, 4);
      const pending = requests[requests.length - 1];

      // Act
      act(() => message.current.stop());
      decoded();
      await flush();

      // Assert: the request is cancelled and nothing is left sounding.
      expect(pending.signal.aborted).toBe(true);
      expect(context().sources.every((node) => node.stopped)).toBe(true);
      expect(context().sources).toHaveLength(phase === "playing" ? 1 : 0);
      expect(message.current.playback).toMatchObject({ status: "idle", errorMessage: null });
    },
  );

  it("replaces_the_playing_message_and_ignores_what_the_old_one_still_reports", async () => {
    // Arrange: m1 is playing and prefetching.
    const first = renderMessage("m1");
    const second = renderMessage("m2");
    await play(first);
    await respond(0, plan(2));
    await respond(1, 4);
    const oldPrefetch = requests[2];

    // Act
    await play(second);

    // Assert
    expect(source(0).stopped).toBe(true);
    expect(oldPrefetch.signal.aborted).toBe(true);
    expect(first.current.playback.status).toBe("idle");
    expect(second.current.playback.status).toBe("loading");

    // Act: late reports from the old playback arrive.
    oldPrefetch.respond(4);
    source(0).finish();
    await flush();

    // Assert
    expect(context().sources).toHaveLength(1);
    expect(second.current.playback.status).toBe("loading");
    await respond(3, plan(1));
    await respond(4, 4);
    expect(second.current.playback.status).toBe("playing");
  });

  it("reports_a_failed_prefetch_only_when_playback_reaches_it", async () => {
    // Arrange
    const message = renderMessage("m1");
    await play(message);
    await respond(0, plan(3));
    await respond(1, 4);

    // Act: the second chunk fails while the first plays.
    await respond(2, { ok: false, error: "speech_plan_not_found" }, 404);

    // Assert
    expect(message.current.playback.status).toBe("playing");
    expect(source(0).stopped).toBe(false);

    await finish(0);
    expect(message.current.playback).toMatchObject({
      status: "error",
      errorMessage: "Playback expired. Press Play to start again.",
    });
  });

  it("recovers_after_audio_that_cannot_be_decoded", async () => {
    // Arrange
    FakeAudioContext.decode = () => Promise.reject(new Error("bad audio"));
    const message = renderMessage("m1");
    await play(message);
    await respond(0, plan(1));
    await respond(1, 4);
    expect(message.current.playback).toMatchObject({ status: "error", errorMessage: "Playback failed: bad audio" });

    // Act
    FakeAudioContext.decode = async () => ({ duration: 1 });
    await play(message);
    await respond(2, plan(1));
    await respond(3, 4);

    // Assert
    expect(message.current.playback).toMatchObject({ status: "playing", errorMessage: null });
  });

  it("opens_a_new_context_after_the_shared_one_was_released", async () => {
    // Arrange
    const message = renderMessage("m1");
    await play(message);

    // Act
    act(() => releaseSpeechAudio());
    await play(message);

    // Assert
    expect(context().close).toHaveBeenCalledTimes(1);
    expect(FakeAudioContext.instances).toHaveLength(2);
  });
});
