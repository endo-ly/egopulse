import { useState } from "react";

import {
  ConfigConflictError,
  type AgentVoice,
  type RuntimeConfig,
  type SpeechProviderEntry,
} from "../../shared/api/config";
import { Button } from "../../shared/ui/Button";
import {
  Card,
  Chips,
  EditableCard,
  None,
  OnOff,
  Row,
  Rows,
  Secret,
  type ConfigSectionContext,
} from "./ConfigCard";
import {
  NEW_SPEECH_PROVIDER_CARD,
  PROVIDER_KIND_LABELS,
  newSpeechProviderTarget,
  removeProviderPatch,
  speechProviderCard,
  speechProviderTarget,
  speechTarget,
} from "./speechForms";

export function SpeechSection({ ctx }: { ctx: ConfigSectionContext }) {
  const tts = ctx.config.speech.tts;
  return (
    <div className="config-stack">
      <EditableCard cardKey="speech" edit={speechTarget(ctx.config)} title="Text to speech" ctx={ctx}>
        <Rows>
          <Row label="Status" value={<OnOff on={tts.enabled} />} />
          {tts.enabled && (
            <>
              <Row label="Default provider" value={tts.default_provider ?? <None>Not set</None>} />
              <Row label="Parallel syntheses" value={tts.max_concurrency} />
              <Row label="Chunk length" value={`${tts.max_chunk_chars} characters`} />
              <Row label="Audio cache" value={`${Math.round(tts.cache_max_bytes / 1024 / 1024)} MiB`} />
            </>
          )}
        </Rows>
      </EditableCard>
      {tts.providers.map((provider) => (
        <EditableCard
          key={provider.id}
          cardKey={speechProviderCard(provider.id)}
          edit={speechProviderTarget(provider)}
          title={
            <span className="card-title-with-id">
              <code>{provider.id}</code>
              {provider.id === tts.default_provider && <span className="agent-default-tag">default</span>}
            </span>
          }
          ctx={ctx}
          extra={<RemoveProvider provider={provider} ctx={ctx} />}
        >
          <ProviderView provider={provider} config={ctx.config} />
        </EditableCard>
      ))}
      {tts.enabled &&
        (ctx.editing === NEW_SPEECH_PROVIDER_CARD ? (
          <EditableCard
            cardKey={NEW_SPEECH_PROVIDER_CARD}
            edit={newSpeechProviderTarget(tts)}
            title="New speech provider"
            ctx={ctx}
          >
            {null}
          </EditableCard>
        ) : (
          <Card title="Providers">
            <div>
              <Button
                variant="secondary"
                type="button"
                onClick={() => ctx.onEdit(NEW_SPEECH_PROVIDER_CARD)}
                disabled={ctx.editing !== null}
                title={ctx.editing !== null ? "Finish the other edit first" : undefined}
              >
                Add provider
              </Button>
            </div>
          </Card>
        ))}
    </div>
  );
}

function agentLabel(config: RuntimeConfig, id: string): string {
  return config.agents.find((agent) => agent.id === id)?.label ?? id;
}

function ProviderView({ provider, config }: { provider: SpeechProviderEntry; config: RuntimeConfig }) {
  return (
    <Rows>
      <Row label="Kind" value={PROVIDER_KIND_LABELS[provider.kind]} />
      {provider.kind === "openai_speech" ? (
        <>
          <Row label="Base URL" value={<code className="wrap">{provider.base_url}</code>} />
          <Row label="Model" value={<code>{provider.model}</code>} />
          <Row label="Audio format" value={provider.response_format} />
          {provider.api_key && <Row label="API key" value={<Secret secret={provider.api_key} optional />} />}
        </>
      ) : (
        <Row label="Command" value={<code className="wrap">{provider.command?.join(" ")}</code>} />
      )}
      <Row label="Timeout" value={`${provider.timeout_secs}s`} />
      {provider.kind === "worker" && <Row label="Stops when idle" value={`${provider.idle_timeout_secs}s`} />}
      {Object.keys(provider.options).length > 0 && (
        <Row label="Options" value={<code className="wrap">{JSON.stringify(provider.options)}</code>} />
      )}
      <Row
        label="Used by"
        value={<Chips items={provider.used_by.map((id) => agentLabel(config, id))} empty="No agent" />}
      />
    </Rows>
  );
}

function RemoveProvider({ provider, ctx }: { provider: SpeechProviderEntry; ctx: ConfigSectionContext }) {
  const [confirming, setConfirming] = useState(false);
  const [removing, setRemoving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const tts = ctx.config.speech.tts;

  if (provider.used_by.length > 0) {
    const names = provider.used_by.map((id) => agentLabel(ctx.config, id)).join(", ");
    return (
      <p className="config-card-foot">
        Cannot be removed while used by {names}. Change the voice provider of these agents first.
      </p>
    );
  }

  const remove = async () => {
    setRemoving(true);
    setError(null);
    try {
      await ctx.onPatch({ kind: "speech" }, removeProviderPatch(tts, provider.id));
    } catch (caught) {
      if (caught instanceof ConfigConflictError) {
        setError("The config changed elsewhere. Check the latest values and try again.");
        ctx.onReload();
      } else {
        setError(caught instanceof Error ? caught.message : String(caught));
      }
      setRemoving(false);
    }
  };

  return (
    <div className="config-remove">
      {error && (
        <div className="run-error" role="alert">
          {error}
        </div>
      )}
      {confirming && ctx.editing === null ? (
        <>
          <span>
            Remove {provider.id}?
            {tts.default_provider === provider.id &&
              " It is the default, so voices that rely on the default stop working."}
          </span>
          <Button variant="secondary" type="button" onClick={() => setConfirming(false)} disabled={removing}>
            Keep
          </Button>
          <Button variant="danger" type="button" onClick={() => void remove()} busy={removing}>
            Confirm removal
          </Button>
        </>
      ) : (
        <Button
          variant="danger"
          type="button"
          onClick={() => setConfirming(true)}
          disabled={ctx.editing !== null}
          aria-label={`Remove ${provider.id}`}
        >
          Remove
        </Button>
      )}
    </div>
  );
}

/** How an agent's voice reads in its card. */
export function VoiceRow({ voice }: { voice: AgentVoice | null }) {
  if (!voice) return <Row label="Voice" value={<None />} />;
  return (
    <Row
      label="Voice"
      value={
        <>
          <span className="muted-strong">{voice.file != null ? "File" : "Preset"}</span>{" "}
          <code>{voice.file ?? voice.preset}</code>
          {voice.file_exists === false && <span className="value-tag warning">File missing</span>}
        </>
      }
      sub={
        voice.effective_provider
          ? `Provider ${voice.effective_provider}${voice.provider ? "" : " (default)"}`
          : "No provider, so this voice cannot be used"
      }
    />
  );
}
