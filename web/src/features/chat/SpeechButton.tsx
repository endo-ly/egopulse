import { Button } from "../../shared/ui/Button";
import { Spinner } from "../../shared/ui/Spinner";
import { useMessageSpeech } from "./useMessageSpeech";

export interface SpeechButtonProps {
  chatId: number;
  messageId: string;
  authToken: string;
}

/** Play / stop control for one saved assistant message. */
export function SpeechButton({ chatId, messageId, authToken }: SpeechButtonProps) {
  const { playback, play, stop } = useMessageSpeech(messageId);
  const busy = playback.status === "loading" || playback.status === "playing";
  const progress = playback.chunkTotal > 1 ? ` ${playback.chunkIndex + 1}/${playback.chunkTotal}` : "";
  return (
    <>
      <Button
        variant="ghost"
        size="sm"
        className="message-action-btn"
        data-feedback={playback.status !== "idle" ? "true" : undefined}
        aria-label={busy ? "Stop playback" : "Play response aloud"}
        aria-busy={playback.status === "loading" || undefined}
        onClick={() => (busy ? stop() : play(chatId, authToken))}
      >
        {playback.status === "loading" ? <Spinner size="sm" /> : busy ? <StopIcon /> : <PlayIcon />}
        <span>{busy ? `Stop${progress}` : "Play"}</span>
      </Button>
      {playback.status === "error" && (
        <span className="message-speech-error danger" role="alert">
          {playback.errorMessage}
        </span>
      )}
    </>
  );
}

function PlayIcon() {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d="M7 4.5v15l12-7.5z" />
    </svg>
  );
}

function StopIcon() {
  return (
    <svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <rect x="6" y="6" width="12" height="12" rx="1.5" />
    </svg>
  );
}
