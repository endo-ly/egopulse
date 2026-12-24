//! Shared fakes for speech tests across the runtime crate.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use egopulse_core::config::{
    AgentId, AgentVoiceConfig, Config, SpeechConfig, TtsConfig, TtsProviderConfig, TtsProviderId,
};
use egopulse_core::error::SpeechError;
use egopulse_core::ports::speech::{SpeechSynthesizer, SynthesisRequest, SynthesizedAudio};
use egopulse_core::test_support::test_config;

use super::service::SynthesizerFactory;

/// Config whose default agent speaks with a file voice through provider
/// `fake`. The voice file itself is written by [`write_voice_file`].
pub(crate) fn speech_config(dir: &Path) -> Config {
    let mut config = test_config(dir.to_str().expect("utf8"));
    config.speech = SpeechConfig {
        tts: Some(TtsConfig {
            default_provider: Some(TtsProviderId::new("fake")),
            max_concurrency: 1,
            max_chunk_chars: 220,
            cache_max_bytes: 10 * 1024 * 1024,
            providers: HashMap::from([(
                TtsProviderId::new("fake"),
                TtsProviderConfig::Command {
                    command: vec!["fake-tts".to_string()],
                    timeout_secs: 60,
                    options: BTreeMap::new(),
                },
            )]),
        }),
    };
    config
        .agents
        .get_mut(&AgentId::new("default"))
        .expect("default agent")
        .voice = Some(AgentVoiceConfig {
        file: Some("voice.gguf".to_string()),
        preset: None,
        provider: None,
    });
    config
}

/// Creates the file behind the default agent's voice.
pub(crate) fn write_voice_file(config: &Config) {
    let voice_dir = config.agent_voice_dir(&AgentId::new("default"));
    std::fs::create_dir_all(&voice_dir).expect("voice dir");
    std::fs::write(voice_dir.join("voice.gguf"), b"voice-bytes").expect("voice file");
}

/// Minimal PCM WAV used as fake provider output.
pub(crate) fn wav_bytes() -> Vec<u8> {
    let data_len: u32 = 320;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&8000u32.to_le_bytes());
    bytes.extend_from_slice(&16000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(44 + data_len as usize, 0);
    bytes
}

/// Controllable synthesis behavior shared by every fake built from one
/// factory product: synthesis waits on a gate until opened (or the token
/// is cancelled), shutdown can be blocked, and lifecycle events are
/// observable through watches.
#[derive(Clone)]
pub(crate) struct FakeControl {
    calls: Arc<AtomicUsize>,
    last_request: Arc<Mutex<Option<SynthesisRequest>>>,
    started: Arc<watch::Sender<usize>>,
    shutdown_entered: Arc<watch::Sender<usize>>,
    shutdowns: Arc<watch::Sender<usize>>,
    cancelled: Arc<watch::Sender<usize>>,
    gate: Arc<watch::Sender<bool>>,
    shutdown_gate: Arc<watch::Sender<bool>>,
    supports_continuation: Arc<AtomicBool>,
    panics: bool,
    mp3: bool,
}

impl FakeControl {
    pub(crate) fn new(panics: bool, mp3: bool, gate_open: bool) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            last_request: Arc::new(Mutex::new(None)),
            started: Arc::new(watch::channel(0).0),
            shutdown_entered: Arc::new(watch::channel(0).0),
            shutdowns: Arc::new(watch::channel(0).0),
            cancelled: Arc::new(watch::channel(0).0),
            gate: Arc::new(watch::channel(gate_open).0),
            shutdown_gate: Arc::new(watch::channel(true).0),
            supports_continuation: Arc::new(AtomicBool::new(false)),
            panics,
            mp3,
        }
    }

    /// Declares whether fake synthesizers built from this control claim
    /// continuation support.
    pub(crate) fn set_continuation_support(&self, supports: bool) {
        self.supports_continuation.store(supports, Ordering::SeqCst);
    }

    pub(crate) fn open_gate(&self) {
        // `send_modify` stores the value even before any receiver exists,
        // unlike `send`, which fails while the channel has no receivers.
        self.gate.send_modify(|open| *open = true);
    }

    /// Holds future `shutdown` calls open until [`Self::open_shutdowns`].
    pub(crate) fn block_shutdowns(&self) {
        self.shutdown_gate.send_modify(|open| *open = false);
    }

    pub(crate) fn open_shutdowns(&self) {
        self.shutdown_gate.send_modify(|open| *open = true);
    }

    pub(crate) fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The request the synthesizer received most recently.
    pub(crate) fn last_request(&self) -> SynthesisRequest {
        self.last_request
            .lock()
            .expect("last request lock")
            .clone()
            .expect("a request was received")
    }

    pub(crate) fn shutdown_count(&self) -> usize {
        *self.shutdowns.borrow()
    }

    pub(crate) async fn wait_started(&self, count: usize) {
        let mut rx = self.started.subscribe();
        rx.wait_for(|value| *value >= count).await.expect("started");
    }

    pub(crate) async fn wait_shutdowns(&self, count: usize) {
        let mut rx = self.shutdowns.subscribe();
        rx.wait_for(|value| *value >= count)
            .await
            .expect("shutdown");
    }

    pub(crate) async fn wait_shutdown_entered(&self, count: usize) {
        let mut rx = self.shutdown_entered.subscribe();
        rx.wait_for(|value| *value >= count)
            .await
            .expect("shutdown entered");
    }

    pub(crate) async fn wait_cancelled(&self, count: usize) {
        let mut rx = self.cancelled.subscribe();
        rx.wait_for(|value| *value >= count)
            .await
            .expect("cancelled");
    }
}

/// Fake synthesizer driven by a [`FakeControl`].
pub(crate) struct FakeSynth(FakeControl);

#[async_trait]
impl SpeechSynthesizer for FakeSynth {
    fn supports_continuation(&self) -> bool {
        self.0.supports_continuation.load(Ordering::SeqCst)
    }

    async fn synthesize(
        &self,
        req: SynthesisRequest,
        cancel: CancellationToken,
    ) -> Result<SynthesizedAudio, SpeechError> {
        let control = &self.0;
        *control.last_request.lock().expect("last request lock") = Some(req);
        control.calls.fetch_add(1, Ordering::SeqCst);
        control.started.send_modify(|count| *count += 1);
        if control.panics {
            panic!("fake synthesis panic");
        }
        let mut gate = control.gate.subscribe();
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                control.cancelled.send_modify(|count| *count += 1);
                return Err(SpeechError::Cancelled);
            }
            opened = gate.wait_for(|open| *open) => {
                opened.expect("the control keeps the gate alive");
            }
        }
        Ok(if control.mp3 {
            SynthesizedAudio {
                bytes: b"ID3fake".to_vec(),
                mime_type: "audio/mpeg".to_string(),
                extension: "mp3".to_string(),
            }
        } else {
            SynthesizedAudio {
                bytes: wav_bytes(),
                mime_type: "audio/wav".to_string(),
                extension: "wav".to_string(),
            }
        })
    }

    async fn shutdown(&self) {
        self.0.shutdown_entered.send_modify(|count| *count += 1);
        let mut gate = self.0.shutdown_gate.subscribe();
        let _ = gate.wait_for(|open| *open).await;
        self.0.shutdowns.send_modify(|count| *count += 1);
    }
}

/// Factory recording every built synthesizer's control in `controls`.
pub(crate) fn fake_factory(
    controls: Arc<Mutex<Vec<FakeControl>>>,
    panics: bool,
    mp3: bool,
    gate_open: bool,
) -> SynthesizerFactory {
    Arc::new(move |_config: &TtsProviderConfig| {
        let control = FakeControl::new(panics, mp3, gate_open);
        controls
            .lock()
            .expect("factory controls lock")
            .push(control.clone());
        Arc::new(FakeSynth(control)) as Arc<dyn SpeechSynthesizer>
    })
}
