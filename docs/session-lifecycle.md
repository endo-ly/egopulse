# EgoPulse Session Lifecycle

会話セッションの識別・永続化・Turn 実行・Context Compaction・durable Turn・失敗回復の仕様。

## 目次

1. [Session Identity と同時実行制御](#1-session-identity-と同時実行制御)
   - [1.1 チャネル別 ID 形式](#11-チャネル別-id-形式)
   - [1.2 Multi-Agent Room と `agent_send`](#12-multi-agent-room-と-agent_send)
   - [1.3 同時実行制御とバックプレッシャー](#13-同時実行制御とバックプレッシャー)
2. [永続化モデルとスコープ分離](#2-永続化モデルとスコープ分離)
3. [Turn 実行サイクル](#3-turn-実行サイクル)
   - [3.1 Turn 開始時の復元](#31-turn-開始時の復元)
   - [3.2 Turn 中の保存と競合再試行](#32-turn-中の保存と競合再試行)
   - [3.3 安全な再試行条件と待機時間](#33-安全な再試行条件と待機時間)
   - [3.4 malformed tool call と上流セッション切替](#34-malformed-tool-call-と上流セッション切替)
   - [3.5 Tool 実行中の human follow-up](#35-tool-実行中の-human-follow-up)
4. [Context Compaction](#4-context-compaction)
   - [4.1 発火条件とトリガー](#41-発火条件とトリガー)
   - [4.2 Token 推定・出力上限・補正係数](#42-token-推定出力上限補正係数)
   - [4.3 保持境界・要約・ファイル追跡・確定](#43-保持境界要約ファイル追跡確定)
   - [4.4 使用量アンカー](#44-使用量アンカー)
   - [4.5 Fallback・Context Overflow・出力打ち切り復旧](#45-fallbackcontext-overflow出力打ち切り復旧)
   - [4.6 Archive](#46-archive)
   - [4.7 設定リファレンスと検証](#47-設定リファレンスと検証)
5. [Durable Turn State](#5-durable-turn-state)
   - [5.1 `request_key` と重複受付防止](#51-request_key-と重複受付防止)
   - [5.2 状態遷移と失敗の可視化](#52-状態遷移と失敗の可視化)
   - [5.3 Tool 実行台帳](#53-tool-実行台帳)
   - [5.4 Crash Recovery と定期再投入](#54-crash-recovery-と定期再投入)
   - [5.5 安全停止の原則](#55-安全停止の原則)
6. [失敗した実行の回復](#6-失敗した実行の回復)
   - [6.1 失敗分類と回復方針](#61-失敗分類と回復方針)
   - [6.2 回復の予約と起動（Turn / Pulse）](#62-回復の予約と起動turn--pulse)

---

## 1. Session Identity と同時実行制御

### 1.1 チャネル別 ID 形式

session は `(channel, surface_thread)` から安定的に決まり、`chat_id` 単位で履歴を管理する。エージェント付き会話の `session_key` は `{channel}:{surface_thread}:agent:{agent_id}` 形式。

| チャネル | `session_key` 形式 | 粒度 | 例 |
|---|---|---|---|
| CLI | `cli:<session_name>` | セッション毎 | `cli:mybot` |
| Web | `web:<session_key>` | セッション毎（新規は選択中 agent、既存 `chat:{id}` は `chats.agent_id`） | UUID ベース |
| Discord | `discord:<channel_id>:agent:<agent_id>` | チャンネル × エージェント毎 | `1234567890` |
| Telegram | `telegram:<chat_id>` | DM: ユーザー毎 / グループ: グループ毎 | `987654321` / `-1001234567890` |
| TUI | `tui:<thread>` | セッション毎 | `tui:default` |
| Voice | `voice:{surface}:{session_key}` | surface × session 毎 | `voice:stackchan:main` |

Telegram / CLI / TUI は各チャネルの入力経路で解決された agent を使う。保存済み `external_chat_id` からコンテキストを再構成する場合は、`{channel}:` 接頭辞と `:agent:{agent_id}` 接尾辞を除いた生の `surface_thread` を復元する（復元後の `session_key` は元の `external_chat_id` と一致）。

### 1.2 Multi-Agent Room と `agent_send`

`multi_agent: true` のチャネルは 2 層構造（Single-Agent は 1 層）。

| 層 | `external_chat_id` | `chat_type` | session | 用途 |
|---|---|---|---|---|
| Channel Log | `discord:{channel_id}:multi-room-log` | `channel_log` | なし | 公開会話共有 |
| Agent Session | `discord:{channel_id}:agent:{agent_id}` | `discord` | あり | 個別履歴 |

- **Channel Context 注入**: 対象への直接入力と自身の assistant/tool イベントを除いた公開会話（ユーザー発言・他エージェント最終応答・`agent_send`）の直近 **30 件**を一時 user メッセージとして注入する（session には保存しない）。
- **`agent_send` の順序と整合**: 宛先 Turn の永続受理 → `agent_send` メッセージ保存（Multi-Agent は Channel Log、それ以外は送信元 chat）→ 宛先 Turn 非同期実行・応答配送（Web / TUI / CLI は永続化のみ）。受付拒否時のログ混入を防ぐためこの順を取る。なお宛先 Turn は受理時点で実行開始し得るため、受理とログ保存の間で停止すると handoff 記録がログに残らない場合がある。
- **制約**: 自己送信禁止。チェーン深度上限 **`4`**、同一 origin ターン上限 **`12`**。

### 1.3 同時実行制御とバックプレッシャー

- スロットが空なら即時実行、実行中で容量内ならキュー待機、超過時は拒否する。
- **キュー上限**: セッション単位 **`32`** turn、Runtime 全体 **`512`** turn。超過時の応答は Webhook が `429`（`session_queue_full` / `global_queue_full` / `tracker_full` / `chain_terminated` / `shutdown`）、Discord / Telegram が busy 通知、`agent_send` が `delivered: false`。Web で同一 `request_key` に異なる本文を送った場合は `409 Conflict`。
- **origin 追跡上限**: 完了済み origin は **24 時間 TTL** で破棄、同時追跡上限 **`4096`**。TTL は最後の受付を起点とし、再起動後も引き継ぐ。TTL 整理後も上限なら、実行中・待機中の Turn がない origin を最終受付の古い順に退避する。すべての origin が処理中の場合だけ新規 origin を拒否する。
- 停止条件（深度・ターン数・agent 不在・LLM 失敗）で拒否された場合は Channel Log に `system_event`（例: `{"reason": "chain_depth_exceeded"}`）を記録する。

---

## 2. 永続化モデルとスコープ分離

DB スキーマ詳細は [db.md](./db.md) を参照。会話永続化は次の 4 テーブルで分担する。

- **`chats`**: 論理 `chat_id` と外部識別子の対応。表示名（`chat_title`）を変えても識別は変わらない。`archived` と `pinned` は一覧の見え方だけを制御し、両方真ならアーカイブ優先でピン状態を保持する（アーカイブ解除で復元）。
- **`messages`**: `/new` や compaction でも全行保持する。`seq IS NOT NULL` が確定済み（append-only・不変。履歴・preview・fallback・Channel Log・Sleep 入力の対象）、`seq IS NULL` が Tool 実行中に受理された未消費 follow-up（Tool phase 完了後に FIFO で `seq` を採番し snapshot と同一トランザクションで確定。中断時は `tools_completed` recovery が冪等に再実行）。
  - 行の分類は `sender_kind`（`user` / `assistant` / `system`）と `message_kind`（`message` / `agent_send` / `system_event` / `tool_result_preview` / `turn_failure`）の二軸で持つ。
  - Tool を発行した assistant 行は発言（narration）だけを `content` に持ち、呼び出し本体は `tool_calls` 台帳と session snapshot に置く。結果の表示用プレビュー行は `tool_result_preview` として親 assistant を `parent_message_id` で参照する。
- **`sessions`**: `messages_json` に `ContextSnapshot` エンベロープ（`version` / `checkpoint` / `messages` / `last_usage`）を格納する。LLM リクエスト用の `Message` DTO（型付き role・content・tool_calls・tool_call_id・finish_reason）とは分離し、画像は asset store 参照へ変換して保存する。不明・欠落バージョンは復元エラー。`/new` は `messages: []` の空エンベロープを保存する。
- **`tool_calls`**: tool call の状態と実行台帳。読み取り専用 Tool も完了後に終端状態で記録し、履歴復元と Web ツールカードの正本にする。

**Conversation Scope（ストレージ分離）**: チャネル設定の `secret: true` から確定する `ConversationScope`（`Normal` / `Secret`）により、DB（`egopulse.db` / `secret.db`）とアーカイブ保存先（`runtime/groups/` / `runtime/secret_groups/`）のすべてが同一スコープへルーティングされる（chat_id 解決・session 読込/保存・message 保存・`tool_calls` 台帳・LLM usage log・compaction・slash command の全操作が対象）。秘匿アーカイブがトラブルシュート用ディレクトリへ混入しないよう分離している。

---

## 3. Turn 実行サイクル

### 3.1 Turn 開始時の復元

1. `sessions.messages_json` があれば `ContextSnapshot` として読む（存在するのに解析不能なら保存データエラー）。
2. `messages`・`checkpoint`・`last_usage` を取り出す。**`messages` が空でも `messages` テーブルへフォールバックしない**（Sleep クリア・`/new` 後の意図的空状態を保つ）。
3. 画像は `input_image_ref` から asset store 経由で hydrate する。
4. assistant の tool call に対応する tool output が欠けている場合は synthetic error tool output を補う（補完時は usage アンカーを破棄）。
5. snapshot が存在しない場合（`messages_json = None`）のみ `messages` テーブルから直近履歴を構築する。

### 3.2 Turn 中の保存と競合再試行

保存は `user message 追加 → 必要なら compaction → user-phase snapshot を 1 トランザクションで保存 → assistant / tool phase` の順で進み、checkpoint・保持メッセージ・使用量アンカーは常に単一更新として確定する。

durable Turn の外側の順序（受付・入力確定・最終保存・完了遷移）と、Agent Loop 内部の反復（model step・tool 実行・永続化）は責務を分離する。

| 競合箇所 | 動作 |
|---|---|
| 初回 user-phase save | 最新 snapshot を再読込 → user message を積み直し → compaction 再判定 → 再保存（古い shape へ戻るのを防ぐ） |
| 以降の assistant / tool phase | 通常 persist で再試行（メッセージ位置が変わるため使用量アンカーは破棄） |
| `/compact` | `chats.revision` の CAS で保存し、競合したら何も保存せず再実行を促す |

### 3.3 安全な再試行条件と待機時間

Tool 実行や保存を含む Turn 全体は自動再実行しない。同一 model iteration 内で**外部出力が未発生**の場合のみ最大 **3 回**リトライする（Codex 401 は次回 Turn 向けに token refresh するが当 Turn は再開しない）。

| 再試行できる（すべて満たす） | 再試行しない（`failed` / `uncertain` へ遷移） |
|---|---|
| 同一 Turn・同一 iteration・同一 `model_request_hash` | partial 出力を公開済み（`output_published = true`） |
| delta・narration・Tool Call を外部公開していない | Tool Call を受信・保存済み、または Tool 実行開始済み |
| assistant message 未 commit・Tool 未開始 | response event / assistant message を commit 済み |
| 明示的に retryable（429 / 5xx / 接続失敗 / 読取り timeout / iteration deadline） | hash 不一致または retryability 不明 |

- **期限**: 1 iteration 全体 **`600` 秒**、1 リクエストの無応答 **`180` 秒**（read ごとにリセット。sleep batch / compaction / ask も本文をストリーム受信して生成時間打ち切りを避ける）、1 リクエスト総時間 **`600` 秒**（実効するのは主に Sleep）、Sleep 全体予算 **`20` 分**。試行記録・バックオフ・`Retry-After` 待機も期限内で行う。
- HTTP 200 後の失敗は `error_type` → `code` 優先で HTTP status へ写像する（未知は `502`）。

| provider 側の事象 | 扱い |
|---|---|
| ストリーム内の `error` / `response.failed`、`finish_reason: error` | 失敗（途中本文があっても成功扱いしない） |
| 完了イベント前のストリーム終了 | `incomplete_stream`（再試行対象） |
| `insufficient_system_resource` / `aborted` | 推論側中断（再試行対象） |
| `incomplete` / `response.status: failed` / `finish_reason: length` / `content_filter` / 未知 | 確定的な打ち切り `incomplete_response`（再試行対象外） |
| SSE `data:` の JSON 不正 | 失敗（欠落本文を完成応答にしない） |

### 3.4 malformed tool call と上流セッション切替

provider が有効な tool call を 1 つも返さず可視本文もない場合、生成ヘッダを使う provider に限り上流セッション識別子を切り替えてから、Turn は `failed`（公開済みなら `uncertain`）、Pulse は `failed` とする（リテラルヘッダ・会話履歴・`chat:{id}` は不変）。切り替えで prompt cache は一度冷えるが、会話を恒久的に失うより優先する。

### 3.5 Tool 実行中の human follow-up

`turn_runs.state = tools_pending` の Turn への通常入力は、`(chat_id, request_key)` で重複検査（同一 sender・本文のみ冪等成功、不一致は conflict）のうえ SQLite `COMMIT` 後に staged follow-up として受理する（session / DB scope ごとの上限を適用）。

Tool phase 完了後に `assistant Tool Call → Tool Result 全件 → staged follow-up を FIFO で commit → 次 iteration` の順で確定し、`UserInputInjected` を発行する。`[Current time: ...]` は follow-up の durable acceptance timestamp を使用する。

---

## 4. Context Compaction

### 4.1 発火条件とトリガー

model 送信直前の 1 箇所だけで判定する。`compaction.enabled = false` では閾値・overflow・容量不足・実測超過・出力打ち切りの自動圧縮と復旧をすべて停止する（手動 `/compact` は実行可能）。

```text
should_compact = enabled && context_tokens > context_window - reserve_tokens
```

| 契機 | タイミング |
|---|---|
| 通常入力 / Tool 実行後 / 再開 | 各 model 呼び出し直前 |
| 手動 `/compact [instructions]` | 閾値と `enabled` を無視 |
| Context Overflow / 容量不足 | provider 超過応答時、または最小出力すら確保不能時（未送信） |
| 実測の超過 | 正常応答の `input_tokens > context_window` 時（応答は再生成せず保持） |
| 出力打ち切り | `length` で意図した出力上限より手前で終了（実測 usage あり時） |

### 4.2 Token 推定・出力上限・補正係数

- 1 メッセージの文字数（content / reasoning / tool call 名・引数。画像は 1 枚 **4,800** 文字相当。role 名は数えず UTF-16 単位で絵文字等も 1 文字扱い）を **`4`** で割って切り上げる。system prompt と tool 定義のオーバーヘッドも同じ係数で加算する。
- `context_window` は明示設定 → 同梱モデルカタログ → 既定 **`128000`**。`context_window <= reserve_tokens` のときは減算結果を `0` として扱う。
- Codex Backend を除き、出力上限は `window - 推定入力 - 安全余裕`（安全余裕は `min(4096, 残量/2)`）。API 最小出力（Chat Completions **`1`** / OpenRouter **`16`**［接続先 URL またはプロバイダー ID で判定］/ Responses API **`16`**）を確保できなければ未送信で `OutputCapacityExceeded`。設定値自体が最小出力未満なら compaction 対象外で `OutputLimitBelowApiMinimum`。
- 補正係数は `(provider, model, request_kind, has_tools)` ごとに実測比を EMA（**α = 0.3**, **0.5〜3.0** に clamp、未実測既定 **1.3**）で学習し、`llm_usage_logs.estimated_tokens` から再起動時に再構築する。補正係数は実測値からの差分にだけ掛ける。

### 4.3 保持境界・要約・ファイル追跡・確定

- **保持境界**: 新しい側から `keep_recent_tokens`（既定 `20000`）まで積み上げ、`user` または `assistant` メッセージを境界にする（末尾 tool 結果だけで超過時は手前の assistant tool call を境界。全体が予算内なら No-op）。`assistant` 境界は split turn。保持メッセージは結合・並べ替え・末尾 assistant 削除をせず原文のまま連結する。
- **要約**: 履歴は前回 checkpoint を `<previous-summary>` として更新し、split turn では履歴要約とターン前半要約を別リクエストで生成して `\n\n---\n\n**Turn Context (split turn):**\n\n` で連結する（両方成功時のみ commit）。入力はタグ付きプレーンテキスト（`[User]:` / `[Assistant]:` / `[Assistant tool calls]:` / `[Tool result]:` / `[Tool error]:`、reasoning 除外、Tool Result は先頭 **2,000 文字 + 省略文字数**）。送信前に会話・checkpoint・追加指示へ秘密 redaction を適用する。
- **入力上限と分割**: 要約全体の予算は `context_window - min(max_output_tokens, context_window / 2)`（`compaction` 補正係数で換算）。固定部分を超える checkpoint は先に最大 **3 回**再要約し、追加指示は削らず会話を古い順に分割要約する（固定部分と先頭すら収まらない場合は入力容量不足で元 context を保持）。処理全体の上限は **600 秒**。容量超過時は予算を半分以下に縮めて最大 **2 回**再送する。
- **ファイル追跡**: 要約対象の `read` / `write` / `edit` の `path` 引数を収集し、`read`（成功のみ）→ `read_files`、`write` / `edit`（エラーでも変更可能性あり）→ `modified_files`（`invalid_arguments` は除外）。前回 checkpoint の一覧を引き継ぎ、リクエスト時に `<read-files>` / `<modified-files>` で末尾へ付記する。
- **確定と投影**: checkpoint は `summary` / `tokens_before` / `read_files` / `modified_files` を持つ。圧縮後の推定入力も出力上限・最小出力で検証してから、checkpoint・保持メッセージ・`last_usage = None` を `chats.revision` の CAS で保存する（失敗・競合時は未保存の圧縮結果で model を呼ばない）。投影時は `[CONTEXT CHECKPOINT — REFERENCE ONLY]` ヘッダーを付ける。

### 4.4 使用量アンカー

`ContextUsageAnchor` は `after_message_index` / `input_tokens` / `output_tokens` / `request_overhead_tokens` / `model_key` / `request_shape_hash` を持つ。投影式は `measured + calibrated(trailing + current_overhead - measured_overhead)`（最終値のみ 0 clamp）。

- 空応答の再試行で runtime guard を足して再送した場合、その追加メッセージ分も `request_overhead_tokens` に含める。
- `input_tokens` と `output_tokens` が両方 0 の usage は無視し、既存アンカーを維持する。
- `request_shape_hash` は system prompt / tool 定義 / model が対象（一時的な channel context は `request_overhead_tokens` 差分で吸収）。
- 破棄条件: checkpoint 新規作成 / 競合再構築 / tool output 補修で件数変化 / Sleep 切り詰め / request shape 変化 / 全ゼロ usage のみ。

### 4.5 Fallback・Context Overflow・出力打ち切り復旧

要約は best-effort で、失敗時は元の snapshot を壊さない（要約失敗・空応答・tool call 返却・`IncompleteResponse`・split turn 片方失敗・競合時は commit しない）。要約リクエストは `600` 秒上限・`3` 回試行を共有し、バックオフと `Retry-After` 待機もその内側で行う。

- **Overflow / 容量不足復旧**: HTTP `413`（本文空、`Payload Too Large` の HTML、非 JSON でも）および context 上限を示す `400` / `422`（`context_length_exceeded`, `maximum context length`, `prompt is too long` 等）と送信前 `OutputCapacityExceeded` を対象に、**未公開出力時のみ** 1 回だけ圧縮・CAS 保存・`turn_runs.model_request_hash` 更新・同一 iteration 再送を行う。
- **出力打ち切り（`length`）復旧**:
  - `compaction.enabled = true`・初回・usage あり・実測 `output_tokens < max_output_tokens` のときだけ 1 回圧縮再送する（Overflow とは異なり、公開済み途中出力がある場合も `AssistantMessageDiscarded` を 1 回通知して再送する）。意図上限まで生成し切った `length`・usage なし・`enabled = false`・2 回目の打ち切りでは再送しない。
  - 復旧しない場合は生成済み本文に `finish_reason = max_output_tokens` を付けて Session snapshot と `messages` の両方に保存し（`GET /api/history` / SSE / WS / TUI / Discord / Telegram で同じ値を使う。本文 0 文字ならエラー）、テキストのみチャネルには注意文を添える。
  - 未完成の Tool Call は実行しない。非復旧時は各呼び出しを失敗結果として保存して対応を保つ（2 回目は追加しない）。
- 実行済み Tool は再実行せず model 推論のみ送り直す。request-only の修正指示は会話外に保持されるため圧縮で失われない。

### 4.6 Archive

compaction 発火時（および Sleep Batch クリア前）に、既存 checkpoint と保持メッセージを `## role` + 本文 + `---` 形式で `<state_root>/runtime/groups/<channel>/<chat_id>/conversations/<timestamp>-<unique_suffix>.md`（Secret は `runtime/secret_groups/`）へ保存する。三層 redaction・権限 `0600`・temp→rename 原子的書込（同名上書きなし）。失敗時は `warn` のみで続行する。

### 4.7 設定リファレンスと検証

| 設定 | 既定値 | 制約・役割 |
|---|---:|---|
| `compaction.enabled` | `true` | 全体設定のみ。`false` で自動圧縮・復旧停止（`/compact` は可） |
| `compaction.reserve_tokens` | `16384` | `>= 0`（`context_window` 以上でもエラーにせず 0 扱い） |
| `compaction.keep_recent_tokens` | `20000` | `>= 0` |
| `compaction.model_overrides` | `{}` | `provider/model` 完全一致（大文字小文字区別） |
| `max_history_messages` | `50` | `>= 1` |
| `providers.<id>.models.<model>.context_window_tokens` | カタログ / `128000` | `>= 1` |
| `providers.<id>.models.<model>.max_output_tokens` | カタログ / `16384` | `>= 1` |

---

## 5. Durable Turn State

### 5.1 `request_key` と重複受付防止

| Ingress | `request_key` |
|---|---|
| Discord / Telegram | channel / thread / platform message ID |
| Web | client request ID または user message ID |
| Webhook | receiver ID / `event_id`・`id`・`message_id`（なければ payload JSON の SHA-256） |
| CLI / TUI | 明示入力ごとの UUID |
| Agent 間 Turn | origin ID / 派生元 Turn ID / 派生 sequence |

`UNIQUE(chat_id, request_key)` により、重複時は新規作成せず既存 Turn を返す（`completed` → 保存済み結果、実行中 → 処理中応答、`failed`/`uncertain`/`cancelled` → その旨の終端応答）。

### 5.2 状態遷移と失敗の可視化

正規遷移: `accepted → input_committed → model_pending → model_completed → (tools_pending → tools_completed → model_pending)* → completed`。エラー時は `failed` / `uncertain` / `cancelled` へ遷移する（不正遷移は DB 更新前に拒否）。

- `failed` / `uncertain` 遷移時は、同一トランザクションで会話に `message_kind = turn_failure` と session snapshot 末尾に `<system-event kind="turn_failure">` を記録する（分けると WebUI リロード後に失敗が消え、起動時 recovery でも補完されない）。
- 利用者向け文言と内部診断は分離し、`uncertain` では再実行でなく結果確認を促す（回復予約時は自動再開の旨と目安時間を添える）。push チャネルにも同じ文言を使う。

### 5.3 Tool 実行台帳

既存 `tool_calls` テーブルを Tool 実行台帳として使い、claim・状態遷移・入力整合確認・結果再利用・`uncertain` 判定を行う。`tool_input` は JSON 構造を保ったままシークレットをサニタイズして保存し、実行と `input_hash` には元の入力を使う（`bash` の `required_env` は claim 前に解決し、入力サニタイズと子プロセス環境に同じ値を使う）。

- **非 read-only の実行順序**: `claim`（実行前に台帳行作成を保証。未登録なら作成→`running`、`input_hash` や `idempotency` 分類の変更は拒否）→ 実行 → 同一トランザクションで `succeeded`（出力・完了時刻）または `failed`（`error_kind`・サニタイズ済みエラー）を保存。
- **read-only ツール**: claim を経ず、並列ブロック完了後にブロック全体を 1 トランザクションで終端状態（`succeeded` / `failed`）として記録する。重複 `(turn_id, id)` は `input_hash` / `tool_name` / `idempotency_class = read_only` の一致時のみ既存行を維持し、不一致はブロック全体を rollback する。
- **ガード拒否停止**: 1 Run 内で実際のポリシー拒否（`guard_denied`）が 3 回に達すると停止する。`invalid_input` / `not_found` / `upstream` / `timeout` は加算せず、未実行要求は台帳に記録しない。
- **クラッシュリカバリ**: 起動時、`running` の Tool は `idempotency` 分類に関わらずすべて `uncertain` へ移す（`pending` はそのまま）。成功済み Tool は同一 Turn 内で再実行せず保存済み結果を再利用する。

| `error_kind` | 判定元 |
|---|---|
| `guard_denied` | コマンド/パス検閲、workspace 外アクセス、`web_fetch` URL/コンテンツ検証 |
| `invalid_input` | 必須引数欠落、スキーマ不一致、不正 URL、JSON 解析失敗 |
| `timeout` | `bash` / `web_fetch` / `grep` / `find` のタイムアウト |
| `exit_nonzero` | `bash`・`rg`・`fd` の非 0 終了 |
| `not_found` | ファイル / パス / スキル / エージェント / ツール不在 |
| `upstream` | DNS / HTTP エラー / MCP transport / チャネル API エラー |
| `tool_error` | その他 |

| `idempotency` 分類（既定 `non_idempotent`） | 意味 |
|---|---|
| `read_only` | 外部状態を変更しない |
| `idempotent` | 同じ idempotency key で重複排除可能 |
| `non_idempotent` | 再実行で副作用が重複し得る |

| Tool 状態 | 実行規則 |
|---|---|
| `pending` | claim 後に実行可能 |
| `running` | 実行中（recovery 時は `uncertain` へ移行） |
| `succeeded` | 保存済み `tool_output` を返し再実行しない |
| `failed` / `uncertain` | 自動再実行しない |

### 5.4 Crash Recovery と定期再投入

起動時 recovery は再開条件を証明できない Turn を推測で再開せず停止させる。同時に `running` の Tool はすべて `uncertain` へ移行する。

| 状態 | 処理 |
|---|---|
| `accepted` / `input_committed`（永続要求あり） | そのまま残し定期 scan が再投入（resume 時に Config fingerprint 一致を検証、不一致は終了） |
| `tools_completed`（永続要求あり） | そのまま残し未確定 follow-up 反映後に次 model iteration だけを再開（Tool 再実行なし） |
| `accepted` / `input_committed`（永続要求なし） | `failed` |
| `model_pending` / `model_completed` / `tools_pending` / `tools_completed`（永続要求なし） | `uncertain` |
| 端末 4 状態 | 変更しない |

容量不足で保留した Turn がある状態で実行枠が空いたときと、Turn が失敗したときに即時起床し、定期 scan（既定 **5 秒**、Normal / Secret 両 DB）を併用する。次の順で処理する。

1. **terminal staged promotion**: 端末 Turn に残った `seq IS NULL` の human message の sender・本文・message ID・受信 timestamp を新 root Turn へ昇格（新 Turn の受理後にだけ旧 staged 行を削除するため、accept 後再起動でも同一 `request_key` を再利用できる）。
2. **durable Turn 再投入**: `accepted` / `input_committed` / `tools_completed` を当プロセスで 1 回再投入（CAS で重複防止）。
3. **失敗 Turn の回復**: `due_at` 経過後の回復を受付（1 の昇格後に行うため、失敗後にユーザーが送った follow-up は回復を `superseded` にする）。

永続要求 JSON が解釈不能な場合は `error_kind = durable_payload_invalid`（固定サニタイズ文言）で終端化し、`origin_id` があれば終端理由も同一トランザクションで記録する（`accepted`/`input_committed` → `failed`、`tools_completed` → `output_published` に応じて `failed`/`uncertain`）。DB 読取失敗・容量不足は次 tick で再試行する。

### 5.5 安全停止の原則

次のいずれかに当たる場合、同じ Turn を推測で再開せず `failed` / `uncertain` で停止する。

- partial output をすでに公開済み（`output_published = true`）
- 同じ Tool Call ID に異なる input が渡された
- Tool 実行結果が不明（`running` のまま停止）
- 同一 `request_key` へ異なる本文が再受付された

---

## 6. 失敗した実行の回復

### 6.1 失敗分類と回復方針

失敗した実行自体は再開せず、履歴の続きとして**新しい実行**を起動する。回復予約は失敗記録と同一トランザクションで `recoveries` に書き込む。

| 分類 | 対象 | 最大試行回数（元実行含む） |
|---|---|---|
| `transient` | 429 / 5xx / 接続失敗 / 途中終了ストリーム / iteration deadline | `3` |
| `malformed` | 使えない応答（`InvalidResponse`） | `2` |
| `interrupted` | timeout / panic / shutdown / 再起動中断 | `2` |
| `permanent` | 認証・設定・context 超過・無効要求・stop condition・resume 検証失敗等 | 回復しない |

待機時間は初回 **`5` 分後**、次の失敗時は **`15` 分後**（連鎖全体の `chain_id` / `attempt` で上限管理）。

### 6.2 回復の予約と起動（Turn / Pulse）

| 実行 | 対象・予約箇所 | 起動と二重実行防止 |
|---|---|---|
| Turn | 外部入力始点（`chain_depth = 0`）で永続要求ありのもの（`uncertain` 含む、`agent_send` 連鎖 `chain_depth > 0` は対象外）。`failed`/`uncertain` 遷移と起動時回収で予約 | `due_at` 到来後、別 Turn 受付済みなら `superseded`、routing 復元不能なら `abandoned`。`request_key = recovery:{recovery_id}` で新規受付して `dispatched` にし二重起動を防止。入力を `<system-event kind="turn_recovery">`（失敗理由・試行回数・`tool_calls.state = uncertain` のツール名・完了済み副作用を繰り返さない指示）として渡す |
| Pulse | 全 intention（`once` 含む）。Activation 失敗記録と起動時の `running` run 回収で予約 | 起動まで通常 due 判定を止め、`due_at` 到来・active turn なし時に `due_key = {元の due_key}:recovery:{attempt}` と `attention_snapshot` で起動し、同一トランザクションで `dispatched` にする。無効化・削除済み intention は `abandoned` |
