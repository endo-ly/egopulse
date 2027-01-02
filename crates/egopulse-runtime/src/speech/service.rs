//! [`SpeechService`]: synthesis orchestration over the provider ports.
//!
//! The service owns provider construction (rebuilt when the speech section
//! of the configuration changes), a concurrency semaphore, per-key
//! single-flight synthesis with waiter-counted cancellation, the on-disk
//! audio cache, and the table of speech plans handed to the Web UI.
//!
//! Cancellation contract: no method accepts a cancellation token. Dropping
//! the future returned by a synthesis method detaches that caller; when the
//! last concurrent caller for a chunk drops its future, the shared
//! synthesis for that chunk is cancelled.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use futures_util::FutureExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use egopulse_core::assets::AssetStore;
use egopulse_core::config::manager::ConfigSnapshot;
use egopulse_core::config::{
    AgentId, ConfigManager, ResolvedAgentSpeech, TtsConfig, TtsProviderConfig, TtsProviderId,
};
use egopulse_core::conversation::ConversationScope;
use egopulse_core::error::SpeechError;
use egopulse_core::ports::speech::{
    ContinuationContext, ResolvedVoice, SpeechSynthesizer, SynthesisRequest, SynthesizedAudio,
};
use egopulse_core::speech::text::{speakable_text, split_for_tts};
use egopulse_core::speech::wav::concat_wav_chunks;

use crate::lru::LruCache;

use super::cache_key::{cache_key, provider_fingerprint};
use super::plan::{PlanChunk, PlanTable, SpeechPlanRecord};
use super::providers;

pub(crate) type SynthesizerFactory =
    Arc<dyn Fn(&TtsProviderConfig) -> Arc<dyn SpeechSynthesizer> + Send + Sync>;

/// Upper bound on remembered voice-file hashes.
const VOICE_HASH_CACHE_LIMIT: usize = 64;
/// Heap buffer size used to stream voice files into the hash function.
const VOICE_HASH_BUFFER_BYTES: usize = 128 * 1024;

/// One chunk of a speech plan as handed to clients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechPlanChunk {
    /// Zero-based position of the chunk within the plan.
    pub index: usize,
    /// Cache key the chunk will be synthesized and stored under.
    pub asset_key: String,
    /// Whether the chunk is already available from the disk cache. Always
    /// `false` for secret-scope plans, which never touch the disk cache.
    pub ready: bool,
}

/// A resolved message speech plan: ordered chunks to synthesize on demand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeechPlan {
    /// Opaque plan identifier (`sp_<uuid>`) used to fetch chunks.
    pub plan_id: String,
    /// Agent whose voice the plan was resolved against.
    pub agent_id: String,
    /// Chunks in playback order.
    pub chunks: Vec<SpeechPlanChunk>,
}

/// One configuration generation: its providers plus the shared semaphore.
struct Generation {
    tts: Option<TtsConfig>,
    providers: HashMap<TtsProviderId, Arc<dyn SpeechSynthesizer>>,
    semaphore: Arc<Semaphore>,
}

impl Generation {
    fn build(tts: &Option<TtsConfig>, factory: &SynthesizerFactory) -> Self {
        let providers = tts
            .as_ref()
            .map(|config| {
                config
                    .providers
                    .iter()
                    .map(|(id, provider)| (id.clone(), factory(provider)))
                    .collect()
            })
            .unwrap_or_default();
        let permits = tts.as_ref().map_or(1, |config| config.max_concurrency);
        Self {
            tts: tts.clone(),
            providers,
            semaphore: Arc::new(Semaphore::new(permits)),
        }
    }

    async fn shutdown(&self) {
        for synthesizer in self.providers.values() {
            synthesizer.shutdown().await;
        }
    }
}

/// Identity of one in-flight synthesis. The generation keeps flights from
/// different configurations apart; the scope flag keeps secret synthesis
/// from joining (and being persisted by) a normal flight with the same key.
#[derive(Clone, PartialEq, Eq, Hash)]
struct FlightKey {
    generation: u64,
    secret: bool,
    asset_key: String,
}

/// Outcome shared by every waiter of one flight.
type SharedResult = Result<Arc<SynthesizedAudio>, SpeechError>;

/// One in-flight synthesis shared by all concurrent waiters for a key.
struct Flight {
    token: CancellationToken,
    result: watch::Sender<Option<SharedResult>>,
}

impl Flight {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            token: CancellationToken::new(),
            result: watch::channel(None).0,
        })
    }

    fn is_finished(&self) -> bool {
        self.result.borrow().is_some()
    }
}

/// A live flight plus its waiter count, kept in the service state table so
/// counts are only ever mutated under the state lock.
struct FlightEntry {
    flight: Arc<Flight>,
    waiters: usize,
}

/// Detaches one waiter from its flight when the caller's future is dropped.
///
/// The final waiter cancels the shared token so the flight stops waiting on
/// the semaphore and the provider aborts its work.
struct WaiterGuard {
    state: Arc<Mutex<State>>,
    key: FlightKey,
    flight: Arc<Flight>,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if self.flight.is_finished() {
            return;
        }
        let mut state = self.state.lock().expect("speech service state lock");
        let Some(entry) = state.flights.get_mut(&self.key) else {
            return;
        };
        if !Arc::ptr_eq(&entry.flight, &self.flight) {
            return;
        }
        entry.waiters = entry.waiters.saturating_sub(1);
        if entry.waiters == 0 {
            self.flight.token.cancel();
            state.flights.remove(&self.key);
        }
    }
}

struct State {
    generation: Arc<Generation>,
    generation_id: u64,
    revision: u64,
    shutdown: bool,
    flights: HashMap<FlightKey, FlightEntry>,
    plans: PlanTable,
}

/// Everything one flight needs to run: synthesizer, semaphore, cache, and
/// the request itself.
struct FlightWork {
    synthesizer: Arc<dyn SpeechSynthesizer>,
    semaphore: Arc<Semaphore>,
    assets: Arc<AssetStore>,
    request: SynthesisRequest,
    asset_key: String,
    cache_max_bytes: u64,
    scope: ConversationScope,
}

impl FlightWork {
    /// Executes the flight: cache check, semaphore acquisition, synthesis,
    /// and (for normal scope) persistence. Persistence failure is logged and
    /// does not fail the synthesis.
    async fn run(&self, token: &CancellationToken) -> SharedResult {
        if self.scope == ConversationScope::Normal
            && let Some(audio) = load_cached(&self.assets, &self.asset_key).await
        {
            return Ok(Arc::new(audio));
        }
        let permit = tokio::select! {
            biased;
            () = token.cancelled() => return Err(SpeechError::Cancelled),
            permit = self.semaphore.acquire() => {
                permit.expect("speech semaphore is never closed")
            }
        };
        let audio = self
            .synthesizer
            .synthesize(self.request.clone(), token.clone())
            .await?;
        drop(permit);
        if self.scope == ConversationScope::Normal {
            let assets = Arc::clone(&self.assets);
            let key = self.asset_key.clone();
            let stored = audio.clone();
            let max_bytes = self.cache_max_bytes;
            match tokio::task::spawn_blocking(move || {
                assets.persist_audio(&key, &stored, max_bytes)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "failed to persist synthesized speech to cache")
                }
                Err(error) => {
                    tracing::warn!(%error, "speech cache persist task failed")
                }
            }
        }
        Ok(Arc::new(audio))
    }
}

/// Loads one cached chunk; storage failures degrade to a cache miss so
/// synthesis can still proceed.
async fn load_cached(assets: &Arc<AssetStore>, asset_key: &str) -> Option<SynthesizedAudio> {
    let assets = Arc::clone(assets);
    let key = asset_key.to_string();
    match tokio::task::spawn_blocking(move || assets.load_audio(&key)).await {
        Ok(Ok(audio)) => audio,
        Ok(Err(error)) => {
            tracing::warn!(%error, "speech cache load failed");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "speech cache load task failed");
            None
        }
    }
}

struct VoiceHash {
    modified: SystemTime,
    len: u64,
    fingerprint: String,
}

/// Normalizes `text` and splits it into speakable chunks.
fn chunk_texts(text: &str, max_chars: usize) -> Result<Vec<String>, SpeechError> {
    let chunks = split_for_tts(&speakable_text(text), max_chars);
    if chunks.is_empty() {
        return Err(SpeechError::NoSpeakableText);
    }
    Ok(chunks)
}

/// Everything one synthesis needs from the current configuration generation.
struct ResolvedCall {
    resolved: ResolvedAgentSpeech,
    synthesizer: Arc<dyn SpeechSynthesizer>,
    semaphore: Arc<Semaphore>,
    generation_id: u64,
    cache_max_bytes: u64,
    max_chunk_chars: usize,
    provider_fingerprint: String,
    voice_fingerprint: String,
    options: BTreeMap<String, Value>,
}

impl ResolvedCall {
    fn chunk_key(&self, chunk_text: &str, continuation_key: Option<&str>) -> String {
        let options = Value::Object(self.options.clone().into_iter().collect());
        cache_key(
            self.resolved.provider_id.as_str(),
            &self.provider_fingerprint,
            &self.voice_fingerprint,
            chunk_text,
            &options,
            continuation_key,
        )
    }

    /// Builds plan chunks for `texts`, chaining each chunk's cache key to
    /// its predecessor's when the provider can continue a previous chunk.
    fn plan_chunks(&self, texts: Vec<String>) -> Vec<PlanChunk> {
        let supports = self.synthesizer.supports_continuation();
        let mut previous_key: Option<String> = None;
        texts
            .into_iter()
            .map(|text| {
                let continuation_key = if supports { previous_key.clone() } else { None };
                let asset_key = self.chunk_key(&text, continuation_key.as_deref());
                previous_key = Some(asset_key.clone());
                PlanChunk {
                    text,
                    asset_key,
                    continuation_key,
                }
            })
            .collect()
    }
}

/// Shared speech synthesis service: configuration tracking, single-flight
/// synthesis with waiter-counted cancellation, disk caching, and plan
/// management.
pub struct SpeechService {
    config_manager: Arc<ConfigManager>,
    assets: Arc<AssetStore>,
    factory: SynthesizerFactory,
    state: Arc<Mutex<State>>,
    voice_hashes: Arc<Mutex<LruCache<PathBuf, VoiceHash>>>,
    /// Flights and stale-generation shutdowns that `shutdown` must drain.
    /// Tasks are registered under the state lock, so none can slip in after
    /// `shutdown` has marked the state.
    tasks: TaskTracker,
}

impl SpeechService {
    /// Creates the service over the shared configuration manager and asset
    /// store, building synthesizers through the production provider factory.
    pub fn new(config_manager: Arc<ConfigManager>, assets: Arc<AssetStore>) -> Self {
        Self::with_factory(
            config_manager,
            assets,
            Arc::new(|config| providers::build_synthesizer(config)),
        )
    }

    /// Creates the service with a custom synthesizer factory.
    pub(crate) fn with_factory(
        config_manager: Arc<ConfigManager>,
        assets: Arc<AssetStore>,
        factory: SynthesizerFactory,
    ) -> Self {
        let snapshot = config_manager.current_blocking();
        let generation = Arc::new(Generation::build(&snapshot.config.speech.tts, &factory));
        Self {
            config_manager,
            assets,
            factory,
            state: Arc::new(Mutex::new(State {
                generation,
                generation_id: 0,
                revision: snapshot.revision,
                shutdown: false,
                flights: HashMap::new(),
                plans: PlanTable::default(),
            })),
            voice_hashes: Arc::new(Mutex::new(LruCache::new(VOICE_HASH_CACHE_LIMIT))),
            tasks: TaskTracker::new(),
        }
    }

    /// Splits `content` into a speech plan for `agent_id` and stores it for
    /// later per-chunk synthesis.
    ///
    /// Dropping the returned future before it completes abandons the call;
    /// planning has no shared work to cancel.
    ///
    /// # Errors
    ///
    /// Returns the resolution error when the agent has no usable voice,
    /// [`SpeechError::NoSpeakableText`] when nothing speakable remains,
    /// [`SpeechError::VoiceFileNotFound`] when a file-backed voice is
    /// missing, and [`SpeechError::PayloadTooLarge`] when the plan alone
    /// exceeds the retained-text bound.
    pub async fn plan_message_speech(
        &self,
        agent_id: &AgentId,
        content: &str,
        scope: ConversationScope,
    ) -> Result<SpeechPlan, SpeechError> {
        let call = self.resolve_call(agent_id).await?;
        let texts = chunk_texts(content, call.max_chunk_chars)?;
        let chunks = call.plan_chunks(texts);
        let keys: Vec<String> = chunks.iter().map(|chunk| chunk.asset_key.clone()).collect();
        let ready = match scope {
            ConversationScope::Secret => vec![false; keys.len()],
            ConversationScope::Normal => self.cache_hits(&keys).await,
        };
        let record = SpeechPlanRecord::new(agent_id.to_string(), scope, chunks);
        let plan_id = format!("sp_{}", uuid::Uuid::new_v4());
        self.state
            .lock()
            .expect("speech service state lock")
            .plans
            .insert(plan_id.clone(), record)?;
        tracing::info!(plan_id, chunks = keys.len(), "created speech plan");
        Ok(SpeechPlan {
            plan_id,
            agent_id: agent_id.to_string(),
            chunks: keys
                .into_iter()
                .zip(ready)
                .enumerate()
                .map(|(index, (asset_key, ready))| SpeechPlanChunk {
                    index,
                    asset_key,
                    ready,
                })
                .collect(),
        })
    }

    /// Synthesizes one chunk of a previously created plan.
    ///
    /// Dropping the returned future detaches this caller; the shared
    /// synthesis is cancelled only when its last waiter drops.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::PlanNotFound`] when the plan is unknown,
    /// expired, or its stored keys no longer match the current
    /// configuration, and [`SpeechError::ChunkOutOfRange`] for an index
    /// outside the plan.
    pub async fn synthesize_plan_chunk(
        &self,
        plan_id: &str,
        index: usize,
    ) -> Result<SynthesizedAudio, SpeechError> {
        let request = {
            let mut state = self.state.lock().expect("speech service state lock");
            state.plans.get_chunk(plan_id, index)?
        };
        let agent_id = AgentId::new(&request.agent_id);
        let call = self.resolve_call(&agent_id).await?;
        if call.chunk_key(
            &request.chunk.text,
            request.chunk.continuation_key.as_deref(),
        ) != request.chunk.asset_key
        {
            return Err(SpeechError::PlanNotFound {
                plan_id: plan_id.to_string(),
            });
        }
        let scope = request.scope;
        let mut chain = request.prefix;
        chain.push(request.chunk);
        let audios = self.synthesize_chain(&call, &chain, scope).await?;
        Ok(audios
            .into_iter()
            .last()
            .expect("chain contains the requested chunk"))
    }

    /// Synthesizes `text` into a single audio payload, joining WAV chunks
    /// when the text splits into several.
    ///
    /// Dropping the returned future detaches this caller; once no caller
    /// remains for a chunk, that chunk's shared synthesis is cancelled, and
    /// the first failing chunk stops the rest.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::NoSpeakableText`] when nothing speakable
    /// remains and propagates resolution and synthesis failures.
    pub async fn synthesize_text_concatenated(
        &self,
        agent_id: &AgentId,
        text: &str,
        scope: ConversationScope,
    ) -> Result<SynthesizedAudio, SpeechError> {
        let call = self.resolve_call(agent_id).await?;
        let texts = chunk_texts(text, call.max_chunk_chars)?;
        let chunks = call.plan_chunks(texts);
        let audios = self.synthesize_chain(&call, &chunks, scope).await?;
        concat_wav_chunks(&audios)
    }

    /// Synthesizes `chunks`, offering each chunk the previously synthesized
    /// one as continuation context when the provider can use it. Chaining
    /// forces sequential synthesis; providers without continuation keep
    /// synthesizing chunks in parallel. Earlier chunks are normally served
    /// from the shared cache, so a plan lookup for a late chunk does not
    /// resynthesize its prefix.
    async fn synthesize_chain(
        &self,
        call: &ResolvedCall,
        chunks: &[PlanChunk],
        scope: ConversationScope,
    ) -> Result<Vec<SynthesizedAudio>, SpeechError> {
        if !call.synthesizer.supports_continuation() {
            return futures_util::future::try_join_all(
                chunks
                    .iter()
                    .map(|chunk| self.synthesize_keyed(call, chunk, None, scope)),
            )
            .await;
        }
        let mut previous: Option<ContinuationContext> = None;
        let mut audios = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let continuation = previous.clone();
            let audio = self
                .synthesize_keyed(call, chunk, continuation, scope)
                .await?;
            previous = Some(ContinuationContext {
                text: chunk.text.clone(),
                audio: audio.clone(),
            });
            audios.push(audio);
        }
        Ok(audios)
    }

    /// Stops the service: cancels in-flight synthesis, shuts down the
    /// current providers, and rejects later calls without restarting any
    /// worker. Waits for tracked flight and stale-generation shutdown
    /// tasks to finish so no provider process outlives the call. Safe to
    /// call more than once.
    pub async fn shutdown(&self) {
        let generation = {
            let mut state = self.state.lock().expect("speech service state lock");
            state.shutdown = true;
            for (_, entry) in state.flights.drain() {
                entry.flight.token.cancel();
            }
            Arc::clone(&state.generation)
        };
        generation.shutdown().await;
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Returns the current snapshot, generation, and generation id,
    /// rebuilding the generation when the speech configuration changed.
    ///
    /// A revision bump whose speech section is unchanged keeps the running
    /// generation; a changed speech section swaps in a new generation and
    /// shuts the old one down without blocking the caller.
    fn refresh(&self) -> Result<(Arc<ConfigSnapshot>, Arc<Generation>, u64), SpeechError> {
        let mut state = self.state.lock().expect("speech service state lock");
        if state.shutdown {
            return Err(SpeechError::Cancelled);
        }
        // The snapshot is read under the state lock, so it can never lag
        // behind the generation this state already tracks.
        let snapshot = self.config_manager.current_blocking();
        if snapshot.revision != state.revision {
            if snapshot.config.speech.tts != state.generation.tts {
                let generation = Arc::new(Generation::build(
                    &snapshot.config.speech.tts,
                    &self.factory,
                ));
                let stale = std::mem::replace(&mut state.generation, generation);
                state.generation_id += 1;
                self.tasks.spawn(async move { stale.shutdown().await });
            }
            state.revision = snapshot.revision;
        }
        Ok((snapshot, Arc::clone(&state.generation), state.generation_id))
    }

    /// Resolves the agent's provider and voice against the current
    /// generation, including the voice fingerprint.
    async fn resolve_call(&self, agent_id: &AgentId) -> Result<ResolvedCall, SpeechError> {
        let (snapshot, generation, generation_id) = self.refresh()?;
        let resolved = snapshot.config.resolve_speech_tts_for_agent(agent_id)?;
        let tts = snapshot
            .config
            .speech
            .tts
            .as_ref()
            .ok_or(SpeechError::NotConfigured)?;
        let synthesizer = generation
            .providers
            .get(&resolved.provider_id)
            .cloned()
            .ok_or(SpeechError::NotConfigured)?;
        let voice_fingerprint = self.voice_fingerprint(&resolved).await?;
        Ok(ResolvedCall {
            provider_fingerprint: provider_fingerprint(&resolved.provider),
            voice_fingerprint,
            options: provider_options(&resolved.provider),
            cache_max_bytes: tts.cache_max_bytes,
            max_chunk_chars: tts.max_chunk_chars,
            resolved,
            synthesizer,
            semaphore: Arc::clone(&generation.semaphore),
            generation_id,
        })
    }

    /// Computes the voice fingerprint for a resolved voice.
    ///
    /// OpenAI-compatible providers send only a file voice's stem, so its
    /// fingerprint is stem-based and works when the file is absent. Every
    /// other provider consumes the file itself and requires it to exist.
    async fn voice_fingerprint(
        &self,
        resolved: &ResolvedAgentSpeech,
    ) -> Result<String, SpeechError> {
        match &resolved.voice {
            ResolvedVoice::Preset(name) => Ok(format!("preset:{name}")),
            ResolvedVoice::File(path) => {
                if matches!(resolved.provider, TtsProviderConfig::OpenaiSpeech { .. }) {
                    let stem = path
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    return Ok(format!("file-stem:{stem}"));
                }
                let path = path.clone();
                let cache = Arc::clone(&self.voice_hashes);
                tokio::task::spawn_blocking(move || hash_voice_file(&path, &cache))
                    .await
                    .map_err(|error| SpeechError::ProviderFailed(format!("join failed: {error}")))?
            }
        }
    }

    /// Reports which keys are present in the disk cache, in one blocking
    /// pass over the asset store.
    async fn cache_hits(&self, keys: &[String]) -> Vec<bool> {
        let assets = Arc::clone(&self.assets);
        let keys = keys.to_vec();
        let count = keys.len();
        let hits = tokio::task::spawn_blocking(move || {
            keys.iter()
                .map(|key| match assets.audio_exists(key) {
                    Ok(exists) => exists,
                    Err(error) => {
                        tracing::warn!(%error, "speech cache lookup failed");
                        false
                    }
                })
                .collect::<Vec<bool>>()
        })
        .await;
        hits.unwrap_or_else(|error| {
            tracing::warn!(%error, "speech cache lookup task failed");
            vec![false; count]
        })
    }

    /// Synthesizes one chunk through the single-flight table. The disk
    /// cache is consulted inside the flight so concurrent callers cannot
    /// slip between the check and the registration.
    async fn synthesize_keyed(
        &self,
        call: &ResolvedCall,
        chunk: &PlanChunk,
        continuation: Option<ContinuationContext>,
        scope: ConversationScope,
    ) -> Result<SynthesizedAudio, SpeechError> {
        let key = FlightKey {
            generation: call.generation_id,
            secret: scope == ConversationScope::Secret,
            asset_key: chunk.asset_key.clone(),
        };
        let waiter = self.join_flight(call, &key, chunk, continuation, scope)?;
        let mut receiver = waiter.flight.result.subscribe();
        let result = receiver
            .wait_for(|value| value.is_some())
            .await
            .expect("the waiter keeps the flight and its sender alive")
            .clone()
            .expect("wait_for matched a completed flight result");
        result.map(|audio| (*audio).clone())
    }

    /// Joins the flight for `key`, or creates one and spawns its synthesis.
    ///
    /// Cancelling a flight removes it from the table under the same lock, so
    /// a flight found here is always safe to join.
    fn join_flight(
        &self,
        call: &ResolvedCall,
        key: &FlightKey,
        chunk: &PlanChunk,
        continuation: Option<ContinuationContext>,
        scope: ConversationScope,
    ) -> Result<WaiterGuard, SpeechError> {
        let guard = |flight: &Arc<Flight>| WaiterGuard {
            state: Arc::clone(&self.state),
            key: key.clone(),
            flight: Arc::clone(flight),
        };
        let mut state = self.state.lock().expect("speech service state lock");
        if state.shutdown {
            return Err(SpeechError::Cancelled);
        }
        if let Some(entry) = state.flights.get_mut(key) {
            entry.waiters += 1;
            return Ok(guard(&entry.flight));
        }
        let flight = Flight::new();
        state.flights.insert(
            key.clone(),
            FlightEntry {
                flight: Arc::clone(&flight),
                waiters: 1,
            },
        );
        let work = FlightWork {
            synthesizer: Arc::clone(&call.synthesizer),
            semaphore: Arc::clone(&call.semaphore),
            assets: Arc::clone(&self.assets),
            request: SynthesisRequest {
                text: chunk.text.clone(),
                voice: call.resolved.voice.clone(),
                options: call.options.clone(),
                continuation,
            },
            asset_key: key.asset_key.clone(),
            cache_max_bytes: call.cache_max_bytes,
            scope,
        };
        self.spawn_flight(key.clone(), Arc::clone(&flight), work);
        Ok(guard(&flight))
    }

    /// Runs one flight in a tracked task and publishes the shared outcome.
    /// A panicking task publishes a provider failure instead of stranding
    /// its waiters.
    fn spawn_flight(&self, key: FlightKey, flight: Arc<Flight>, work: FlightWork) {
        let state = Arc::clone(&self.state);
        self.tasks.spawn(async move {
            let outcome = AssertUnwindSafe(work.run(&flight.token))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| {
                    Err(SpeechError::ProviderFailed(
                        "speech synthesis panicked".to_string(),
                    ))
                });
            // `send` would discard the outcome when no waiter has subscribed yet.
            flight.result.send_replace(Some(outcome));
            let mut state = state.lock().expect("speech service state lock");
            if state
                .flights
                .get(&key)
                .is_some_and(|entry| Arc::ptr_eq(&entry.flight, &flight))
            {
                state.flights.remove(&key);
            }
        });
    }
}

/// Hashes a voice file by streaming it (voice models can be hundreds of
/// megabytes), reusing the cached fingerprint while the file's
/// `(mtime, len)` is unchanged.
fn hash_voice_file(
    path: &PathBuf,
    cache: &Mutex<LruCache<PathBuf, VoiceHash>>,
) -> Result<String, SpeechError> {
    let map_io = |error: std::io::Error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SpeechError::VoiceFileNotFound { path: path.clone() }
        } else {
            SpeechError::Io(Arc::new(error))
        }
    };
    let mut file = std::fs::File::open(path).map_err(map_io)?;
    let metadata = file.metadata().map_err(map_io)?;
    let modified = metadata.modified().map_err(map_io)?;
    {
        let mut cache = cache.lock().expect("voice hash cache lock");
        if let Some(entry) = cache.get(path)
            && entry.modified == modified
            && entry.len == metadata.len()
        {
            return Ok(entry.fingerprint.clone());
        }
    }
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; VOICE_HASH_BUFFER_BYTES];
    loop {
        let read = file.read(&mut buffer).map_err(map_io)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let fingerprint = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let mut cache = cache.lock().expect("voice hash cache lock");
    cache.insert(
        path.clone(),
        VoiceHash {
            modified,
            len: metadata.len(),
            fingerprint: fingerprint.clone(),
        },
    );
    Ok(fingerprint)
}

fn provider_options(config: &TtsProviderConfig) -> BTreeMap<String, Value> {
    match config {
        TtsProviderConfig::Command { options, .. }
        | TtsProviderConfig::Worker { options, .. }
        | TtsProviderConfig::OpenaiSpeech { options, .. } => options.clone(),
    }
}

#[cfg(test)]
mod tests;
