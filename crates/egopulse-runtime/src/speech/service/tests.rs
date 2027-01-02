use super::*;

use std::time::Duration;

use egopulse_core::config::{Config, secret_ref::ResolvedValue};

use crate::speech::test_support::{self, FakeControl, fake_factory};

fn speech_config(dir: &std::path::Path, with_voice_file: bool) -> Config {
    let config = test_support::speech_config(dir);
    if with_voice_file {
        test_support::write_voice_file(&config);
    }
    config
}

type Controls = Arc<Mutex<Vec<FakeControl>>>;

fn service_for(
    config: &Config,
    controls: Controls,
    panics: bool,
    mp3: bool,
) -> (Arc<SpeechService>, Arc<AssetStore>, Arc<ConfigManager>) {
    let manager = Arc::new(ConfigManager::new(config.clone(), None));
    let assets = Arc::new(AssetStore::new(&config.assets_dir()).expect("asset store"));
    let service = Arc::new(SpeechService::with_factory(
        Arc::clone(&manager),
        Arc::clone(&assets),
        fake_factory(controls, panics, mp3, false),
    ));
    (service, assets, manager)
}

/// File-backed manager so tests can publish new revisions like production.
fn file_service(
    config: &Config,
    dir: &std::path::Path,
    controls: Controls,
) -> (Arc<SpeechService>, Arc<AssetStore>, Arc<ConfigManager>) {
    let path = dir.join("egopulse.config.yaml");
    let mut config = config.clone();
    config
        .channels
        .get_mut(&egopulse_core::config::ChannelName::new("web"))
        .expect("test web channel")
        .enabled = Some(false);
    egopulse_core::config::persist::save_config_with_secrets(&config, &path).expect("save config");
    let assets = Arc::new(AssetStore::new(&config.assets_dir()).expect("asset store"));
    let manager = Arc::new(ConfigManager::new(config, Some(&path)));
    let service = Arc::new(SpeechService::with_factory(
        Arc::clone(&manager),
        Arc::clone(&assets),
        fake_factory(controls, false, false, false),
    ));
    (service, assets, manager)
}

fn only_control(controls: &Mutex<Vec<FakeControl>>) -> FakeControl {
    controls.lock().expect("controls lock")[0].clone()
}

fn default_agent() -> AgentId {
    AgentId::new("default")
}

/// Waits until the service state shows `count` waiters on the flight for
/// `asset_key`, so tests synchronize on the join itself rather than on
/// timing. Bounded so a broken join fails instead of hanging.
async fn wait_for_waiters(service: &SpeechService, key: &FlightKey, count: usize) {
    let wait = async {
        loop {
            {
                let state = service.state.lock().expect("state lock");
                let joined = state
                    .flights
                    .get(key)
                    .is_some_and(|entry| entry.waiters == count);
                if joined {
                    return;
                }
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("flight waiters never reached {count}"));
}

/// Waits until the service state holds `count` live flights.
async fn wait_for_flights(service: &SpeechService, count: usize) {
    let wait = async {
        loop {
            {
                let state = service.state.lock().expect("state lock");
                if state.flights.len() == count {
                    return;
                }
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("flight count never reached {count}"));
}

/// The flight key a secret-scope plan chunk synthesizes under.
fn secret_key(plan: &SpeechPlan, generation: u64) -> FlightKey {
    FlightKey {
        generation,
        secret: true,
        asset_key: plan.chunks[0].asset_key.clone(),
    }
}

#[tokio::test]
async fn single_flight_shares_one_synthesis_across_waiters() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    let plan = service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Secret)
        .await
        .expect("plan");
    let key = secret_key(&plan, 0);

    // Act
    let mut handles = Vec::new();
    for _ in 0..3 {
        let service = Arc::clone(&service);
        let plan_id = plan.plan_id.clone();
        handles.push(tokio::spawn(async move {
            service.synthesize_plan_chunk(&plan_id, 0).await
        }));
    }
    // Every waiter must be joined before the gate opens; otherwise a late
    // waiter could legitimately start a second synthesis.
    wait_for_waiters(&service, &key, 3).await;
    control.wait_started(1).await;
    control.open_gate();
    let results: Vec<_> = futures_util::future::join_all(handles)
        .await
        .into_iter()
        .map(|handle| handle.expect("waiter task"))
        .collect();

    // Assert
    assert!(results.iter().all(|result| result.is_ok()), "{results:?}");
    assert_eq!(
        control.call_count(),
        1,
        "concurrent waiters must share one synthesis"
    );
}

#[tokio::test]
async fn one_waiter_leaving_keeps_shared_synthesis_running() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    let plan = service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Secret)
        .await
        .expect("plan");
    let key = secret_key(&plan, 0);

    // Act
    let leaving = {
        let service = Arc::clone(&service);
        let plan_id = plan.plan_id.clone();
        tokio::spawn(async move { service.synthesize_plan_chunk(&plan_id, 0).await })
    };
    let staying = {
        let service = Arc::clone(&service);
        let plan_id = plan.plan_id.clone();
        tokio::spawn(async move { service.synthesize_plan_chunk(&plan_id, 0).await })
    };
    wait_for_waiters(&service, &key, 2).await;
    control.wait_started(1).await;
    leaving.abort();
    assert!(leaving.await.is_err(), "aborted waiter task must end");
    // The abort dropped one future; the guard must have detached exactly
    // that waiter while the flight keeps running for the other.
    wait_for_waiters(&service, &key, 1).await;
    control.open_gate();
    let result = staying.await.expect("staying task");

    // Assert
    let audio = result.expect("remaining waiter still receives audio");
    assert_eq!(audio.extension, "wav");
    assert_eq!(control.call_count(), 1);
}

#[tokio::test]
async fn all_waiters_leaving_cancels_and_a_later_request_succeeds() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    let plan = service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Secret)
        .await
        .expect("plan");
    let key = secret_key(&plan, 0);

    // Act
    let waiter = {
        let service = Arc::clone(&service);
        let plan_id = plan.plan_id.clone();
        tokio::spawn(async move { service.synthesize_plan_chunk(&plan_id, 0).await })
    };
    wait_for_waiters(&service, &key, 1).await;
    control.wait_started(1).await;
    waiter.abort();
    assert!(waiter.await.is_err(), "aborted waiter task must end");
    control.wait_cancelled(1).await;
    control.open_gate();
    let audio = service
        .synthesize_plan_chunk(&plan.plan_id, 0)
        .await
        .expect("request after cancellation succeeds");

    // Assert
    assert_eq!(audio.extension, "wav");
    assert_eq!(
        control.call_count(),
        2,
        "the retry must start a fresh synthesis"
    );
}

#[tokio::test]
async fn max_concurrency_limits_parallel_synthesis() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = speech_config(dir.path(), true);
    config.speech.tts.as_mut().expect("tts").max_concurrency = 2;
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);

    // Act
    let mut handles = Vec::new();
    for index in 0..5 {
        let service = Arc::clone(&service);
        handles.push(tokio::spawn(async move {
            service
                .synthesize_text_concatenated(
                    &default_agent(),
                    &format!("異なるテキストです {index}"),
                    ConversationScope::Normal,
                )
                .await
        }));
    }
    // All five chunks must be in flight (spawned tasks queued on the
    // semaphore) before asserting that only two entered synthesis.
    wait_for_flights(&service, 5).await;
    control.wait_started(2).await;
    // Give every spawned flight task ample opportunity to run: with the
    // semaphore removed they would all enter synthesis here and the
    // assertion below would fail.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }

    // Assert: the gate is still closed, so the other three flights are
    // queued on the semaphore and have not synthesized.
    assert_eq!(control.call_count(), 2);

    // Act
    control.open_gate();
    let results: Vec<_> = futures_util::future::join_all(handles)
        .await
        .into_iter()
        .map(|handle| handle.expect("synthesis task"))
        .collect();

    assert!(results.iter().all(|result| result.is_ok()), "{results:?}");
    assert_eq!(control.call_count(), 5);
}

#[tokio::test]
async fn secret_scope_never_touches_disk_cache_and_normal_scope_persists() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    control.open_gate();

    // Act: secret plan and synthesis.
    let secret_plan = service
        .plan_message_speech(&default_agent(), "秘密の文。", ConversationScope::Secret)
        .await
        .expect("secret plan");
    assert!(
        !secret_plan.chunks[0].ready,
        "secret plans never report ready"
    );
    service
        .synthesize_plan_chunk(&secret_plan.plan_id, 0)
        .await
        .expect("secret synthesis");

    // Assert
    assert!(
        !assets
            .audio_exists(&secret_plan.chunks[0].asset_key)
            .expect("exists check"),
        "secret audio must not be persisted"
    );

    // Act: normal plan and synthesis.
    let normal_plan = service
        .plan_message_speech(&default_agent(), "通常の文。", ConversationScope::Normal)
        .await
        .expect("normal plan");
    assert!(!normal_plan.chunks[0].ready);
    service
        .synthesize_plan_chunk(&normal_plan.plan_id, 0)
        .await
        .expect("normal synthesis");

    // Assert
    assert!(
        assets
            .load_audio(&normal_plan.chunks[0].asset_key)
            .expect("load")
            .is_some(),
        "normal audio must be persisted"
    );
    let replanned = service
        .plan_message_speech(&default_agent(), "通常の文。", ConversationScope::Normal)
        .await
        .expect("replan");
    assert!(replanned.chunks[0].ready, "cached chunk must report ready");
}

#[tokio::test]
async fn synthesizer_receives_the_chunk_text_voice_and_provider_options() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = speech_config(dir.path(), true);
    let options = BTreeMap::from([("seed".to_string(), Value::from(7))]);
    let tts = config.speech.tts.as_mut().expect("tts");
    tts.providers.insert(
        TtsProviderId::new("fake"),
        TtsProviderConfig::Worker {
            command: vec!["fake-tts".to_string()],
            idle_timeout_secs: 300,
            timeout_secs: 60,
            options: options.clone(),
        },
    );
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    control.open_gate();

    // Act
    service
        .synthesize_text_concatenated(
            &default_agent(),
            "**こんにちは。**",
            ConversationScope::Normal,
        )
        .await
        .expect("synthesis");

    // Assert
    let request = control.last_request();
    assert_eq!(request.text, "こんにちは。");
    assert_eq!(
        request.voice,
        ResolvedVoice::File(config.agent_voice_dir(&default_agent()).join("voice.gguf"))
    );
    assert_eq!(request.options, options);
}

#[tokio::test]
async fn replacing_the_voice_file_stops_reusing_its_cached_audio() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    only_control(&controls).open_gate();
    let agent = default_agent();
    let plan = || service.plan_message_speech(&agent, "こんにちは。", ConversationScope::Normal);
    let first = plan().await.expect("first plan");
    service
        .synthesize_plan_chunk(&first.plan_id, 0)
        .await
        .expect("synthesis");
    assert!(plan().await.expect("cached plan").chunks[0].ready);

    // Act
    std::fs::write(
        config.agent_voice_dir(&default_agent()).join("voice.gguf"),
        b"another voice",
    )
    .expect("replace voice file");
    let replaced = plan().await.expect("plan after replacement");

    // Assert
    assert_ne!(replaced.chunks[0].asset_key, first.chunks[0].asset_key);
    assert!(!replaced.chunks[0].ready);
}

#[tokio::test]
async fn cache_failure_during_persist_does_not_fail_synthesis() {
    // Arrange: replace the audio directory with a regular file so every
    // store operation fails.
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    control.open_gate();
    let audio_dir = config.assets_dir().join("audio");
    std::fs::remove_dir_all(&audio_dir).expect("remove audio dir");
    std::fs::write(&audio_dir, b"not a directory").expect("audio file");

    // Act
    let audio = service
        .synthesize_text_concatenated(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await
        .expect("synthesis succeeds despite cache failure");

    // Assert
    assert_eq!(audio.extension, "wav");
    assert_eq!(control.call_count(), 1);
}

#[tokio::test]
async fn unrelated_config_change_keeps_the_running_generation() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, manager) = file_service(&config, dir.path(), Arc::clone(&controls));
    let control = only_control(&controls);
    let snapshot = manager.current_blocking();
    let mut candidate = snapshot.config.clone();
    candidate.timezone = "Asia/Tokyo".to_string();
    manager
        .apply_candidate(candidate, Some(&snapshot.fingerprint))
        .expect("apply unrelated change");

    // Act
    service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await
        .expect("plan after unrelated change");

    // Assert
    assert_eq!(
        controls.lock().expect("controls lock").len(),
        1,
        "no provider rebuild"
    );
    assert_eq!(
        control.shutdown_count(),
        0,
        "running worker must not be shut down"
    );
}

#[tokio::test]
async fn speech_config_change_shuts_down_the_old_generation() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, manager) = file_service(&config, dir.path(), Arc::clone(&controls));
    let old_control = only_control(&controls);
    let snapshot = manager.current_blocking();
    let mut candidate = snapshot.config.clone();
    candidate.speech.tts.as_mut().expect("tts").max_concurrency = 3;
    manager
        .apply_candidate(candidate, Some(&snapshot.fingerprint))
        .expect("apply speech change");

    // Act
    service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await
        .expect("plan after speech change");
    old_control.wait_shutdowns(1).await;

    // Assert
    assert_eq!(
        controls.lock().expect("controls lock").len(),
        2,
        "a new generation must be built"
    );
}

#[tokio::test]
async fn shutdown_waits_for_stale_generation_shutdown_to_finish() {
    // Arrange: hold the old generation's shutdown open.
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, manager) = file_service(&config, dir.path(), Arc::clone(&controls));
    let old_control = only_control(&controls);
    old_control.block_shutdowns();
    let snapshot = manager.current_blocking();
    let mut candidate = snapshot.config.clone();
    candidate.speech.tts.as_mut().expect("tts").max_concurrency = 3;
    manager
        .apply_candidate(candidate, Some(&snapshot.fingerprint))
        .expect("apply speech change");
    service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await
        .expect("plan after speech change");
    old_control.wait_shutdown_entered(1).await;

    // Act
    let service = Arc::clone(&service);
    let shutting_down = tokio::spawn(async move { service.shutdown().await });
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }

    // Assert: service shutdown cannot complete while the tracked
    // stale-generation shutdown is still blocked.
    assert!(
        !shutting_down.is_finished(),
        "shutdown must wait for tracked tasks"
    );
    assert_eq!(old_control.shutdown_count(), 0);

    // Act
    old_control.open_shutdowns();
    shutting_down.await.expect("shutdown task");

    // Assert
    assert_eq!(old_control.shutdown_count(), 1);
}

#[tokio::test]
async fn stale_plan_after_speech_change_returns_plan_not_found() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, manager) = file_service(&config, dir.path(), Arc::clone(&controls));
    let plan = service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await
        .expect("plan");
    let snapshot = manager.current_blocking();
    let mut candidate = snapshot.config.clone();
    let tts = candidate.speech.tts.as_mut().expect("tts");
    let provider = tts
        .providers
        .get_mut(&TtsProviderId::new("fake"))
        .expect("fake provider");
    *provider = TtsProviderConfig::Command {
        command: vec!["other-tts".to_string()],
        timeout_secs: 60,
        options: BTreeMap::new(),
    };
    manager
        .apply_candidate(candidate, Some(&snapshot.fingerprint))
        .expect("apply provider change");

    // Act
    let result = service.synthesize_plan_chunk(&plan.plan_id, 0).await;

    // Assert: the stored key belongs to the old provider definition.
    assert!(
        matches!(result, Err(SpeechError::PlanNotFound { ref plan_id }) if plan_id == &plan.plan_id),
        "{result:?}"
    );
}

#[tokio::test]
async fn shutdown_cancels_in_flight_work_and_rejects_later_calls() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    let in_flight = {
        let service = Arc::clone(&service);
        tokio::spawn(async move {
            service
                .synthesize_text_concatenated(
                    &default_agent(),
                    "こんにちは。",
                    ConversationScope::Normal,
                )
                .await
        })
    };
    control.wait_started(1).await;

    // Act
    service.shutdown().await;
    let result = in_flight.await.expect("in-flight task");

    // Assert
    assert!(matches!(result, Err(SpeechError::Cancelled)), "{result:?}");
    let later = service
        .synthesize_text_concatenated(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await;
    assert!(matches!(later, Err(SpeechError::Cancelled)), "{later:?}");
    assert_eq!(
        control.call_count(),
        1,
        "shutdown must not restart synthesis"
    );
    service.shutdown().await;
}

#[tokio::test]
async fn panicking_synthesizer_fails_waiters_instead_of_stranding_them() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), true, false);
    only_control(&controls).open_gate();

    // Act
    let result = service
        .synthesize_text_concatenated(&default_agent(), "こんにちは。", ConversationScope::Secret)
        .await;

    // Assert
    assert!(
        matches!(result, Err(SpeechError::ProviderFailed(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn concatenated_empty_text_is_no_speakable_text() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);

    // Act
    let result = service
        .synthesize_text_concatenated(
            &default_agent(),
            "```\ncode only\n```",
            ConversationScope::Normal,
        )
        .await;

    // Assert
    assert!(
        matches!(result, Err(SpeechError::NoSpeakableText)),
        "{result:?}"
    );
    assert_eq!(only_control(&controls).call_count(), 0);
}

#[tokio::test]
async fn concatenated_non_wav_chunks_are_rejected() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = speech_config(dir.path(), true);
    config.speech.tts.as_mut().expect("tts").max_chunk_chars = 20;
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, true);
    only_control(&controls).open_gate();

    // Act
    let result = service
        .synthesize_text_concatenated(
            &default_agent(),
            "これは最初の文です。これは二番目の文です。",
            ConversationScope::Secret,
        )
        .await;

    // Assert
    assert!(
        matches!(
            result,
            Err(SpeechError::ConcatenationUnsupportedFormat { .. })
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn missing_voice_file_is_reported_for_file_consuming_providers() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), false);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);

    // Act
    let result = service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await;

    // Assert
    assert!(
        matches!(result, Err(SpeechError::VoiceFileNotFound { .. })),
        "{result:?}"
    );
}

#[tokio::test]
async fn openai_file_voice_plans_without_the_file_existing() {
    // Arrange
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = speech_config(dir.path(), false);
    let tts = config.speech.tts.as_mut().expect("tts");
    tts.providers.insert(
        TtsProviderId::new("fake"),
        TtsProviderConfig::OpenaiSpeech {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "tts-1".to_string(),
            api_key: Some(ResolvedValue::Literal("sk-test".to_string())),
            response_format: "wav".to_string(),
            timeout_secs: 60,
            options: BTreeMap::new(),
        },
    );
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);

    // Act
    let plan = service
        .plan_message_speech(&default_agent(), "こんにちは。", ConversationScope::Normal)
        .await
        .expect("openai file voice needs no local file");

    // Assert
    assert_eq!(plan.chunks.len(), 1);
    assert!(!plan.chunks[0].ready);
}

#[tokio::test]
async fn outcome_published_before_a_waiter_subscribes_is_not_lost() {
    // Arrange: finish the flight while its only waiter has not subscribed.
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    only_control(&controls).open_gate();
    let call = service.resolve_call(&default_agent()).await.expect("call");
    let chunk = PlanChunk {
        text: "こんにちは。".to_string(),
        asset_key: call.chunk_key("こんにちは。", None),
        continuation_key: None,
    };
    let key = FlightKey {
        generation: call.generation_id,
        secret: true,
        asset_key: chunk.asset_key.clone(),
    };

    // Act
    let waiter = service
        .join_flight(&call, &key, &chunk, None, ConversationScope::Secret)
        .expect("join");
    wait_for_flights(&service, 0).await;

    // Assert
    assert!(matches!(*waiter.flight.result.borrow(), Some(Ok(_))));
}

#[tokio::test]
async fn concatenated_synthesis_starts_chunks_in_parallel_without_continuation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);

    let first = format!("{}.\u{3002}", "あ".repeat(129));
    let second = format!("{}.\u{3002}", "い".repeat(129));
    let third = format!("{}.\u{3002}", "う".repeat(129));
    let text = format!("{first}{second}{third}");
    let synthesis = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service
                .synthesize_text_concatenated(&default_agent(), &text, ConversationScope::Normal)
                .await
        }
    });
    // The gate stays closed, so all three chunk flights must be registered
    // before any of them can finish; sequential synthesis would stall at one.
    let call = service.resolve_call(&default_agent()).await.expect("call");
    let chunks = call.plan_chunks(vec![first, second, third]);
    for chunk in &chunks {
        let key = FlightKey {
            generation: call.generation_id,
            secret: false,
            asset_key: chunk.asset_key.clone(),
        };
        wait_for_waiters(&service, &key, 1).await;
    }
    control.open_gate();
    synthesis.await.expect("join").expect("synthesis");
}

#[test]
fn voice_hash_cache_evicts_one_entry_and_keeps_others_on_update() {
    // Arrange: fill the cache to its limit with distinct files.
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Mutex::new(LruCache::new(VOICE_HASH_CACHE_LIMIT));
    let paths: Vec<PathBuf> = (0..VOICE_HASH_CACHE_LIMIT)
        .map(|index| {
            let path = dir.path().join(format!("voice-{index}.bin"));
            std::fs::write(&path, format!("voice {index}")).expect("write voice");
            path
        })
        .collect();
    for path in &paths {
        hash_voice_file(path, &cache).expect("hash voice");
    }

    // Act: touch the first entry, update the second, then insert a new file.
    hash_voice_file(&paths[0], &cache).expect("refresh first");
    std::fs::write(&paths[1], "updated voice contents").expect("update voice");
    hash_voice_file(&paths[1], &cache).expect("rehash updated voice");
    assert_eq!(
        cache.lock().expect("voice hash cache lock").len(),
        VOICE_HASH_CACHE_LIMIT,
        "updating an existing key must not clear the cache"
    );
    let extra = dir.path().join("voice-extra.bin");
    std::fs::write(&extra, "extra voice").expect("write extra");
    hash_voice_file(&extra, &cache).expect("hash extra");

    // Assert
    let mut cache = cache.lock().expect("voice hash cache lock");
    assert_eq!(cache.len(), VOICE_HASH_CACHE_LIMIT);
    assert!(
        cache.get(&paths[0]).is_some(),
        "recently used entry must survive"
    );
    assert!(
        cache.get(&paths[2]).is_none(),
        "least recently used entry must be evicted"
    );
    assert!(cache.get(&paths[1]).is_some());
}

#[tokio::test]
async fn concatenated_synthesis_continues_the_previous_chunk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = speech_config(dir.path(), true);
    let controls: Controls = Arc::new(Mutex::new(Vec::new()));
    let (service, _assets, _manager) = service_for(&config, Arc::clone(&controls), false, false);
    let control = only_control(&controls);
    control.set_continuation_support(true);
    control.open_gate();

    let first = format!("{}.\u{3002}", "あ".repeat(129));
    let second = format!("{}.\u{3002}", "い".repeat(129));
    let text = format!("{first}{second}");
    let audio = service
        .synthesize_text_concatenated(&default_agent(), &text, ConversationScope::Normal)
        .await
        .expect("synthesis");

    assert_eq!(audio.extension, "wav");
    assert_eq!(control.call_count(), 2);
    let last = control.last_request();
    let continuation = last.continuation.expect("second chunk continues first");
    assert_eq!(continuation.text, first);
    assert_eq!(continuation.audio.bytes, test_support::wav_bytes());
}
