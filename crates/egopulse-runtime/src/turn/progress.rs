//! ツール進捗コーディネータ。
//!
//! エージェントターン中の [`AgentEvent`] ストリームを購読し、A3 遅延型 × B2 編集式
//! 累積ログのポリシーでチャネルの [`ToolProgressSink`] を駆動する。
//!
//! - ターン開始から `DELAY` 未満の速いターンは進捗を投稿しない（ノイズゼロ）。
//! - 単一の長時間ツールが `DELAY` を跨いだ時点で遅延タイマーが `begin` を発火する。
//! - 進捗本文にはツール名・状態・所要時間のみを含め、`input` / `preview` は絶対に
//!   含めない（公開チャネルへの情報漏洩防止）。
//! - 編集は最小間隔で間引き、保留した変更は間隔が明けた時点で反映する。
//! - `recv() = None`（イベントストリーム EOF）または `FinalResponse` で確実に close する。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;
use tracing::warn;

use crate::agent_loop::event::AgentEvent;
use egopulse_core::ports::channel::{ToolProgressHandle, ToolProgressSink};

/// ターンがこの時間を超えて実行されると進捗表示を開始する。
const DELAY: Duration = Duration::from_secs(5);

/// 進捗編集（`update`）の最小間隔。Discord/Telegram のレート制限を回避する。
const MIN_EDIT_INTERVAL: Duration = Duration::from_millis(800);

/// 1 ターン分のツール進捗を駆動するコーディネータ。
///
/// `sink = None` のとき（チャネル非対応 or 設定 OFF）は完全な no-op となり、
/// イベントストリームを最後まで読み捨てるだけである。
pub(crate) struct ToolProgressCoordinator {
    sink: Option<Arc<dyn ToolProgressSink>>,
    external_chat_id: String,
    delay: Duration,
    min_edit_interval: Duration,
}

impl ToolProgressCoordinator {
    /// 実運用用のデフォルトタイミング（`DELAY` / `MIN_EDIT_INTERVAL`）で生成する。
    pub(crate) fn new(sink: Option<Arc<dyn ToolProgressSink>>, external_chat_id: String) -> Self {
        Self::with_timings(sink, external_chat_id, DELAY, MIN_EDIT_INTERVAL)
    }

    /// タイミングを明示指定して生成する（単体テストで高速化するため）。
    pub(crate) fn with_timings(
        sink: Option<Arc<dyn ToolProgressSink>>,
        external_chat_id: String,
        delay: Duration,
        min_edit_interval: Duration,
    ) -> Self {
        Self {
            sink,
            external_chat_id,
            delay,
            min_edit_interval,
        }
    }

    /// イベントストリームを消費して進捗表示を駆動し、EOF / FinalResponse で close する。
    pub(crate) async fn run(self, mut evt_rx: UnboundedReceiver<AgentEvent>) {
        let Some(sink) = self.sink else {
            // 非対応チャネル / 設定 OFF: backpressure を回避するためストリームを最後まで抜く。
            while evt_rx.recv().await.is_some() {}
            return;
        };

        let mut state = CoordinatorState::new(
            sink,
            self.external_chat_id,
            self.delay,
            self.min_edit_interval,
        );
        let delay_timer = tokio::time::sleep_until(state.started + state.delay);
        tokio::pin!(delay_timer);

        loop {
            let deferred_edit_at = state.deferred_edit_at();
            tokio::select! {
                biased;
                evt = evt_rx.recv() => match evt {
                    None | Some(AgentEvent::FinalResponse { .. }) => {
                        state.close().await;
                        return;
                    }
                    Some(event) => state.on_event(event).await,
                },
                _ = &mut delay_timer, if !state.delay_elapsed => {
                    state.delay_elapsed = true;
                    state.begin_if_pending().await;
                }
                () = sleep_until_deadline(deferred_edit_at) => state.update_if_due().await,
            }
        }
    }
}

/// `deadline` まで待つ。`None` なら完了しない。
async fn sleep_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// コーディネータの実行時状態（未開始 / 表示中）と累積ログを保持する。
struct CoordinatorState {
    sink: Arc<dyn ToolProgressSink>,
    external_chat_id: String,
    log: ProgressLog,
    /// ツールコール前に挟まれるアシスタント発言（`Delta`）の結合バッファ。
    /// `ToolStart` 到着時に [`Self::flush_narration`] で累積ログへ確定する。
    /// `Iteration` 到着時（前 iteration が最終応答だった場合）は破棄する。
    pending_narration: String,
    display: Option<ActiveDisplay>,
    started: Instant,
    delay: Duration,
    min_edit_interval: Duration,
    delay_elapsed: bool,
}

impl CoordinatorState {
    fn new(
        sink: Arc<dyn ToolProgressSink>,
        external_chat_id: String,
        delay: Duration,
        min_edit_interval: Duration,
    ) -> Self {
        Self {
            sink,
            external_chat_id,
            log: ProgressLog::default(),
            pending_narration: String::new(),
            display: None,
            started: Instant::now(),
            delay,
            min_edit_interval,
            delay_elapsed: false,
        }
    }

    /// イベント 1 件を処理して進捗表示を更新する。
    /// 終了系（EOF / `FinalResponse`）は [`ToolProgressCoordinator::run`] で処理済み。
    async fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Delta { text, .. } => self.pending_narration.push_str(&text),
            AgentEvent::Iteration { .. } => self.pending_narration.clear(),
            AgentEvent::AssistantMessageDiscarded { .. } => self.pending_narration.clear(),
            AgentEvent::ToolStart { name, call_id, .. } => {
                self.flush_narration();
                self.log.start(call_id, name);
                self.refresh_display().await;
            }
            AgentEvent::ToolResult {
                name,
                is_error,
                duration_ms,
                call_id,
                ..
            } => {
                self.log.finish(&call_id, &name, is_error, duration_ms);
                self.refresh_display().await;
            }
            AgentEvent::Error { .. }
            | AgentEvent::FinalResponse { .. }
            | AgentEvent::UserInputInjected { .. } => {}
        }
    }

    /// 保留中の narration を累積ログへ確定する。空白のみは無視される。
    fn flush_narration(&mut self) {
        let pending = std::mem::take(&mut self.pending_narration);
        self.log.push_narration(pending);
    }

    /// 表示中なら間引き update、遅延閾値超過なら初回 begin、それ以外は保留する。
    async fn refresh_display(&mut self) {
        if self.display.is_some() {
            self.update_if_due().await;
        } else if self.started.elapsed() >= self.delay {
            self.delay_elapsed = true;
            self.begin().await;
        }
    }

    /// 遅延タイマー発火時に、保留中ログがあれば初回 begin する。
    async fn begin_if_pending(&mut self) {
        // 遅延タイマー経由の begin は「実行中ツールが残っている」場合のみ。
        // 速いツールが完了した後の重い最終応答生成でノイズ投稿しないため。
        if self.display.is_none() && self.log.has_running() {
            self.begin().await;
        }
    }

    async fn begin(&mut self) {
        let body = self.log.render();
        match self.sink.begin(&self.external_chat_id, &body).await {
            Ok(handle) => self.display = Some(ActiveDisplay::new(handle)),
            Err(_error) => warn!("tool progress: begin failed"),
        }
    }

    /// 保留した編集を反映する時刻。保留がなければ `None`。
    fn deferred_edit_at(&self) -> Option<Instant> {
        self.display
            .as_ref()
            .and_then(|display| display.deferred_until)
    }

    /// 最小編集間隔を超えていれば本文を編集し、超えていなければ間隔が明けるまで保留する。
    async fn update_if_due(&mut self) {
        let Some(display) = self.display.as_mut() else {
            return;
        };
        let now = Instant::now();
        let due_at = display.last_edit + self.min_edit_interval;
        if now >= due_at {
            let body = self.log.render();
            let succeeded = display.handle.update(&body).await.is_ok();
            if !succeeded {
                warn!("tool progress: update failed");
            }
            display.last_edit = now;
            // 失敗時は dirty を保持し、次のイベントか close で再送する。拒否し続ける
            // チャネルへ一定間隔で送り続けないよう、タイマーでは再送しない。
            display.dirty = !succeeded;
            display.deferred_until = None;
        } else {
            display.dirty = true;
            display.deferred_until = Some(due_at);
        }
    }

    /// dirty なら最終本文を反映してから close する（進捗メッセージは常に残置）。
    async fn close(&mut self) {
        let Some(display) = self.display.take() else {
            return;
        };
        let mut handle = display.handle;
        if display.dirty {
            let body = self.log.render();
            if handle.update(&body).await.is_err() {
                warn!("tool progress: final update failed");
            }
        }
        if handle.close().await.is_err() {
            warn!("tool progress: close failed");
        }
    }
}

/// 表示中の進捗メッセージハンドルと編集間引き状態。
struct ActiveDisplay {
    handle: Box<dyn ToolProgressHandle>,
    /// 最後に本文を送った時刻。初回表示も 1 回の送信として数える。
    last_edit: Instant,
    /// 表示中の本文が累積ログより古いか。
    dirty: bool,
    /// 間引いた変更を反映する時刻。
    deferred_until: Option<Instant>,
}

impl ActiveDisplay {
    fn new(handle: Box<dyn ToolProgressHandle>) -> Self {
        Self {
            handle,
            last_edit: Instant::now(),
            dirty: false,
            deferred_until: None,
        }
    }
}

/// ツール実行の累積ログ。本文ビルドに使う情報のみを保持する。
/// narration（アシスタント発言）と tool を時系列で混在させる。
#[derive(Default)]
struct ProgressLog {
    lines: Vec<LogLine>,
}

/// 累積ログの1行。
enum LogLine {
    /// アシスタントの発言（ツールコール前に挟む一言）。
    Narration(String),
    /// ツール実行エントリ。
    Tool(ToolEntry),
}

impl ProgressLog {
    /// 実行中（未完了）のツールエントリがあるか。
    fn has_running(&self) -> bool {
        self.lines.iter().any(|line| match line {
            LogLine::Tool(entry) => matches!(entry.status, ToolStatus::Running),
            LogLine::Narration(_) => false,
        })
    }

    /// 実行中ツールを末尾に追加する。
    fn start(&mut self, call_id: String, name: String) {
        self.lines.push(LogLine::Tool(ToolEntry {
            name,
            call_id,
            status: ToolStatus::Running,
            duration_ms: None,
        }));
    }

    /// アシスタントの発言を末尾に追加する。空白のみは無視する。
    fn push_narration(&mut self, text: String) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.lines.push(LogLine::Narration(trimmed.to_string()));
        }
    }

    /// 同じ `call_id` の実行中エントリを完了/エラーに遷移させる。
    /// `call_id` で紐付けるため、並列実行される同名ツールとの取り違えが起きない。
    /// 対応する開始がない場合は完了状態のエントリを追加する（防御的）。
    fn finish(&mut self, call_id: &str, name: &str, is_error: bool, duration_ms: u128) {
        let status = if is_error {
            ToolStatus::Error
        } else {
            ToolStatus::Done
        };
        let matched = self.lines.iter_mut().rev().find_map(|line| match line {
            LogLine::Tool(entry)
                if entry.call_id == call_id && matches!(entry.status, ToolStatus::Running) =>
            {
                Some(entry)
            }
            _ => None,
        });
        if let Some(entry) = matched {
            entry.status = status;
            entry.duration_ms = Some(duration_ms);
        } else {
            self.lines.push(LogLine::Tool(ToolEntry {
                name: name.to_string(),
                call_id: call_id.to_string(),
                status,
                duration_ms: Some(duration_ms),
            }));
        }
    }

    /// 累積ログ本文を構築する。`input` / `preview` は絶対に含めない。
    fn render(&self) -> String {
        let mut lines: Vec<String> = Vec::with_capacity(self.lines.len() + 1);
        lines.push("tools running...".to_string());
        for line in &self.lines {
            match line {
                LogLine::Narration(text) => lines.push(format!("💬 {text}")),
                LogLine::Tool(entry) => lines.push(match entry.status {
                    ToolStatus::Running => format!("... {}", entry.name),
                    ToolStatus::Done => {
                        format!("✓ {} ({})", entry.name, format_duration(entry.duration_ms))
                    }
                    ToolStatus::Error => {
                        format!(
                            "✗ {} ({}) エラー",
                            entry.name,
                            format_duration(entry.duration_ms)
                        )
                    }
                }),
            }
        }
        lines.join("\n")
    }
}

struct ToolEntry {
    name: String,
    call_id: String,
    status: ToolStatus,
    duration_ms: Option<u128>,
}

#[derive(Clone, Copy)]
enum ToolStatus {
    Running,
    Done,
    Error,
}

/// ミリ秒を `1.8s` 形式に整形する。不明時は `?` を返す。
fn format_duration(duration_ms: Option<u128>) -> String {
    match duration_ms {
        Some(ms) => format!("{:.1}s", ms as f64 / 1000.0),
        None => "?".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tokio::sync::Notify;

    /// テスト用の [`ToolProgressSink`] 呼び出し記録。
    #[derive(Default, Clone)]
    struct ProgressCalls {
        begins: Vec<String>,
        updates: Vec<String>,
        closes: usize,
    }

    /// `begin` 完了を待機するための通知付きモック sink。
    struct MockSink {
        calls: Arc<Mutex<ProgressCalls>>,
        begin_notify: Arc<Notify>,
    }

    impl MockSink {
        fn new(calls: Arc<Mutex<ProgressCalls>>, begin_notify: Arc<Notify>) -> Arc<Self> {
            Arc::new(Self {
                calls,
                begin_notify,
            })
        }
    }

    #[async_trait]
    impl ToolProgressSink for MockSink {
        async fn begin(
            &self,
            _external_chat_id: &str,
            body: &str,
        ) -> Result<Box<dyn ToolProgressHandle>, String> {
            self.calls.lock().unwrap().begins.push(body.to_string());
            self.begin_notify.notify_one();
            Ok(Box::new(MockHandle {
                calls: Arc::clone(&self.calls),
            }))
        }
    }

    struct MockHandle {
        calls: Arc<Mutex<ProgressCalls>>,
    }

    #[async_trait]
    impl ToolProgressHandle for MockHandle {
        async fn update(&mut self, body: &str) -> Result<(), String> {
            self.calls.lock().unwrap().updates.push(body.to_string());
            Ok(())
        }

        async fn close(self: Box<Self>) -> Result<(), String> {
            self.calls.lock().unwrap().closes += 1;
            Ok(())
        }
    }

    /// モック sink と、呼び出し記録・`begin` 完了通知を生成する。
    fn mock_sink() -> (
        Arc<dyn ToolProgressSink>,
        Arc<Mutex<ProgressCalls>>,
        Arc<Notify>,
    ) {
        let calls = Arc::new(Mutex::new(ProgressCalls::default()));
        let notify = Arc::new(Notify::new());
        let sink: Arc<dyn ToolProgressSink> =
            MockSink::new(Arc::clone(&calls), Arc::clone(&notify));
        (sink, calls, notify)
    }

    /// 入力を持たない `ToolStart` を生成する。
    fn tool_start(call_id: &str, name: &str) -> AgentEvent {
        AgentEvent::ToolStart {
            name: name.to_string(),
            input: serde_json::Value::Null,
            call_id: call_id.to_string(),
        }
    }

    /// `Delta` chunk helper carrying an explicit stable message id.
    fn delta(message_id: &str, text: &str) -> AgentEvent {
        AgentEvent::Delta {
            message_id: message_id.to_string(),
            text: text.to_string(),
        }
    }

    /// preview 空の `ToolResult` を生成する。
    fn tool_result(call_id: &str, name: &str, is_error: bool, duration_ms: u128) -> AgentEvent {
        AgentEvent::ToolResult {
            name: name.to_string(),
            is_error,
            preview: String::new(),
            duration_ms,
            call_id: call_id.to_string(),
            attachments: Vec::new(),
            error_kind: None,
        }
    }

    /// 記録をスナップショットしてクリアする（間引き途中観察用）。
    fn drain_calls(calls: &Arc<Mutex<ProgressCalls>>) -> ProgressCalls {
        let snapshot = calls.lock().unwrap().clone();
        *calls.lock().unwrap() = ProgressCalls::default();
        snapshot
    }

    /// コーディネータを起動し、イベント送信と終了待ちのための部品を返す。
    fn spawn_coordinator(
        sink: Option<Arc<dyn ToolProgressSink>>,
        delay: Duration,
        min_edit_interval: Duration,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<AgentEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let coordinator = ToolProgressCoordinator::with_timings(
            sink,
            "discord:1:agent:lyre".to_string(),
            delay,
            min_edit_interval,
        );
        let handle = tokio::spawn(coordinator.run(rx));
        (tx, handle)
    }

    // === 投稿制御: いつ初回 begin を投稿するか ===

    #[tokio::test]
    async fn coordinator_noop_when_sink_none() {
        // Arrange
        let (tx, handle) =
            spawn_coordinator(None, Duration::from_secs(5), Duration::from_millis(800));

        // Act: send events then close the stream
        tx.send(tool_start("read", "read")).unwrap();
        tx.send(AgentEvent::FinalResponse {
            turn_id: "turn-test".to_string(),
            assistant_message_id: "turn:turn-test:assistant:1".to_string(),
            text: "done".to_string(),
            terminal: false,
            finish_reason: None,
        })
        .unwrap();
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: no progress posted (sink absent → entire flow is a no-op)
    }

    #[tokio::test]
    async fn coordinator_no_post_below_delay_threshold() {
        // Arrange: fast turn — delay is long so the timer cannot fire before EOF.
        let (sink, calls, _notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_secs(30),
            Duration::from_millis(800),
        );

        // Act: tool starts and finishes immediately, then the stream ends.
        tx.send(tool_start("read", "read")).unwrap();
        tx.send(tool_result("read", "read", false, 10)).unwrap();
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: no progress posted for a sub-threshold turn
        let snapshot = calls.lock().unwrap().clone();
        assert!(snapshot.begins.is_empty());
        assert!(snapshot.updates.is_empty());
        assert_eq!(snapshot.closes, 0);
    }

    #[tokio::test]
    async fn coordinator_no_post_on_timer_when_no_tool_running() {
        // Arrange: a tool starts and finishes fast, then the delay timer fires
        // while the (slow) final-response generation is still going. The timer
        // must NOT post progress because no tool is running at that point.
        let (sink, calls, _notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(40),
            Duration::from_millis(800),
        );

        // Act: fast tool completes well before the delay timer fires.
        tx.send(tool_start("read", "read")).unwrap();
        tx.send(tool_result("read", "read", false, 5)).unwrap();
        // Wait past the delay deadline so the timer definitely fires.
        tokio::time::sleep(Duration::from_millis(120)).await;
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: no progress posted — the completed tool is not "running"
        let snapshot = calls.lock().unwrap().clone();
        assert!(
            snapshot.begins.is_empty(),
            "no begin without a running tool"
        );
        assert!(snapshot.updates.is_empty());
        assert_eq!(snapshot.closes, 0);
    }

    #[tokio::test]
    async fn coordinator_begins_on_delay_timer_for_long_tool() {
        // Arrange: small delay so the timer fires quickly while the tool runs.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(40),
            Duration::from_millis(800),
        );

        // Act: a single long-running tool starts (no result yet) and the delay timer fires.
        tx.send(tool_start("web_fetch", "web_fetch")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin should fire on delay timer");

        // Assert: begin posted the running tool before any ToolResult arrived
        let snapshot = calls.lock().unwrap().clone();
        assert_eq!(snapshot.begins.len(), 1);
        assert!(snapshot.begins[0].contains("... web_fetch"));

        // Cleanup
        drop(tx);
        let () = handle.await.unwrap();
    }

    // === 累積ログ: 本文の中身 ===

    #[tokio::test]
    async fn coordinator_builds_cumulative_log() {
        // Arrange
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act: tool A starts, delay elapses and begin fires, then B starts and A finishes.
        tx.send(tool_start("bash", "bash")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        tx.send(tool_start("read", "read")).unwrap();
        tx.send(tool_result("bash", "bash", false, 1800)).unwrap();
        // Allow the (throttled) state to flush on close.
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: the final body reflects completion + duration and a still-running tool.
        let snapshot = calls.lock().unwrap().clone();
        let final_body = snapshot
            .updates
            .last()
            .or(snapshot.begins.last())
            .expect("at least one body");
        assert!(
            final_body.contains("✓ bash (1.8s)"),
            "body was: {final_body}"
        );
        assert!(final_body.contains("... read"), "body was: {final_body}");
        assert!(snapshot.closes >= 1);
    }

    #[tokio::test]
    async fn coordinator_body_excludes_tool_input_and_preview() {
        // Arrange: secrets are passed via input/preview to prove they never render.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );
        let secret_input = "SUPER_SECRET_INPUT_VALUE";
        let secret_preview = "SUPER_SECRET_PREVIEW_VALUE";

        // Act
        tx.send(AgentEvent::ToolStart {
            name: "bash".to_string(),
            input: serde_json::json!({ "command": secret_input }),
            call_id: "bash".to_string(),
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        tx.send(AgentEvent::ToolResult {
            name: "bash".to_string(),
            is_error: true,
            preview: secret_preview.to_string(),
            duration_ms: 300,
            call_id: "bash".to_string(),
            attachments: Vec::new(),
            error_kind: Some("exec_error".to_string()),
        })
        .unwrap();
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: tool name / status / duration appear, but secrets never do.
        let snapshot = calls.lock().unwrap().clone();
        let bodies: Vec<&str> = snapshot
            .begins
            .iter()
            .chain(snapshot.updates.iter())
            .map(String::as_str)
            .collect();
        assert!(
            bodies.iter().any(|b| b.contains("✗ bash")),
            "missing error line"
        );
        assert!(
            bodies.iter().all(|b| !b.contains(secret_input)),
            "input leaked: {bodies:?}"
        );
        assert!(
            bodies.iter().all(|b| !b.contains(secret_preview)),
            "preview leaked: {bodies:?}"
        );
    }

    #[tokio::test]
    async fn coordinator_matches_tool_result_by_call_id_not_name() {
        // Arrange: two read-only tools with the same name run concurrently, each
        // with a distinct call_id. The second one finishes first; its result
        // must attach to the correct entry, not the most-recent same-name entry.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        tx.send(tool_start("call-A", "read")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        tx.send(tool_start("call-B", "read")).unwrap();
        // call-B finishes first (out of order); only it is marked done.
        tx.send(tool_result("call-B", "read", false, 42)).unwrap();
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: exactly one completed read (call-B) and one still-running read (call-A).
        let snapshot = calls.lock().unwrap().clone();
        let final_body = snapshot.updates.last().expect("at least one update");
        let done_count = final_body.matches("✓ read").count();
        let running_count = final_body.matches("... read").count();
        assert_eq!(done_count, 1, "exactly one completed read: {final_body}");
        assert_eq!(
            running_count, 1,
            "exactly one still-running read: {final_body}"
        );
    }

    // === ライフサイクル: close と間引き ===

    #[tokio::test]
    async fn coordinator_closes_on_event_stream_eof() {
        // Arrange
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act: drive into the active state, then drop the sender (EOF) without FinalResponse.
        tx.send(tool_start("bash", "bash")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: EOF closed the posted progress message
        let snapshot = calls.lock().unwrap().clone();
        assert_eq!(snapshot.begins.len(), 1);
        assert_eq!(snapshot.closes, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn coordinator_shows_throttled_updates_once_the_interval_passes() {
        // Arrange
        let interval = Duration::from_millis(600);
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(Some(sink), Duration::from_millis(20), interval);
        tx.send(tool_start("bash", "bash")).unwrap();
        notify.notified().await;

        // Act: a burst right after the message appeared, then a long tool.
        tx.send(tool_result("bash", "bash", false, 100)).unwrap();
        tx.send(tool_start("read", "read")).unwrap();
        tokio::time::sleep(interval / 2).await;
        let within_interval = drain_calls(&calls);
        tokio::time::sleep(interval).await;
        let after_interval = drain_calls(&calls);
        tokio::time::sleep(interval * 10).await;
        drop(tx);
        let () = handle.await.unwrap();
        let rest = drain_calls(&calls);

        // Assert: the burst becomes one edit, which neither the timer nor the
        // close repeats.
        assert_eq!(within_interval.begins.len(), 1);
        assert!(within_interval.updates.is_empty());
        assert_eq!(after_interval.updates.len(), 1);
        assert!(after_interval.updates[0].contains("✓ bash (0.1s)"));
        assert!(after_interval.updates[0].contains("... read"));
        assert!(rest.updates.is_empty());
        assert_eq!(rest.closes, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn coordinator_flushes_a_deferred_update_once_when_the_turn_ends() {
        // Arrange
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(600),
        );
        tx.send(tool_start("bash", "bash")).unwrap();
        notify.notified().await;

        // Act: the turn ends while the edit is still deferred.
        tx.send(tool_result("bash", "bash", false, 100)).unwrap();
        drop(tx);
        let () = handle.await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;

        // Assert
        let snapshot = drain_calls(&calls);
        assert_eq!(snapshot.updates.len(), 1);
        assert!(snapshot.updates[0].contains("✓ bash (0.1s)"));
        assert_eq!(snapshot.closes, 1);
    }

    #[tokio::test]
    async fn coordinator_keeps_single_progress_across_continuous_stream() {
        // Arrange: simulates a turn whose events flow continuously across what the
        // wiring treats as multiple retry attempts (no FinalResponse until the end).
        // The coordinator must keep a single progress message for the whole stream.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act: attempt-1-like burst, then attempt-2-like burst, then EOF.
        tx.send(tool_start("bash", "bash")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        // A "retry" happens: more tool events arrive without a FinalResponse.
        tx.send(tool_start("read", "read")).unwrap();
        tx.send(tool_result("read", "read", false, 5)).unwrap();
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: one progress message (begin) for the entire continuous stream
        let snapshot = calls.lock().unwrap().clone();
        assert_eq!(
            snapshot.begins.len(),
            1,
            "single begin across the whole stream"
        );
        assert_eq!(snapshot.closes, 1, "closed exactly once");
    }

    // === narration: アシスタントの「一言」表示 ===

    #[tokio::test]
    async fn coordinator_shows_narration_before_tool() {
        // Arrange: the LLM streams a short narration, then invokes a tool.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act: Delta chunks stream the narration, then a tool starts.
        tx.send(delta("turn:t1:assistant:1", "ファイルを")).unwrap();
        tx.send(delta("turn:t1:assistant:1", "確認します")).unwrap();
        tx.send(tool_start("read", "read")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: the narration (concatenated) appears above the tool line.
        let snapshot = calls.lock().unwrap().clone();
        let body = snapshot.begins.first().expect("begin posted");
        assert!(
            body.contains("💬 ファイルを確認します"),
            "narration missing: {body}"
        );
        assert!(body.contains("... read"), "tool line missing: {body}");
        // narration precedes the tool in the rendered body.
        let narration_idx = body.find("💬").unwrap();
        let tool_idx = body.find("... read").unwrap();
        assert!(
            narration_idx < tool_idx,
            "narration must precede tool: {body}"
        );
    }

    #[tokio::test]
    async fn coordinator_skips_narration_for_plain_tool_call() {
        // Arrange: a tool starts with no preceding narration.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act
        tx.send(tool_start("read", "read")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: no narration line when the LLM emitted no Delta.
        let snapshot = calls.lock().unwrap().clone();
        let body = snapshot.begins.first().expect("begin posted");
        assert!(!body.contains('💬'), "unexpected narration: {body}");
    }

    #[tokio::test]
    async fn coordinator_skips_final_response_narration() {
        // Arrange: the final response is streamed as Delta, then FinalResponse arrives.
        // The narration must NOT appear because it duplicates the final response.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act: drive into the active state first (so a progress message exists),
        // then the final-response narration is streamed and the turn ends.
        tx.send(tool_start("bash", "bash")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        tx.send(delta("turn:t1:assistant:2", "完了した結果をお伝えします"))
            .unwrap();
        tx.send(AgentEvent::FinalResponse {
            turn_id: "turn-test".to_string(),
            assistant_message_id: "turn:t1:assistant:2".to_string(),
            text: "完了した結果をお伝えします".to_string(),
            terminal: false,
            finish_reason: None,
        })
        .unwrap();
        let () = handle.await.unwrap();

        // Assert: the final-response narration is discarded (no 💬 line).
        let snapshot = calls.lock().unwrap().clone();
        let bodies: Vec<&str> = snapshot
            .begins
            .iter()
            .chain(snapshot.updates.iter())
            .map(String::as_str)
            .collect();
        assert!(
            bodies.iter().all(|b| !b.contains('💬')),
            "final-response narration leaked: {bodies:?}"
        );
    }

    #[tokio::test]
    async fn coordinator_keeps_narrations_across_iterations() {
        // Arrange: two tool iterations each preceded by a narration. The delay
        // timer fires once so a single progress message accumulates both lines.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act: iteration 1 (narration + tool + result), then iteration 2 likewise.
        tx.send(AgentEvent::Iteration { iteration: 1 }).unwrap();
        tx.send(delta("turn:t1:assistant:1", "まず確認します"))
            .unwrap();
        tx.send(tool_start("call-1", "read")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        tx.send(tool_result("call-1", "read", false, 5)).unwrap();
        tx.send(AgentEvent::Iteration { iteration: 2 }).unwrap();
        tx.send(delta("turn:t1:assistant:2", "次に実行します"))
            .unwrap();
        tx.send(tool_start("call-2", "bash")).unwrap();
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: both narrations appear, in iteration order.
        let snapshot = calls.lock().unwrap().clone();
        let body = snapshot
            .updates
            .last()
            .or(snapshot.begins.last())
            .expect("at least one body");
        assert!(
            body.contains("💬 まず確認します"),
            "narration 1 missing: {body}"
        );
        assert!(
            body.contains("💬 次に実行します"),
            "narration 2 missing: {body}"
        );
        let n1 = body.find("💬 まず確認します").unwrap();
        let n2 = body.find("💬 次に実行します").unwrap();
        assert!(n1 < n2, "narrations out of order: {body}");
    }

    #[tokio::test]
    async fn coordinator_discards_pending_narration_on_iteration_change() {
        // Arrange: iteration 1 streams a narration but ends without a ToolStart
        // (treated as not-yet-final). The pending narration must be discarded on
        // the next Iteration so it does not leak into iteration 2's narration.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act: iteration 1 narration, then iteration 2 begins and reaches a tool.
        tx.send(AgentEvent::Iteration { iteration: 1 }).unwrap();
        tx.send(delta("turn:t1:assistant:1", "破棄されるべき"))
            .unwrap();
        tx.send(AgentEvent::Iteration { iteration: 2 }).unwrap();
        tx.send(delta("turn:t1:assistant:2", "残るべき")).unwrap();
        tx.send(tool_start("read", "read")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: only iteration 2's narration survived.
        let snapshot = calls.lock().unwrap().clone();
        let body = snapshot.begins.first().expect("begin posted");
        assert!(
            !body.contains("破棄されるべき"),
            "stale narration leaked: {body}"
        );
        assert!(
            body.contains("💬 残るべき"),
            "fresh narration missing: {body}"
        );
    }

    #[tokio::test]
    async fn coordinator_discards_pending_narration_on_retry() {
        // Arrange: iteration 1 streams a narration, then the loop discards
        // it via retry and iteration 2 reaches a tool.
        let (sink, calls, notify) = mock_sink();
        let (tx, handle) = spawn_coordinator(
            Some(sink),
            Duration::from_millis(20),
            Duration::from_millis(800),
        );

        // Act
        tx.send(AgentEvent::Iteration { iteration: 1 }).unwrap();
        tx.send(delta("turn:t1:assistant:1", "破棄されるべき"))
            .unwrap();
        tx.send(AgentEvent::AssistantMessageDiscarded {
            message_id: "turn:t1:assistant:1".to_string(),
        })
        .unwrap();
        tx.send(AgentEvent::Iteration { iteration: 2 }).unwrap();
        tx.send(delta("turn:t1:assistant:2", "残るべき")).unwrap();
        tx.send(tool_start("read", "read")).unwrap();
        tokio::time::timeout(Duration::from_secs(2), notify.notified())
            .await
            .expect("begin");
        drop(tx);
        let () = handle.await.unwrap();

        // Assert: only iteration 2's narration survived.
        let snapshot = calls.lock().unwrap().clone();
        let body = snapshot.begins.first().expect("begin posted");
        assert!(
            !body.contains("破棄されるべき"),
            "discarded narration leaked: {body}"
        );
        assert!(
            body.contains("💬 残るべき"),
            "fresh narration missing: {body}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn provider_streaming_drives_coordinator_narration() {
        use std::time::Duration;

        use crate::agent_loop::process_turn_with_events;
        use crate::llm::OpenAiProvider;

        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Arrange: a wiremock SSE server returning two sequential responses.
        let server = MockServer::start().await;

        // 1st request only: narration deltas + a read tool call.
        // Mounted first so insertion-order precedence picks it before the fallback.
        let tool_args = serde_json::json!({"path": "note.txt"}).to_string();
        let sse_first = [
            format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{"content":"ファイルを"}}]})
            ),
            format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{"content":"確認します"}}]})
            ),
            format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-narration","type":"function","function":{"name":"read","arguments":tool_args}}]}}]})
            ),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_first, "text/event-stream"))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        // Fallback (2nd+ request): final answer, no tool calls.
        let sse_final = [
            format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{"content":"読み取りが完了しました。"}}]})
            ),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse_final, "text/event-stream"))
            .mount(&server)
            .await;

        // Build a real OpenAiProvider pointed at the wiremock server.
        let provider = OpenAiProvider::new(&egopulse_core::test_support::llm_config(
            "test",
            "gpt-4o-mini",
            format!("{}/v1", server.uri()),
            Some("sk-test"),
        ))
        .expect("provider");

        let dir = tempfile::tempdir().expect("tempdir");
        let state = crate::agent_loop::test_support::build_state_with_provider(
            dir.path().to_str().expect("utf8").to_string(),
            Box::new(provider),
        );

        // Workspace file the `read` tool will open.
        let workspace = state.config.workspace_dir().expect("workspace_dir");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        std::fs::write(workspace.join("note.txt"), "hello world").expect("write note");

        // Bridge agent-loop events into a ToolProgressCoordinator with the shared mock sink.
        let (sink, calls, _notify) = mock_sink();
        let (evt_tx, evt_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let coordinator = ToolProgressCoordinator::with_timings(
            Some(sink),
            "discord:1:agent:default".to_string(),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        let coord_handle = tokio::spawn(coordinator.run(evt_rx));

        // Act: run a full turn through the real provider and forward each event.
        let reply = process_turn_with_events(
            &state.turn_services(),
            &crate::agent_loop::test_support::cli_context("narration-e2e"),
            "please read note.txt",
            move |event| {
                let _ = evt_tx.send(event);
            },
        )
        .await
        .expect("process turn");
        let () = coord_handle.await.expect("coordinator join");

        // Assert: narration is rendered before the tool line in the progress body.
        let snapshot = calls.lock().expect("calls").clone();
        assert!(
            snapshot.closes >= 1,
            "coordinator should have closed the progress message"
        );
        let body = snapshot
            .begins
            .first()
            .or_else(|| snapshot.updates.last())
            .expect("at least one progress body");
        assert!(
            body.contains("💬 ファイルを確認します"),
            "narration missing from body: {body}"
        );
        assert!(body.contains("... read"), "tool line missing: {body}");
        let narration_idx = body.find('💬').expect("narration position");
        let tool_idx = body.find("... read").expect("tool position");
        assert!(
            narration_idx < tool_idx,
            "narration must precede tool: {body}"
        );
        assert!(!reply.is_empty(), "turn should produce a final response");
    }
}
