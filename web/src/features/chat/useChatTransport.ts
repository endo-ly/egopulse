import { useCallback, useEffect, useRef, useState } from "react";
import {
  initialChatState,
  reduceAssistantDiscarded,
  reduceChatEvent,
  reduceDiscardUserMessage,
  reduceDropRunMessages,
  reduceOptimisticUserMessage,
  reduceRunAccepted,
  reduceRunMissing,
  reduceTagMessageRun,
  reduceUserInput,
  reduceToolResult,
  reduceToolStart,
  type AssistantDiscardedPayload,
  type ChatEventPayload,
  type ChatState,
  type ToolResultPayload,
  type ToolStartPayload,
  type UserInputPayload,
} from "./chatReducer";
import { AuthRequiredError } from "../../shared/api/auth";
import { wsUrl } from "../../shared/api/ws";
import { invalidateQueries } from "../../shared/hooks/useServerState";
import {
  useSessionRefresh,
  type SessionUpdatedPayload,
} from "./useSessionRefresh";
import { randomId } from "../../shared/lib/random";

export interface UseChatTransportOptions {
  sessionKey: string;
  agentId: string;
  authToken: string;
  onDone?: () => void;
  onAuthRequired?: (message: string) => void;
  onError?: (message: string) => void;
  /**
   * Reports the canonical session of a send, even when the user left the
   * draft before the ack arrived. Display switching is handled separately by
   * `onSessionResolved`.
   */
  onSessionAccepted?: (sessionKey: string, sourceSessionKey: string) => void;
  onSessionResolved?: (sessionKey: string) => void;
}

interface ResponseFrame {
  type: "res";
  id: string;
  ok: boolean;
  payload?: unknown;
  error?: { code?: string; message?: string };
}

interface EventFrame {
  type: "event";
  event: string;
  payload?: unknown;
}

type ServerFrame = ResponseFrame | EventFrame;

interface ChatAckPayload {
  runId?: string;
  sessionKey?: string;
}

interface UncertainSend {
  draftId: string;
  messageId: string;
  sessionKey: string;
  text: string;
}

interface PendingSend {
  resolve: (messageId: string) => void;
  reject: (error: Error) => void;
  draftId: string;
  messageId: string;
  // The session and agent at the time the send was issued. The user may
  // switch to another session before the ack arrives, so per-run state must
  // not depend on what the transport happens to show at that moment.
  sessionKey: string;
  agentId: string;
  text: string;
  timer: ReturnType<typeof setTimeout>;
}

interface RoutedEventPayload {
  runId?: unknown;
  sessionKey?: unknown;
}

/// Per-run tracking for runs accepted from this transport. Lives until the
/// run terminates; independent of which session is currently displayed.
interface RunTracking {
  // The (possibly pre-canonical) session label the send was issued with.
  sessionKey: string;
  agentId: string;
  // Last gateway seq applied; frames at or below it are replays the client
  // already applied, so they are dropped instead of appended twice.
  lastSeq: number;
  // Set when the canonical session was already reported to the UI, so the
  // terminal event does not process the same send a second time.
  sessionAccepted?: boolean;
  // Set when the UI already switched to the canonical session for display.
  sessionResolved?: boolean;
}

const RECONNECT_BASE_DELAY_MS = 1_000;
const RECONNECT_MAX_DELAY_MS = 30_000;
// The server acks chat.send on acceptance (not completion), so this only
// guards a lost frame, not a slow turn.
const SEND_ACK_TIMEOUT_MS = 15_000;

export function useChatTransport({
  sessionKey,
  agentId,
  authToken,
  onDone,
  onAuthRequired,
  onError,
  onSessionAccepted,
  onSessionResolved,
}: UseChatTransportOptions) {
  const [state, setState] = useState<ChatState>(initialChatState);
  const [connectionState, setConnectionState] = useState<
    "connecting" | "open" | "closed"
  >("closed");
  // The canonical key that replaces the current draft. Ack-driven
  // canonicalization changes the prop without starting a different chat, so
  // the transcript must survive that one transition.
  const canonicalizingSessionRef = useRef<string | null>(null);
  const refreshSessions = useSessionRefresh();
  const wsRef = useRef<WebSocket | null>(null);
  const connectPromiseRef = useRef<Promise<void> | null>(null);
  const connectResolveRef = useRef<(() => void) | null>(null);
  const connectRejectRef = useRef<((error: Error) => void) | null>(null);
  const sessionKeyRef = useRef(sessionKey);
  sessionKeyRef.current = sessionKey;
  const agentIdRef = useRef(agentId);
  agentIdRef.current = agentId;
  const onSessionAcceptedRef = useRef(onSessionAccepted);
  onSessionAcceptedRef.current = onSessionAccepted;
  const onSessionResolvedRef = useRef(onSessionResolved);
  onSessionResolvedRef.current = onSessionResolved;
  const reconnectTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const reconnectAttemptRef = useRef(0);
  // RPC ids identify one WebSocket attempt. Canonical message ids identify
  // the logical send and remain stable while its current draft is uncertain.
  const pendingSendsRef = useRef(new Map<string, PendingSend>());
  const uncertainSendRef = useRef<UncertainSend | null>(null);
  // Runs accepted by this transport, until they terminate. After every
  // reconnect they are resubscribed (run.subscribe) so streaming continues
  // where the dropped socket left it.
  const runsRef = useRef(new Map<string, RunTracking>());
  // RPC ids of pending run.subscribe requests, to interpret their responses.
  const resubscribeRpcsRef = useRef(new Map<string, string>());
  // Set when a live socket drops unexpectedly so the next open resyncs.
  const disruptedRef = useRef(false);
  // Tracks whether the current socket ever reached "open" so an unexpected
  // drop can be reported exactly once, instead of on every retry.
  const wasOpenRef = useRef(false);
  // Set when closing is deliberate (unmount, disconnect, auth rejection) so
  // the close handler does not schedule another reconnect.
  const intentionalCloseRef = useRef(false);
  const scheduleReconnectRef = useRef<() => void>(() => {});

  const clearReconnectTimer = useCallback(() => {
    if (reconnectTimerRef.current !== null) {
      clearTimeout(reconnectTimerRef.current);
      reconnectTimerRef.current = null;
    }
  }, []);

  const settlePendingSend = useCallback(
    (rpcId: string, error: Error | null) => {
      const pending = pendingSendsRef.current.get(rpcId);
      if (!pending) return;
      pendingSendsRef.current.delete(rpcId);
      clearTimeout(pending.timer);
      if (error) {
        setState((prev) => reduceDiscardUserMessage(prev, pending.messageId));
        pending.reject(error);
      } else {
        pending.resolve(pending.messageId);
      }
    },
    [],
  );

  const rejectAllPendingSends = useCallback((error: Error, retryable: boolean) => {
    const pending = [...pendingSendsRef.current.entries()];
    pendingSendsRef.current.clear();
    for (const [_rpcId, entry] of pending) {
      clearTimeout(entry.timer);
      if (retryable) {
        uncertainSendRef.current = {
          draftId: entry.draftId,
          messageId: entry.messageId,
          sessionKey: entry.sessionKey,
          text: entry.text,
        };
      }
      entry.reject(error);
    }
    if (!retryable) uncertainSendRef.current = null;
    if (pending.length > 0) {
      setState((prev) =>
        pending.reduce(
          (state, [_rpcId, entry]) =>
            reduceDiscardUserMessage(state, entry.messageId),
          prev,
        ),
      );
    }
  }, []);

  useEffect(() => {
    const canonicalizing = canonicalizingSessionRef.current;
    canonicalizingSessionRef.current = null;
    if (canonicalizing === sessionKey) return;
    setState(initialChatState());
    if (uncertainSendRef.current?.sessionKey !== sessionKey) {
      uncertainSendRef.current = null;
    }
  }, [sessionKey]);

  useEffect(
    () => () => {
      intentionalCloseRef.current = true;
      clearReconnectTimer();
      rejectAllPendingSends(new Error("disconnected"), false);
      wsRef.current?.close();
    },
    [clearReconnectTimer, rejectAllPendingSends],
  );

  // Re-attaches this socket to runs accepted before the connection dropped.
  // The server replays everything after the client's last applied seq, so
  // streaming resumes without a gap or duplicates.
  const resubscribeInFlightRuns = useCallback(() => {
    const ws = wsRef.current;
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    for (const [runId, tracking] of runsRef.current) {
      const rpcId = randomId();
      resubscribeRpcsRef.current.set(rpcId, runId);
      ws.send(
        JSON.stringify({
          type: "req",
          id: rpcId,
          method: "run.subscribe",
          params: {
            runId,
            lastSeq: tracking.lastSeq,
          },
        }),
      );
    }
  }, []);

  const handleMessage = useCallback(
    (raw: string) => {
      let parsed: ServerFrame;
      try {
        parsed = JSON.parse(raw) as ServerFrame;
      } catch {
        onError?.("invalid gateway frame");
        return;
      }

      if (parsed.type === "event" && parsed.event === "connect.challenge") {
        wsRef.current?.send(JSON.stringify({
          type: "req",
          id: "connect",
          method: "connect",
          params: { minProtocol: 2, maxProtocol: 2, authToken },
        }));
        return;
      }

      if (parsed.type === "res" && parsed.id === "connect") {
        if (parsed.ok) {
          connectResolveRef.current?.();
          resubscribeInFlightRuns();
        } else {
          const message = parsed.error?.message ?? "gateway connection rejected";
          const error = parsed.error?.code === "unauthorized"
            ? new AuthRequiredError(message)
            : new Error(message);
          if (error instanceof AuthRequiredError) onAuthRequired?.(message);
          // A rejected handshake is not retryable on its own; stop the
          // reconnect loop and let the user act (e.g. unlock).
          intentionalCloseRef.current = true;
          clearReconnectTimer();
          connectRejectRef.current?.(error);
          wsRef.current?.close();
        }
        connectPromiseRef.current = null;
        connectResolveRef.current = null;
        connectRejectRef.current = null;
        return;
      }

      if (parsed.type === "res" && parsed.id !== "connect") {
        const resubscribedRunId = resubscribeRpcsRef.current.get(parsed.id);
        if (resubscribedRunId !== undefined) {
          resubscribeRpcsRef.current.delete(parsed.id);
          if (!parsed.ok) {
            // The run is gone (TTL expiry, restart): its events will never
            // arrive, so drop the frozen live transcript and per-run seq
            // state, then reconcile from persisted history.
            runsRef.current.delete(resubscribedRunId);
            setState((prev) => reduceRunMissing(prev, resubscribedRunId));
            invalidateQueries("sessions");
            invalidateQueries("history");
          } else {
            const result = parsed.payload as {
              replayTruncated?: boolean;
            } | null;
            if (result?.replayTruncated) {
              // The replay buffer already evicted events the client applied,
              // so the resumed stream starts mid-run and would render a
              // half transcript. Drop that run's live entries (addressed by
              // run ownership, never by id prefix) and rebuild from history;
              // the live subscription stays attached and fills forward.
              setState((prev) => reduceDropRunMessages(prev, resubscribedRunId));
              invalidateQueries("sessions");
              invalidateQueries("history");
            }
          }
          return;
        }
        // The ack settles the sendMessage promise; failures surface there
        // so the composer can keep the text.
        const pending = pendingSendsRef.current.get(parsed.id);
        if (parsed.ok && parsed.payload) {
          const { runId, sessionKey: resolvedSessionKey } =
            parsed.payload as ChatAckPayload;
          if (runId && pending) {
            const tracking: RunTracking = {
              sessionKey: pending.sessionKey,
              agentId: pending.agentId,
              lastSeq: 0,
            };
            runsRef.current.set(runId, tracking);
            // Tag the optimistic message with its run for replay-truncated
            // cleanup. Identity needs no tag: the message already carries
            // its canonical id.
            setState((prev) =>
              reduceTagMessageRun(prev, {
                messageId: pending.messageId,
                runId,
              }),
            );
            // Show the assistant's turn has started only in the session that
            // issued the send: the user may have switched away while the ack
            // was in flight, and that session must not inherit the progress.
            if (sessionKeyRef.current === pending.sessionKey) {
              setState((prev) => reduceRunAccepted(prev, runId));
            }
            if (
              resolvedSessionKey &&
              resolvedSessionKey !== pending.sessionKey
            ) {
              // The session is durable now, so its pending display name is
              // saved even if the user moved to another session meanwhile.
              if (onSessionAcceptedRef.current) {
                tracking.sessionAccepted = true;
                onSessionAcceptedRef.current(
                  resolvedSessionKey,
                  pending.sessionKey,
                );
              }
              // Only the session still on screen follows the canonical key.
              // The reset effect preserves the live transcript for this one
              // transition, so streaming continues without a flicker.
              if (
                sessionKeyRef.current === pending.sessionKey &&
                onSessionResolvedRef.current
              ) {
                tracking.sessionResolved = true;
                canonicalizingSessionRef.current = resolvedSessionKey;
                onSessionResolvedRef.current(resolvedSessionKey);
              }
            }
          }
        } else if (!parsed.ok && pending) {
          uncertainSendRef.current = null;
        }
        settlePendingSend(
          parsed.id,
          parsed.ok ? null : new Error(parsed.error?.message ?? "send failed"),
        );
        return;
      }

      if (parsed.type === "event" && parsed.event === "session_updated") {
        refreshSessions((parsed.payload ?? {}) as SessionUpdatedPayload);
        return;
      }

      if (parsed.type === "event" && parsed.event === "chat" && parsed.payload) {
        const event = parsed.payload as ChatEventPayload;
        // Replayed frames at or below the last applied seq are already in the
        // transcript; applying them again would duplicate streamed text.
        const tracking = runsRef.current.get(event.runId);
        if (tracking) {
          if (event.seq <= tracking.lastSeq) {
            return;
          }
          tracking.lastSeq = event.seq;
        }
        const visible = belongsToCurrentSession(
          event,
          sessionKeyRef.current,
          runsRef.current,
        );
        if (!visible && !tracking) {
          return;
        }
        if (visible) {
          // Stamp the transcript with the agent of the send, not the one
          // currently selected: an agent switch mid-run must not re-attribute
          // the messages that are still streaming in.
          setState((prev) =>
            reduceChatEvent(prev, event, tracking?.agentId ?? agentIdRef.current),
          );
        }
        if (event.state === "done") {
          // The ack normally reports the canonical session already. This is
          // the fallback when the ack did not carry it; the name is still
          // persisted regardless of which session is on screen.
          if (
            event.sessionKey &&
            tracking &&
            event.sessionKey !== tracking.sessionKey
          ) {
            if (!tracking.sessionAccepted && onSessionAcceptedRef.current) {
              tracking.sessionAccepted = true;
              onSessionAcceptedRef.current(
                event.sessionKey,
                tracking.sessionKey,
              );
            }
            // Switch only when the run still belongs to the session the user
            // is looking at (i.e. this transport sent it and they never left).
            if (
              visible &&
              event.sessionKey !== sessionKeyRef.current &&
              tracking.sessionKey === sessionKeyRef.current &&
              !tracking.sessionResolved &&
              onSessionResolvedRef.current
            ) {
              tracking.sessionResolved = true;
              canonicalizingSessionRef.current = event.sessionKey;
              onSessionResolvedRef.current(event.sessionKey);
            }
          }
          invalidateQueries("sessions");
          invalidateQueries("history");
          if (event.terminal !== false) {
            onDone?.();
            runsRef.current.delete(event.runId);
          }
        } else if (event.state === "error") {
          // A failed turn still persisted the user message; refetch it.
          invalidateQueries("sessions");
          invalidateQueries("history");
          if (event.terminal !== false) {
            runsRef.current.delete(event.runId);
          }
        }
        return;
      }

      if (parsed.type === "event" && parsed.event === "tool_start" && parsed.payload) {
        const payload = parsed.payload as RoutedEventPayload;
        if (!belongsToCurrentSession(payload, sessionKeyRef.current, runsRef.current)) {
          return;
        }
        setState((prev) => reduceToolStart(prev, parsed.payload as ToolStartPayload));
        return;
      }

      if (parsed.type === "event" && parsed.event === "tool_result" && parsed.payload) {
        const payload = parsed.payload as RoutedEventPayload;
        if (!belongsToCurrentSession(payload, sessionKeyRef.current, runsRef.current)) {
          return;
        }
        setState((prev) => reduceToolResult(prev, parsed.payload as ToolResultPayload));
        return;
      }

      if (parsed.type === "event" && parsed.event === "user_input" && parsed.payload) {
        const payload = parsed.payload as RoutedEventPayload;
        if (!belongsToCurrentSession(payload, sessionKeyRef.current, runsRef.current)) {
          return;
        }
        setState((prev) => reduceUserInput(prev, parsed.payload as UserInputPayload));
        return;
      }

      if (
        parsed.type === "event" &&
        parsed.event === "assistant_discarded" &&
        parsed.payload
      ) {
        const payload = parsed.payload as RoutedEventPayload;
        if (!belongsToCurrentSession(payload, sessionKeyRef.current, runsRef.current)) {
          return;
        }
        setState((prev) =>
          reduceAssistantDiscarded(prev, parsed.payload as AssistantDiscardedPayload),
        );
      }
    },
    [
      authToken,
      onAuthRequired,
      onDone,
      onError,
      clearReconnectTimer,
      settlePendingSend,
      resubscribeInFlightRuns,
      refreshSessions,
    ],
  );

  const connect = useCallback(
    async (options?: { background?: boolean }) => {
      const background = options?.background ?? false;
      if (wsRef.current?.readyState === WebSocket.OPEN) return;
      // A user-driven connect supersedes any pending backoff attempt.
      clearReconnectTimer();
      if (connectPromiseRef.current) return connectPromiseRef.current;
      intentionalCloseRef.current = false;

      connectPromiseRef.current = new Promise<void>((resolve, reject) => {
        connectResolveRef.current = resolve;
        connectRejectRef.current = reject;

        setConnectionState("connecting");
        const ws = new WebSocket(wsUrl());
        wsRef.current = ws;

        ws.onopen = () => {
          reconnectAttemptRef.current = 0;
          wasOpenRef.current = true;
          setConnectionState("open");
          if (disruptedRef.current) {
            // The in-flight run lost its subscription; pull whatever
            // persisted while we were away.
            disruptedRef.current = false;
            invalidateQueries("sessions");
            invalidateQueries("history");
          }
        };
        ws.onclose = () => {
          if (wasOpenRef.current && !intentionalCloseRef.current) {
            onError?.("Connection lost. Retrying…");
            disruptedRef.current = true;
            rejectAllPendingSends(new Error("Connection lost. Retrying…"), true);
          }
          wasOpenRef.current = false;
          setConnectionState("closed");
          wsRef.current = null;
          connectPromiseRef.current = null;
          connectResolveRef.current = null;
          connectRejectRef.current = null;
          scheduleReconnectRef.current();
        };
        ws.onerror = () => {
          setConnectionState("closed");
          reject(new Error("websocket error"));
          // Background retries stay quiet; only explicit connects surface
          // the failure so a downed gateway does not spam the UI.
          if (!background) onError?.("gateway connection failed");
        };
        ws.onmessage = (event) => {
          if (typeof event.data === "string") handleMessage(event.data);
        };
      });

      return connectPromiseRef.current;
    },
    [handleMessage, onError, clearReconnectTimer, rejectAllPendingSends],
  );

  const scheduleReconnect = useCallback(() => {
    if (intentionalCloseRef.current) return;
    if (reconnectTimerRef.current !== null) return;
    const delay = Math.min(
      RECONNECT_BASE_DELAY_MS * 2 ** reconnectAttemptRef.current,
      RECONNECT_MAX_DELAY_MS,
    );
    reconnectTimerRef.current = setTimeout(() => {
      reconnectTimerRef.current = null;
      reconnectAttemptRef.current += 1;
      void connect({ background: true }).catch(() => {});
    }, delay);
  }, [connect]);
  scheduleReconnectRef.current = scheduleReconnect;

  // A backgrounded mobile browser kills the socket and the backoff timer may
  // not fire until long after the user returns. Regaining visibility
  // reconnects immediately (skipping the remaining backoff) so run events
  // are missed for seconds rather than tens of seconds.
  useEffect(() => {
    const onVisibility = () => {
      if (document.visibilityState !== "visible") return;
      if (wsRef.current || connectPromiseRef.current) return;
      if (intentionalCloseRef.current) return;
      clearReconnectTimer();
      reconnectAttemptRef.current = 0;
      void connect({ background: true }).catch(() => {});
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => document.removeEventListener("visibilitychange", onVisibility);
  }, [connect, clearReconnectTimer]);

  const disconnect = useCallback(() => {
    intentionalCloseRef.current = true;
    clearReconnectTimer();
    rejectAllPendingSends(new Error("disconnected"), false);
    wsRef.current?.close();
    wsRef.current = null;
    setConnectionState("closed");
  }, [clearReconnectTimer, rejectAllPendingSends]);

  const sendMessage = useCallback(
    async (text: string, draftId: string): Promise<string | null> => {
      await connect();
      const ws = wsRef.current;
      if (!ws || ws.readyState !== WebSocket.OPEN) return null;

      const uncertain = uncertainSendRef.current;
      // One send is one message: the canonical id doubles as the retry
      // identity, so a lost ack reuses it and the server dedupes by id.
      const messageId =
        uncertain &&
        uncertain.draftId === draftId &&
        uncertain.sessionKey === sessionKey &&
        uncertain.text === text
          ? uncertain.messageId
          : `web:${randomId()}`;
      uncertainSendRef.current = null;
      const rpcId = randomId();
      const msg = {
        type: "req",
        id: rpcId,
        method: "chat.send",
        params: {
          sessionKey,
          agentId,
          message: text,
          messageId,
        },
      };
      setState((prev) =>
        reduceOptimisticUserMessage(prev, { messageId, text }),
      );
      // Resolve on the server ack; reject on refusal or timeout so the
      // caller can keep the text instead of losing it.
      return new Promise<string>((resolve, reject) => {
        const timer = setTimeout(() => {
          const pending = pendingSendsRef.current.get(rpcId);
          if (!pending) return;
          pendingSendsRef.current.delete(rpcId);
          uncertainSendRef.current = {
            draftId,
            messageId,
            sessionKey,
            text,
          };
          setState((prev) =>
            reduceDiscardUserMessage(prev, messageId),
          );
          reject(new Error("send acknowledgement timed out"));
        }, SEND_ACK_TIMEOUT_MS);
        pendingSendsRef.current.set(rpcId, {
          resolve,
          reject,
          draftId,
          messageId,
          sessionKey,
          agentId,
          text,
          timer,
        });
        try {
          ws.send(JSON.stringify(msg));
        } catch (error) {
          pendingSendsRef.current.delete(rpcId);
          clearTimeout(timer);
          uncertainSendRef.current = {
            draftId,
            messageId,
            sessionKey,
            text,
          };
          setState((prev) =>
            reduceDiscardUserMessage(prev, messageId),
          );
          reject(error instanceof Error ? error : new Error("failed to send message"));
        }
      });
    },
    [agentId, connect, sessionKey],
  );

  return {
    state,
    connectionState,
    connect,
    disconnect,
    sendMessage,
    handleMessage,
  };
}

function belongsToCurrentSession(
  payload: RoutedEventPayload,
  currentSessionKey: string,
  runs: Map<string, RunTracking>,
): boolean {
  if (payload.sessionKey === currentSessionKey) return true;
  const runId = typeof payload.runId === "string" ? payload.runId : null;
  return runId !== null && runs.get(runId)?.sessionKey === currentSessionKey;
}
