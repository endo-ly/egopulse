# EgoPulse DB Schema

SQLite データベースのスキーマ・テーブル定義・マイグレーション機構。

## 目次

1. [全体構成と ER 図](#1-全体構成と-er-図)
2. [テーブル定義](#2-テーブル定義)
3. [設計上の注意点](#3-設計上の注意点)
4. [secret.db（秘匿会話用データベース）](#4-secretdb秘匿会話用データベース)
5. [バックアップ・復元](#5-バックアップ復元)

---

## 1. 全体構成と ER 図

```
egopulse.db (SQLite / WAL mode) — ConversationScope::Normal のストレージ先
├── db_meta                  — スキーマバージョン管理（key-value）
├── schema_migrations        — マイグレーション適用履歴
├── chats                    — チャットメタデータ・チャンネルアイデンティティ
├── messages                 — メッセージ履歴
├── messages_fts             — messages 全文検索用 External Content FTS5
├── sessions                 — セッションスナップショット（シリアライズ済み会話）
├── tool_calls               — ツール呼び出し記録
├── llm_usage_logs           — LLM API 使用量ログ
├── sleep_runs               — スリープバッチ実行履歴（run集約log）
├── sleep_run_steps          — Sleep step実行log（run×step）
├── sleep_step_checkpoints   — Step処理checkpoint（agent×step×source state）
├── pulse_runs               — Pulse（注意活性化）実行履歴
├── episode_events           — エピソード記憶台帳（Event Extraction で蓄積）
├── episode_events_fts       — episode_events 全文検索用 External Content FTS5
├── episode_rollups          — エピソード記憶の週次/月次派生要約（rollup で生成）
├── episode_rollups_fts      — episode_rollups 全文検索用 External Content FTS5
├── memory_snapshots         — スリープ実行中のメモリファイル更新履歴（run×file log）
├── turn_runs                — Turn実行状態機械（durable turn lifecycle）
├── turn_origins             — origin（人間入力の chain）ごとの実行 turn 数・終端理由
├── recoveries               — 失敗した Turn / Pulse run の回復台帳
└── agent_avatars            — WebUI 用 agent アイコン画像（BLOB）
```

| 項目 | 値 |
|------|----|
| スキーマバージョン管理 | バージョンベース（`SCHEMA_VERSION` 定数）。詳細は [§3](#3-設計上の注意点) |
| DBファイル | `{state_root}/runtime/egopulse.db` |

---

### ER 図

```
┌──────────────────┐       ┌──────────────────┐
│    chats         │1    * │    messages      │
│──────────────────│───────│──────────────────│
│ chat_id (PK)     │       │ (id, chat_id) PK │
│ chat_title       │       │ sender_id        │
│ chat_type        │       │ content          │
│ last_message_time│       │ sender_kind      │
│ channel          │       │ timestamp        │
│ external_chat_id │       └──────────────────┘
│ agent_id         │
│                  │
│                  │1    1 ┌──────────────────┐
│                  │───────│   sessions       │
│                  │       │──────────────────│
└──────────────────┘       │ chat_id (PK)     │
        │                  │ messages_json    │
        │                  │ updated_at       │
        │                  └──────────────────┘
        │
        │1    *
        │───────┌──────────────────┐
        │       │  tool_calls      │
        │       │──────────────────│
        └───────│ chat_id (FK)     │
                │ id               │
                │ message_id       │
                │ (id, chat_id,    │
                │  message_id) PK  │
                │ tool_name        │
                │ tool_input       │
                │ tool_output      │
                │ timestamp        │
                └──────────────────┘

        │1    *
        │───────┌──────────────────┐
        │       │  llm_usage_logs  │
        │       │──────────────────│
        └───────│ id (PK)          │
                │ chat_id          │
                │ caller_channel   │
                │ provider         │
                │ model            │
                │ input_tokens     │
                │ output_tokens    │
                │ total_tokens     │
                │ request_kind     │
                │ created_at       │
                └──────────────────┘

        ┌──────────────────┐       ┌──────────────────┐
        │   sleep_runs     │1    * │memory_snapshots  │
        │──────────────────│───────│──────────────────│
        │ id (PK)          │       │ id (PK)          │
        │ agent_id         │       │ run_id           │
        │ status           │       │ agent_id         │
        │ trigger_type     │       │ file             │
        │ started_at       │       │ content_before   │
        │ finished_at      │       │ content_after    │
        │ source_chats_json│       │ created_at       │
        │ source_digest_md │       └──────────────────┘
        │ input_tokens     │
        │ output_tokens    │
        │ total_tokens     │
        │ error_message    │
        └──────────────────┘

        ┌──────────────────┐
        │  episode_events  │
        │──────────────────│
        │ id (PK)          │
        │ agent_id         │
        │ kind             │
        │ sleep_run_id     │
        │ recall_count     │
        │ last_recalled_at │
        │ (agent_id,       │
        │  experienced_at) │
        └──────────────────┘

        ┌──────────────────┐
        │ episode_rollups  │
        │──────────────────│
        │ id (PK)          │
        │ agent_id         │
        │ granularity      │
        │ period_key       │
        │ summary_md       │
        │ (agent_id,       │
        │  granularity,    │
        │  period_key) UQ  │
        └──────────────────┘

        ┌──────────────────┐
        │   pulse_runs     │
        │──────────────────│
        │ id (PK)          │
        │ agent_id         │
        │ intention_id     │
        │ due_key          │
        │ chat_id          │
        │ message_id       │
        │ status           │
        │ started_at       │
        │ finished_at      │
        │ output_kind      │
        │ output_text      │
        │ error_message    │
        └──────────────────┘

┌──────────────────┐       ┌──────────────────┐
│──────────────────│       │──────────────────│
│ key (PK)         │       │ version (PK)     │
│ value            │       │ applied_at       │
└──────────────────┘       │ note             │
                           └──────────────────┘
```

---

## 2. テーブル定義

DDL の正本は `src/storage/migration.rs`。本節は各テーブルのカラムの意味・制約・操作を説明する。

### chats

チャットメタデータとチャンネル横断のアイデンティティマッピング。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| chat_id | INTEGER | PK (auto) | 内部ID |
| chat_title | TEXT | nullable | ユーザーが付ける表示名。未設定は NULL（セッションの識別には使わない） |
| chat_type | TEXT | NOT NULL DEFAULT 'private' | チャット種別 |
| last_message_time | TEXT | NOT NULL | 最終メッセージ時刻（RFC3339） |
| channel | TEXT | nullable | チャンネル識別子（`cli`, `web`, `discord`, `telegram`） |
| external_chat_id | TEXT | nullable | 外部プラットフォームのチャットID |
| agent_id | TEXT | NOT NULL DEFAULT 'default' | エージェント識別子。エージェント単位の記憶読み込みやチャネル紜付けに使用 |
| revision | INTEGER | NOT NULL DEFAULT 0 | 会話変更ごとに増加する整数CAS。timestamp を競合判定から排除 |
| next_message_seq | INTEGER | NOT NULL DEFAULT 1 | 次に発行する chat 内 message sequence |
| archived | INTEGER | NOT NULL DEFAULT 0 | 1 のとき Web UI のセッション一覧でアーカイブ扱い（履歴・記憶・Turn は保持） |
| pinned | INTEGER | NOT NULL DEFAULT 0 | 1 のときセッション一覧の先頭に固定 |
| upstream_session_id | TEXT | nullable | 生成ヘッダに使う上流セッションIDの上書き。NULL は会話IDからの導出値 |

**制約**:
- `(channel, external_chat_id)` の UNIQUE インデックス。channel 横断で同じ外部チャットを二重登録しない
 `pinned` 降順 → `last_message_time` 降順 → `chat_id` 降順で返す。`surface_thread` は `external_chat_id` から導出し、表示名の変更では変わらない。

#### Channel Log (Multi-Agent Room)

Multi-Agent Room では共有の Channel Log チャットが作成される。

- `external_chat_id`: `discord:{channel_id}:multi-room-log`
- `chat_type`: `channel_log`
- `agent_id`: `""`（空文字）
- `session` 行は持たない（`messages` テーブルのみ使用）
- 対象エージェント向けの参照は公開会話（ユーザー発言、最終 assistant 応答、`agent_send`）に絞る

---

### messages

全チャンネルのメッセージ履歴。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| id | TEXT | PK（複合） | プラットフォーム固有のメッセージID |
| chat_id | INTEGER | PK（複合） | chats.chat_id への参照 |
| sender_id | TEXT | NOT NULL | 統一送信者識別子（例: `"lyre"`, `"user:discord:123"`, `"system"`, `"pulse"`） |
| content | TEXT | NOT NULL | メッセージ本文 |
| sender_kind | TEXT | NOT NULL | 送信者種別（`user`, `assistant`, `system`）。`tool` はエージェント間通信（`agent_send`）専用のレガシー値 |
| timestamp | TEXT | NOT NULL | RFC3339 タイムスタンプ |
| message_kind | TEXT | NOT NULL DEFAULT 'message' | メッセージ種別（`message`, `agent_send`, `system_event`, `tool_call`, `turn_failure`） |
| recipient_agent_id | TEXT | nullable | 受信エージェント ID。Multi-Agent Room で使用 |
| seq | INTEGER | nullable | chat 内の単調増加 sequence。因果順序の根拠。未割当は NULL |
| turn_id | TEXT | nullable | 所属 Turn（`turn_runs`）。legacy 行は NULL |
| parent_message_id | TEXT | nullable | Tool Result 等が参照する親 message |
| finish_reason | TEXT | nullable | モデルが出力上限で停止した理由（`max_output_tokens`）。正常完了・対象外の行は NULL |

**制約**:
- `(chat_id, seq)` の部分 UNIQUE インデックス（`WHERE seq IS NOT NULL`）

NULL の `seq` は index 対象外（SQLite の `NULL ≠ NULL` 仕様）。未割当行が複数存在しても衝突しない。

`seq IS NOT NULL` が committed conversation history の境界である。

| 行 | 意味と扱い |
|---|---|
| `seq` あり | committed conversation history。append-only かつ immutable |
| `seq` なし（NULL） | Tool phase 中に durable staging された未消費の follow-up。履歴・session preview・Sleep source の対象外。`turn_id` に current `tools_pending` / `tools_completed` Turn を持つ |

staged row は Tool phase 完了後に FIFO で seq を割り当て、session snapshot・`chats.revision`・`chats.next_message_seq` と同一トランザクションで commit する。`tools_completed` recovery は、この commit が中断された場合も同じ操作を再実行する。

履歴ページングは `seq` カーソルベースで、Channel Log（`agent_send` / `system_event`）向けに snapshot を更新しない保存経路を持つ。

#### `message_kind` の種類

| 値 | 説明 |
|----|------|
| `message` | 通常のチャットメッセージ（デフォルト） |
| `agent_send` | エージェント間通信。`sender_kind` は `tool`、`recipient_agent_id` に宛先エージェント ID が設定される |
| `system_event` | システムイベント。停止条件によるターン拒否や LLM 失敗を記録。`sender_id` は `"system"`、`sender_kind` は `system`。`content` は JSON 形式（`{"reason": "ChainDepthExceeded"}` 等）。回復 Turn の入力もこの種別で、`content` は回復の指示文、LLM には `<system-event kind="turn_recovery">` として渡す。Pulse の synthetic input も同種別（`sender_id` は `"pulse"`） |
| `tool_call` | ツール実行結果。`sender_kind` は `assistant`、`content` は JSON 文字列（`{tool, status, result, input}`） |
| `turn_failure` | Turn または Pulse Activation が結果を返さず終了した記録。`sender_id` は `"system"`、`sender_kind` は `system`、`content` はユーザー向けサマリ（回復を予約した場合はその案内を含む）。同じ transaction で session snapshot に `<system-event kind="turn_failure">`（Pulse は `pulse_failure`）として追記し、LLM の文脈に含める |

---

### sessions

セッションのスナップショット。LLM の会話コンテキスト全体（ツールブロック含む）を JSON として格納。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| chat_id | INTEGER | PK | chats.chat_id と1:1 |
| messages_json | TEXT | NOT NULL | `ContextSnapshot` エンベロープ（`version` / `checkpoint` / `messages` / `last_usage`）。`messages` の各要素は `finish_reason`（`max_output_tokens` など）を任意で持つ |
| updated_at | TEXT | NOT NULL | 監査時刻（RFC3339）。競合判定には使用せず整数 `chats.revision` を使用 |
| snapshot_through_seq | INTEGER | NOT NULL DEFAULT 0 | `messages_json` へ反映済みの最終 message seq。`base + seq>snapshot_through` でLLM contextを構築 |

**設計ポイント**:
- snapshot の交換（`/compact`）と切り詰め（Sleep Batch）は `chats.revision` の CAS 付きで行う
- 楽観排他: `expected_updated_at` と実際の `updated_at` を比較し、競合時は `SessionSnapshotConflict` エラー
- `messages_json` にはツール呼び出しブロックも含まれるため、セッション再開時に完全なコンテキストを復元可能
- 出力上限で打ち切られた final message は `finish_reason` を保持し、通常完了と区別できる。復旧不能な打ち切り Tool Call は失敗結果として同じ snapshot に保存され、次の Turn で実行対象にならない
- `checkpoint` は畳んだ履歴の要約、`last_usage` は直近の実測 usage とその適用範囲を持つ。checkpoint はメッセージとして重複保存しない
- `last_usage` は `after_message_index` / `input_tokens` / `output_tokens` / `request_overhead_tokens` / `model_key` / `request_shape_hash` を持つ。`request_overhead_tokens` は計測したリクエストのうち会話メッセージ以外（system prompt・tool 定義・checkpoint・request-only メッセージ）の推定値
- 自動 compaction の checkpoint は model 送信前に `chats.revision` の CAS で保存する。`/compact` も同じ経路を使う
- 旧形式（`Message` 配列）は schema v23 / secret v9 のマイグレーションでエンベロープへ包まれる
- `messages.finish_reason` は schema v24 / secret v10 で追加。打ち切り状態は Session snapshot だけでなく履歴行にも保存され、`GET /api/history` と SSE / WebSocket の最終応答が同じ値を返す

---

### tool_calls

LLM ツール/ファンクション呼び出しの実行記録。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| id | TEXT | NOT NULL, composite PK | プロバイダ由来のツール呼び出しID |
| chat_id | INTEGER | NOT NULL, FK, composite PK | chats.chat_id |
| message_id | TEXT | NOT NULL, composite PK | 対象 assistant メッセージID |
| tool_name | TEXT | NOT NULL | ツール/ファンクション名 |
| tool_input | TEXT | NOT NULL | 入力パラメータ（元の JSON 構造を保ったサニタイズ済み JSON） |
| tool_output | TEXT | nullable | 出力結果（JSON）。成功時の実行結果保存に使用 |
| timestamp | TEXT | NOT NULL | RFC3339 タイムスタンプ |
| turn_id | TEXT | nullable | 所属 Turn（`turn_runs`）。legacy 行は NULL |
| state | TEXT | NOT NULL DEFAULT 'pending' | Tool実行状態。`pending`/`running`/`succeeded`/`failed`/`uncertain` |
| input_hash | TEXT | nullable | 元の canonical input の hash。同一call IDでのinput整合確認 |
| idempotency_class | TEXT | nullable | 再実行可能性分類。`read_only`/`idempotent`/`non_idempotent` |
| idempotency_key | TEXT | nullable | idempotent Tool の重複排除 key |
| started_at | TEXT | nullable | 実行開始時刻 |
| finished_at | TEXT | nullable | 完了時刻 |
| error_kind | TEXT | nullable | 失敗分類（`tool_error` / `guard_denied` / `invalid_input` / `timeout` / `exit_nonzero` / `not_found` / `upstream`） |
| error_message | TEXT | nullable | sanitized error 概要 |

**制約**:
- `(turn_id, id)` の部分 UNIQUE インデックス（`WHERE turn_id IS NOT NULL`）

`turn_id + tool_call_id` で Tool Call を一意にし、成功結果を再利用する。NULL の `turn_id`（legacy 行）は index 対象外。

read-only ツール（`idempotency_class = read_only`）は claim を経ず、並列ブロック完了後に実行結果を `succeeded` / `failed` の終端状態で直接 INSERT する。実行前に JSON 解析で拒否された要求は read-only / non-read-only とも記録しない。`tool_input` はサニタイズ済み JSON、`input_hash` は元の入力から計算される。方針の詳細は [tools.md §Tool 実行台帳](./tools.md#tool-実行台帳) を参照。

**設計ポイント**:
- `id` は OpenAI/Codex などのプロバイダが返す call id であり、永続化上のグローバルIDではない
- 同じプロバイダ call id が別 assistant メッセージで再利用されても履歴を保持できるよう、主キーは `(id, chat_id, message_id)`
- 新規台帳テーブルは作らず、本テーブルを Tool 実行台帳として拡張する（`Database`（tool.rs）が claim・状態遷移・結果再利用を担う）

---

### llm_usage_logs

LLM API の使用量ログ。トークン消費の追跡とコスト管理に使用。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| id | INTEGER | PK (auto) | 内部ID（AUTOINCREMENT） |
| chat_id | INTEGER | NOT NULL | chats.chat_id への参照 |
| caller_channel | TEXT | NOT NULL | 呼び出し元チャンネル（`cli`, `web`, `discord`, `telegram`） |
| provider | TEXT | NOT NULL | LLM プロバイダ名（`openai`, `openrouter`, `ollama` 等） |
| model | TEXT | NOT NULL | モデル名 |
| input_tokens | INTEGER | NOT NULL | 入力トークン数 |
| output_tokens | INTEGER | NOT NULL | 出力トークン数 |
| total_tokens | INTEGER | NOT NULL | 合計トークン数（input + output） |
| request_kind | TEXT | NOT NULL DEFAULT 'agent_loop' | リクエスト種別 |
| estimated_tokens | INTEGER | NOT NULL DEFAULT 0 | 生推定トークン数（UTF-16 コード単位を 4 で割った値）。補正係数の再構築に使用 |
| has_tools | INTEGER | NOT NULL DEFAULT 0 | tool 定義を含む payload か（0/1） |
| cached_input_tokens | INTEGER | NULL | `input_tokens` のうち prompt cache から供給された分。Provider が報告しない場合は NULL、報告して 0 の場合は 0 |
| created_at | TEXT | NOT NULL | RFC3339 タイムスタンプ |

---

### sleep_runs

スリープバッチ（記憶整理処理）の実行履歴。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| id | TEXT | PK | UUID v4 |
| agent_id | TEXT | NOT NULL | エージェント識別子 |
| status | TEXT | NOT NULL | 実行状態（running/success/partial_failure/failed/skipped） |
| trigger_type | TEXT | NOT NULL | 起動トリガー（manual/scheduled/backfill） |
| started_at | TEXT | NOT NULL | 開始時刻（RFC3339） |
| finished_at | TEXT | nullable | 終了時刻（RFC3339） |
| source_chats_json | TEXT | NOT NULL DEFAULT '[]' | 対象チャットID一覧（JSON配列） |
| source_digest_md | TEXT | nullable | ソースダイジェスト（Markdown） |
| input_tokens | INTEGER | NOT NULL DEFAULT 0 | 入力トークン数 |
| output_tokens | INTEGER | NOT NULL DEFAULT 0 | 出力トークン数 |
| total_tokens | INTEGER | NOT NULL DEFAULT 0 | 合計トークン数 |
| error_message | TEXT | nullable | `failed` のエラー、`skipped` のスキップ理由 |

**設計ポイント**:
- 実行しないと判定した Sleep は、理由付きの終了済み `skipped` run として記録する（ステップ・スナップショットは作らない）
- pending 判定の cursor は `finished_at` ではなく `event_extraction` checkpoint
- `trigger` は SQLite 予約語のため `trigger_type` にリネーム
- `status` は step 結果から `finalize_sleep_run` で派生する集約値（running/success/partial_failure/failed/skipped）
- `input_tokens`/`output_tokens`/`total_tokens` は `sleep_run_steps` の SUM から `finalize_sleep_run` で更新

---

### sleep_run_steps

Sleep Batch の step 別実行 log。run 内の各処理工程（event_extraction, episodic_update, semantic_update）の status/token/error を保持。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| sleep_run_id | TEXT | PK（複合）, FK CASCADE | sleep_runs.id への参照 |
| step_name | TEXT | PK（複合）, CHECK | 処理工程名（3種） |
| status | TEXT | NOT NULL, CHECK | 状態（pending/running/success/failed/skipped） |
| started_at | TEXT | nullable | 開始時刻（RFC3339） |
| finished_at | TEXT | nullable | 終了時刻（RFC3339） |
| input_tokens | INTEGER | NOT NULL DEFAULT 0 | 入力トークン数（retry合算） |
| output_tokens | INTEGER | NOT NULL DEFAULT 0 | 出力トークン数（retry合算） |
| error_message | TEXT | nullable | エラーメッセージ |
| metadata_json | TEXT | nullable | step固有の監査情報（JSON） |

---

### sleep_step_checkpoints

agent×step×source 単位の処理 checkpoint。各 step が次回どこから入力を再開するかを保持する state テーブル。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| agent_id | TEXT | PK（複合） | エージェント識別子 |
| step_name | TEXT | PK（複合）, CHECK | checkpoint を所有する step（2種、episodic_update は持たない） |
| source_kind | TEXT | PK（複合）, CHECK | 入力種別（messages/episode_events） |
| source_id | TEXT | PK（複合） | messages: chat_id, episode_events: agent_id |
| cursor_at | TEXT | NOT NULL | 最後に成功処理した行の時刻 |
| cursor_id | TEXT | NOT NULL | 同一時刻内の順序を確定する ID（tie-breaker） |
| updated_at | TEXT | NOT NULL | checkpoint の最終更新時刻 |

**設計ポイント**:
- `episodic_update` は派生データから再計算するため checkpoint を持たない
- `(cursor_at, cursor_id)` の複合 cursor で同一時刻の取りこぼしを防ぐ
- CHECK 制約で step と source_kind の正当な組合せを DB レベルで保証

---

### pulse_runs

Pulse（注意活性化）の実行履歴。due 判定・重複防止・通知紐づけに使用。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| id | TEXT | PK | UUID v4 |
| agent_id | TEXT | NOT NULL | エージェント識別子 |
| intention_id | TEXT | NOT NULL | due になった intention の ID |
| due_key | TEXT | NOT NULL, UNIQUE* | 重複実行防止キー |
| chat_id | INTEGER | nullable | 通知先、または失敗エントリを保存した通常 chat_id。silent・未保存の場合 null |
| message_id | TEXT | nullable | 保存した通知本文または失敗エントリの message ID。silent・未保存の場合 null |
| status | TEXT | NOT NULL | 実行状態（running/success/failed/skipped） |
| started_at | TEXT | NOT NULL | 開始時刻（RFC3339） |
| finished_at | TEXT | nullable | 終了時刻（RFC3339） |
| output_kind | TEXT | nullable | 出力種別（silent/notify） |
| output_text | TEXT | nullable | LLM 出力テキスト、または失敗エントリの本文 |
| error_message | TEXT | nullable | `failed` のエラー、`skipped` のスキップ理由 |
| attention_snapshot | TEXT | nullable | run 開始時点の intention の attention。PULSE.yaml の変更後も当時の注意対象を監査できる |

*UNIQUE 制約は `(agent_id, intention_id, due_key)` の複合。同一 intention の同一 due の二重実行を防ぐ。回復 run は `{元の due_key}:recovery:{attempt}` を使う。

---

### memory_snapshots

スリープ実行中のメモリファイル更新履歴。各 run についてファイル単位の aggregate snapshot（before/after）を記録する。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| id | TEXT | PK | UUID v4 |
| run_id | TEXT | NOT NULL, UNIQUE*, FK CASCADE | sleep_runs.id への参照 |
| agent_id | TEXT | NOT NULL | エージェント識別子 |
| file | TEXT | NOT NULL, CHECK | 対象ファイル（episodic/semantic） |
| content_before | TEXT | NOT NULL | 更新前のファイル内容 |
| content_after | TEXT | NOT NULL | 更新後のファイル内容 |
| created_at | TEXT | NOT NULL | 作成時刻（RFC3339） |

*UNIQUE 制約は `(run_id, file)` の複合。

**設計ポイント**:
- **Aggregate snapshot 方針**: 1回 LLM 呼び出し前提のため、phase ごとではなく run 単位で1ファイルにつき1件の snapshot を保存する
- **完全な2ファイルセット**: finalize 前に2種類の snapshot が揃うことを publication bundle の整合性条件とする。各 Step は成功時に担当 file の snapshot を commit し、未実行・未変更の file は `before == after == base` で補完する。`content_before` は常に Run 開始時の bundle（base）を使用する
- **Publication / Recovery**: 公開処理は `content_before` を precondition とし、`content_after` を原子的に公開する。スタートアップリカバリは `content_after` から再公開し、現状が `before` / `after` のいずれにも一致しない場合は startup を停止する

---

### episode_events

エピソード記憶の台帳（正本）。Sleep Batch の Event Extraction で append-only に蓄積される。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| id | TEXT | PK | Event の安定ID（UUID v4） |
| agent_id | TEXT | NOT NULL | エージェントごとの記憶分離 |
| experienced_at | TEXT | NOT NULL | 出来事の発生時刻（RFC3339） |
| encoded_at | TEXT | NOT NULL | 記憶として符号化された時刻（RFC3339） |
| kind | TEXT | NOT NULL | 記憶上の役割分類（8種） |
| title | TEXT | NOT NULL | 短い見出し |
| body_md | TEXT | NOT NULL | Markdown 本文 |
| ripple_strength | INTEGER | NOT NULL DEFAULT 3 | 再活性化強さ（1〜5） |
| certainty | TEXT | NOT NULL DEFAULT 'stated' | 断定度 |
| sleep_run_id | TEXT | NOT NULL | 抽出元 Sleep Run ID |
| source_refs_json | TEXT | nullable | 根拠メッセージ参照（JSON 配列） |
| recall_count | INTEGER | NOT NULL DEFAULT 0 | 想起参照の累積回数 |
| last_recalled_at | TEXT | nullable | 最後に想起参照された時刻（RFC3339） |
| created_at | TEXT | NOT NULL | DB管理用作成時刻（RFC3339） |
| updated_at | TEXT | NOT NULL | DB管理用更新時刻（RFC3339） |

**CHECK 制約**:
| 対象 | ルール |
|------|--------|
| kind | `'self'`, `'relationship'`, `'world'`, `'feat'`, `'anomaly'`, `'decision'`, `'insight'`, `'rhythm'` のいずれか |
| ripple_strength | 1 以上 5 以下 |
| certainty | `'stated'`, `'derived'`, `'tentative'` のいずれか |

**設計ポイント**:
- **append-only 台帳**: 同一 run_id での再抽出時のみ全削除→再挿入（冪等性担保）。それ以外は追記専用で不変性を維持
- **4 つの複合インデックス**: agent_id 起点 + kind/ripple_strength のフィルタリングと experienced_at ソートをカバー
- **source_refs_json**: 根拠となったメッセージの `(chat_id, message_id)` ペアを JSON 配列として保持。イベントのトレーサビリティを確保
- **recall_count / last_recalled_at**: 想起実績の更新はこの 2 列だけを書き換える。FTS5 同期トリガーは `title` / `body_md` の更新に限定されるため、想起実績の更新で索引は再構築されない

---

### episode_rollups

episodic_update の rollup で生成される週次・月次の派生要約。
`episode_events` から再生成可能な派生キャッシュ。正本は `episode_events`。

| カラム | 型 | 制約 | 説明 |
|--------|-----|------|------|
| id | TEXT | PK | UUID v4 |
| agent_id | TEXT | NOT NULL | 対象エージェント |
| granularity | TEXT | NOT NULL, CHECK | `week` / `month` |
| period_key | TEXT | NOT NULL, UNIQUE* | `2026-W22` / `2026-04` |
| period_start | TEXT | NOT NULL | 期間開始（RFC3339 または日付文字列） |
| period_end_exclusive | TEXT | NOT NULL | 期間終了の排他的境界 |
| summary_md | TEXT | NOT NULL | 要約本文 Markdown |
| max_ripple | INTEGER | NOT NULL, CHECK(1-5) | 期間内 Event の最大 ripple |
| event_count | INTEGER | NOT NULL | 要約対象 Event 数 |
| generated_run_id | TEXT | NOT NULL | 生成した Sleep Run ID |
| created_at | TEXT | NOT NULL | 作成時刻 |
| updated_at | TEXT | NOT NULL | 更新時刻 |

*UNIQUE 制約は `(agent_id, granularity, period_key)` の複合。

---

### 全文検索インデックス（FTS5）

`episode_events` / `episode_rollups` / `messages` を検索するための External Content FTS5 仮想テーブル。本文の正本は元テーブルにあり、FTS5 は転置索引だけを保持する。

| 仮想テーブル | 対象テーブル | 索引列 | tokenizer |
|---|---|---|---|
| `episode_events_fts` | `episode_events` | `title`, `body_md` | `trigram` |
| `episode_rollups_fts` | `episode_rollups` | `summary_md` | `trigram` |
| `messages_fts` | `messages` | `content` | `trigram` |

**共通仕様**:
- `content='<元テーブル>'` / `content_rowid='rowid'` を指定する。元テーブルは TEXT 主キーを持つが通常の rowid テーブルなので、暗黙の `rowid` を対応キーに使う。途中行の削除で rowid に欠番ができても、検索結果は `rowid` で元テーブルへ JOIN して正しい行を返す
- 索引対象列の INSERT / DELETE / UPDATE は同期トリガーで FTS5 に反映する。`episode_events_fts` / `episode_rollups_fts` の初期投入には `'rebuild'` を使うが、`messages_fts` には使わない（後述）

**同期トリガー**:
| 対象 | INSERT | DELETE | UPDATE |
|---|---|---|---|
| `episode_events` | `episode_events_ai` | `episode_events_ad` | `episode_events_au`（`title`, `body_md` 更新時） |
| `episode_rollups` | `episode_rollups_ai` | `episode_rollups_ad` | `episode_rollups_au`（`summary_md` 更新時） |
| `messages` | `messages_ai` | `messages_ad` | `messages_au_del` / `messages_au_ins`（`content`, `message_kind`, `sender_kind` 更新時） |

- `episode_events_au` は `AFTER UPDATE OF title, body_md` に限定する。`recall_count` / `last_recalled_at` の更新では発火しない
- `episode_rollups_au` は `AFTER UPDATE OF summary_md` に限定する。`upsert_episode_rollup` の `ON CONFLICT DO UPDATE` は `AFTER UPDATE` トリガーを発火するため、rollup 内容の更新も同期される
- `messages` の同期トリガーは `WHEN` 条件で索引対象行だけを扱う。索引対象は `message_kind = 'message'` かつ `sender_kind IN ('user', 'assistant')` のみで、`tool_call` / `system_event` / `agent_send` や `system` / `tool` 送信者、巨大な tool JSON は索引しない
- `messages_au_del` は更新前が索引対象だった行を処理し、旧内容の削除と（更新後も索引対象なら）新内容の挿入を 1 トリガー内で行う。`messages_au_ins` は更新前は索引対象外で更新後に索引対象へ入った行だけを挿入する。両者の `WHEN` 条件は排他的なので、SQLite のトリガー発火順に依存しない

**初期投入**:
- `episode_events_fts` / `episode_rollups_fts` はマイグレーション時に `'rebuild'` で既存行を全量投入する
- `messages_fts` は `'rebuild'` を使わず、`message_kind = 'message'` かつ `sender_kind IN ('user', 'assistant')` の行だけを `INSERT ... SELECT` で投入する。マイグレーション再実行に備えて `'delete-all'` で索引を空にしてから同じ条件で再投入する

**書き込み契約**:
- 本番コードで `messages` に書き込む際は `INSERT OR REPLACE` / `REPLACE INTO` を使わない。SQLite の既定設定（`recursive_triggers = OFF`）では REPLACE による既存行の削除で `AFTER DELETE` トリガーが発火せず、FTS5 に旧内容の索引が残るため。`messages` は append-only で、更新は明示的な `UPDATE` を使う
- バックアップは `VACUUM INTO` で取得し、元テーブルの rowid と FTS5 索引の対応を維持する

---

### turn_runs

Turn 実行の状態機械。受付・入力保存・model iteration・Tool 実行・完了・失敗・uncertain のライフサイクルを永続化し、重複受付防止と安全な再試行・復旧判断を可能にする。詳細は [session-lifecycle.md §10](./session-lifecycle.md#10-durable-turn-state) を参照。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| turn_id | TEXT | PK | Turn 一意ID（UUID v4） |
| chat_id | INTEGER | NOT NULL | 対象 conversation |
| request_key | TEXT | NOT NULL, UNIQUE* | 同一受付の重複防止 key。`chat_id + request_key` で一意 |
| state | TEXT | NOT NULL, CHECK | Turn 状態（10 種）。自由文字列不可 |
| current_iteration | INTEGER | NOT NULL DEFAULT 0 | 現在の model loop 位置 |
| input_message_id | TEXT | nullable | user input message 参照 |
| final_message_id | TEXT | nullable | 最終 assistant message 参照 |
| config_revision | INTEGER | NOT NULL DEFAULT 0 | Turn 開始時の Config revision |
| config_fingerprint | TEXT | nullable | Config 内容の識別 hash |
| model_request_hash | TEXT | nullable | 現在 iteration の固定 request hash（retry 同一性確認） |
| model_attempt | INTEGER | NOT NULL DEFAULT 0 | 現在 iteration の試行回数 |
| output_published | INTEGER | NOT NULL DEFAULT 0 | delta/narration/Tool Call 等を外部公開済みか（0/1）。公開済みなら retry 不可 |
| error_kind | TEXT | nullable | 最終失敗分類 |
| error_message | TEXT | nullable | sanitized error 概要 |
| accepted_at | TEXT | NOT NULL | 受付時刻 |
| updated_at | TEXT | NOT NULL | 最終更新時刻 |
| finished_at | TEXT | nullable | 完了・停止時刻 |
| request_payload_hash | TEXT | nullable | 受付時の user input 本文 hash。再受付で同一 `request_key` に異なる本文が渡された場合に拒否する |
| scheduled_request_json | TEXT | nullable | accepted Turn の実行要求（`PersistedScheduledTurn` の versioned JSON）。再起動後に Dispatcher がこれから再実行する |
| origin_id | TEXT | nullable | Agent Send chain の identity。root Turn は自身の `turn_id`、子 Turn は親の `origin_id` を継承する |

`scheduled_request_json` の `PersistedScheduledTurn` には、通常受付または terminal staged promotion 時の human input 受信時刻 `received_at` も保存する。promotion では staged message の timestamp を引き継ぐため、再起動後も Direct Input の時刻表示と message provenance が変わらない。

*UNIQUE 制約は `(chat_id, request_key)` の複合。同じ受付を再受付した場合は新規 Turn を作らず既存 Turn を返す。

**Turn 状態**:

| 状態 | 意味 |
|---|---|
| `accepted` | 受付済み。input 未保存なら保存 |
| `input_committed` | user input 保存済み。model iteration 開始可能 |
| `model_pending` | model 呼出し中。外部出力・Tool 実行がなく request hash 一致なら retry 可能 |
| `model_completed` | model 応答受信済み。保存済み response/Tool Call から続行 |
| `tools_pending` | Tool 実行中。`tool_calls` 状態を確認 |
| `tools_completed` | Tool 実行完了。未commitの staged follow-upがあれば先に反映し、次 iteration または finalize へ。`scheduled_request_json` があれば crash 後も Tool を再実行せず次の model iteration を resume |
| `completed` | 完了。保存済み結果を返し新規実行しない |
| `failed` | 失敗。この Turn 自体は再開しない。回復は新しい Turn が担う（`recoveries`） |
| `cancelled` | キャンセル。再開せず、回復もしない |
| `uncertain` | 再開可否不明（crash 後の running Tool 等）。この Turn 自体は再開しない。回復は新しい Turn が担う（`recoveries`） |

**設計ポイント**:
- 状態遷移は Rust enum と中央定義した transition rule で管理し、許可されていない遷移は DB 更新前に拒否する
- Turn の終端理由と `origin_id` の terminal reason は同一 transaction で記録する
- 重複受付防止・retry 規則・crash recovery の詳細は [session-lifecycle.md §10](./session-lifecycle.md#10-durable-turn-state) を参照

---

### turn_origins

origin（人間入力の chain）の実行状態の正本。chain が停止条件（LLM failure / chain depth / turn count / invalid agent）に到達した際、その理由を永続化し、再起動後に `TurnTracker` が rehydrate することで終了した chain の再実行を防ぐ。詳細は [session-lifecycle.md §1.5](./session-lifecycle.md#15-turnscheduler-による同時実行制御) を参照。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| origin_id | TEXT | PK | chain の identity（UUID） |
| executed_turn_count | INTEGER | NOT NULL DEFAULT 0 | この origin で実行された Turn 数 |
| terminal_reason | TEXT | nullable | chain を停止させた理由（`chain_depth_exceeded` / `turn_count_exceeded` / `agent_not_found` / `llm_failure`） |
| updated_at | TEXT | NOT NULL | 最終更新時刻 |

**設計ポイント**:
- Turn の失敗と origin の終端理由は同一 transaction で記録される
- `origin_id` が `turn_runs` から `turn_origins` を引け、終端済み chain の再実行を防ぐ
- Normal / Secret 両 DB に適用される

---

### recoveries

失敗した実行（Turn / Pulse run）の回復台帳。回復の判断と、その後どうなったかだけを持つ。失敗した結果そのものは元の台帳（`turn_runs` / `pulse_runs`）にある。回復方針と起動手順は [session-lifecycle.md §11](./session-lifecycle.md#11-失敗した実行の回復)。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| recovery_id | TEXT | PK | UUID v4 |
| source_kind | TEXT | NOT NULL, CHECK | 回復する実行の台帳（`turn` / `pulse`） |
| failed_run_id | TEXT | NOT NULL, UNIQUE* | 失敗した `turn_runs.turn_id` または `pulse_runs.id` |
| chain_id | TEXT | NOT NULL | 回復連鎖の起点となった失敗 run の ID。試行回数の上限は連鎖全体に適用する |
| attempt | INTEGER | NOT NULL, CHECK(>= 2) | 回復で起動する実行の試行番号。元の実行が 1 |
| failure_class | TEXT | NOT NULL, CHECK | 回復を予約した失敗の分類（`transient` / `malformed` / `interrupted`） |
| state | TEXT | NOT NULL, CHECK | `pending` / `dispatched` / `superseded` / `abandoned` |
| due_at | TEXT | NOT NULL | 回復を起動してよい時刻（RFC3339） |
| recovery_run_id | TEXT | nullable, UNIQUE* | 起動した回復実行の run ID。`dispatched` のときだけ値を持つ |
| closed_reason | TEXT | nullable | `superseded` / `abandoned` になった理由。その 2 状態のときだけ値を持つ |
| created_at | TEXT | NOT NULL | 作成時刻 |
| updated_at | TEXT | NOT NULL | 更新時刻 |

*UNIQUE 制約は `(source_kind, failed_run_id)` と `(source_kind, recovery_run_id)` の複合。1 つの失敗に回復は 1 件だけ予約され、回復実行から元の回復を逆引きできる。

**状態**:

| 状態 | 意味 |
|---|---|
| `pending` | `due_at` を待っている |
| `dispatched` | 回復実行を起動した。結果は回復実行の台帳にある |
| `superseded` | 会話が先に進んだため不要になった |
| `abandoned` | 対象が消えた・無効化されたため実行できない |

**設計ポイント**:
- 回復は失敗の記録と同一 transaction で予約する。失敗した回復実行は `recovery_run_id` から連鎖を引き継ぎ、`chain_id` と `attempt` を継承する
- 状態と `recovery_run_id` / `closed_reason` の対応は CHECK 制約で保証する
- 部分索引 `idx_recoveries_pending`（`due_at`、`state = 'pending'`）で期限到来の走査を、`idx_recoveries_chain` で連鎖の監査を行う
- `chat_id` や `agent_id` は持たず、元の run から引く
- Normal / Secret 両 DB に適用される

---

### agent_avatars

WebUI で表示する agent アイコン画像。ユーザーがデバイスからアップロードし、クライアント側で 256×256 にリサイズしたものを保存する。サーバー側の画像処理は行わない。`GET /api/agents/{agent_id}/avatar` 経由で配信される（[api.md §2.11](./api.md#211-agent-avatar)）。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| agent_id | TEXT | PK | agent 識別子（小文字正規化済み） |
| content_type | TEXT | NOT NULL | `image/png` / `image/jpeg` / `image/webp` のみ |
| image | BLOB | NOT NULL | 画像バイト列（上限 1 MiB） |
| updated_at | TEXT | NOT NULL | 最終更新時刻。行バージョンを兼ね、ETag と `avatar_url` のキャッシュバスティングに使用 |

**設計ポイント**:
- agent は config YAML 由来のため、config から削除された agent の行は残存する（無害。list API は config 上の agent のみを返す）
- アップロードは upsert、削除は物理 DELETE。再アップロードで row version が更新される

---

### db_meta

スキーマバージョンとインストール識別子の key-value ストア。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| key | TEXT | PK | 設定キー（`schema_version` / `installation_id`） |
| value | TEXT | NOT NULL | 設定値 |

**キー**:

| キー | 説明 |
|------|------|
| `schema_version` | スキーマバージョン番号の文字列表現 |
| `installation_id` | この DB を作成したインストールを表す UUID。初回参照時に生成し、以後は同じ値を返す。値なし provider ヘッダの識別子導出に使い、そのヘッダを設定していない構成では参照も生成もされない |

---

### schema_migrations

マイグレーションの適用履歴。各バージョンの適用日時と注記を保持。

| カラム | 型 | 制約 | 説明 |
|--------|----|------|------|
| version | INTEGER | PK | スキーマバージョン番号 |
| applied_at | TEXT | NOT NULL | 適用日時（RFC3339） |
| note | TEXT | nullable | マイグレーションの説明（例: `"initial schema: chats, messages, sessions, tool_calls"`） |

**設計ポイント**:
- `set_schema_version` で `db_meta` の更新と同時にレコードが INSERT される
- `INSERT OR REPLACE` により再適用時は上書き

---

## 3. 設計上の注意点

### マイグレーション機構

バージョンベースのインクリメンタルマイグレーションを採用。

**仕組み**:
1. `Database::new()` → `run_migrations(conn)` を呼び出し
2. `schema_version(conn)` で `db_meta` テーブルから現在のバージョンを取得（未設定時は `0`）
3. `if version < N` ブロックで未適用のマイグレーションを逐次実行
4. 各マイグレーション適用後に `set_schema_version(conn, N, "note")` でバージョンを更新し `schema_migrations` に履歴を記録
5. `SCHEMA_VERSION` 定数（現行 `28`）に到達したら完了。`debug_assert_eq!` で検証

起動時には、DDL/DMLの前に既存の `schema_version` を読み取る。検出した版が対応する `SCHEMA_VERSION` より新しい場合は、DB種別・検出版・対応版を含む `storage_unsupported_schema_version` で起動を拒否し、既存データや版番号を書き換えない。

**新規マイグレーションの追加手順**:
1. `SCHEMA_VERSION` 定数をインクリメント（例: `5` → `6`）
2. `run_migrations()` に `if version < 6 { ... }` ブロックを追加
3. ブロック内で `conn.execute_batch("ALTER TABLE ...")` 等の DDL を実行
4. 破壊的 DDL や複数ステートメントを伴う場合は transaction 内で実行する
5. `set_schema_version(conn, 6, "description")` または transaction 用 helper を呼び出し

> **Note**: 現行のコードラインでは v1 から v28 までを順に適用する。以下は主要なマイグレーションの履歴。

#### v3: add episode_events table + 4 indexes

Event Extraction の保存先として `episode_events` テーブルを新規追加。CHECK 制約と 4 つの複合インデックスを含む。

**特徴**:
- CHECK 制約で kind（8種）、ripple_strength（1-5）、certainty（3種）を DB レベルで検証
- 4 つの複合インデックスでクエリパターン（agent_id + kind/ripple + time ソート）をカバー
- append-only 設計だが、同一 sleep_run_id の再実行時は冪等に全削除→再挿入

#### v6: add episode_rollups table + 2 indexes

episodic_update の rollup 用 `episode_rollups` テーブルを新規追加。
CHECK 制約（granularity、max_ripple）と 2 つの複合インデックスを含む。

#### v12: durable turn lifecycle + integer seq/revision

Turn 永続化の導入。新規 `turn_runs` テーブル（CHECK 制約付き state、`UNIQUE(chat_id, request_key)`）、`chats`/`messages`/`sessions`/`tool_calls` への拡張カラム追加、legacy backfill を同一 transaction で行う。全面 Event Sourcing は導入せず、既存テーブルを正本として拡張する。

- `messages.seq`: chat ごとに `(timestamp ASC, id ASC)` 安定順で `ROW_NUMBER()` により連番 backfill。部分 UNIQUE index `idx_messages_chat_seq`（`WHERE seq IS NOT NULL`）を追加
- `chats.revision`/`chats.next_message_seq`: messages 件数 / 最大 seq+1 で初期化
- `sessions.snapshot_through_seq`: chat の最大 seq で初期化
- `tool_calls.state`: `tool_output` あり=`succeeded`、なし=`uncertain`（推測せず停止）
- `ALTER TABLE ADD COLUMN` は `pragma_table_info` 存在チェックで導出し、version rollback 再実行でも重複しない
- migration 前 backup を必須化（`new_with_backup` が backup 失敗時に `MigrationBackupFailed` で起動を拒否）

#### v13: turn_runs.request_payload_hash

`turn_runs` へ `request_payload_hash` カラムを追加。受付時に user input 本文の SHA-256 を保存し、同一 `request_key` の再受付で本文が異なる場合に受付を拒否できるようにする。既存行は NULL を許容し、NULL は未計測の legacy データとして再受付を許す。

#### v14: durable scheduled turn columns

`turn_runs` へ `scheduled_request_json` / `origin_id` を追加し、部分索引 `idx_turn_runs_dispatch`（`scheduled_request_json IS NOT NULL`）と `idx_turn_runs_origin`（`origin_id IS NOT NULL`）を追加する。accepted Turn の実行要求を永続化し、再起動後に `TurnDispatcher` が再実行できるようにする。`origin_id` は Agent Send chain の identity を永続化する。Normal / Secret 両 DB に適用する。

#### v15: turn_origins table

`turn_origins` 表を新設し、origin（人間入力の chain）ごとの実行 turn 数・terminal stop reason・更新日時を永続化する。chain が停止条件（LLM failure / chain depth / turn count / invalid agent）に到達した際、その理由を durably 記録し、再起動後に `TurnTracker` が rehydrate することで終了した chain の再実行を防ぐ。Normal / Secret 両 DB に適用する。

#### v16: agent_avatars table

`agent_avatars` 表を新設し、WebUI 表示用の agent アイコン画像（BLOB）を保存する（§2）。

#### v21: pulse_runs.attention_snapshot

`pulse_runs` に `attention_snapshot`（nullable）を追加する。既存の run は `NULL` のまま残る。

#### v22: drop prospective memory from the sleep schema

`sleep_run_steps` / `sleep_step_checkpoints` / `memory_snapshots` を再構築し、`prospective_update` step と `prospective` snapshot を CHECK 制約から外す。既存の prospective 行は削除し、episodic / semantic の行と sleep run は保持する。`sleep_run_steps` は `step_name IN ('event_extraction', 'episodic_update', 'semantic_update')`、`sleep_step_checkpoints` は `event_extraction`（messages）と `semantic_update`（episode_events）の組合せのみ、`memory_snapshots` は `file IN ('episodic', 'semantic')` を許可する。

#### v25: chats.upstream_session_id

`chats` に `upstream_session_id`（nullable）を追加する。生成ヘッダに使う上流セッションIDの上書きを保持する。NULL は会話IDからの導出値を使う。Secret DB にも同じ列を追加する（secret schema 11）。

#### v26: recoveries

失敗した Turn / Pulse run の回復台帳 `recoveries` と、部分索引 `idx_recoveries_pending`・索引 `idx_recoveries_chain` を追加する。Secret DB にも同じテーブルを追加する（secret schema 12）。

#### v27: rollup source_fingerprint と experienced_at インデックス

`episode_rollups` に `source_fingerprint`（nullable）を追加し、`idx_episode_events_agent_exp_jd`（`agent_id`, `julianday(experienced_at)`）を追加する。

#### v28: recall tracking と FTS5 全文検索インデックス

`episode_events` に `recall_count`（`INTEGER NOT NULL DEFAULT 0`）と `last_recalled_at`（`TEXT` nullable）を追加する。あわせて `episode_events_fts` / `episode_rollups_fts` / `messages_fts` の External Content FTS5 仮想テーブルと同期トリガーを作成し、既存行を初期投入する。列追加・索引作成・初期投入・バージョン更新は単一 transaction で実行する。詳細は [§2 全文検索インデックス](#全文検索インデックスfts5) を参照。

Secret DB には同じ `MESSAGES_FTS_DDL` を使って `messages_fts` のみを追加し、`episode_*` テーブル・索引は作成しない（secret schema 13）。

### 外部キー制約が最小限

明示的な FK は `tool_calls.chat_id`、`sleep_run_steps.sleep_run_id`、`memory_snapshots.run_id` の 3 つ。`messages.chat_id` や `sessions.chat_id` には FK がない。整合性はアプリケーション層で担保。

### CASCADE の適用範囲

`ON DELETE CASCADE` は `sleep_run_steps.sleep_run_id` と `memory_snapshots.run_id` の 2 箇所に定義されている（親の `sleep_runs` 削除時に子を連鎖削除）。`messages.chat_id` や `sessions.chat_id`、`tool_calls.chat_id` には CASCADE がないため、チャット削除時に messages / sessions / tool_calls は手動でクリーンアップする必要がある。

---

## 4. secret.db（秘匿会話用データベース）

`ConversationScope::Secret` スコープの会話（YAML 設定で `secret: true` が設定されたチャネル）を `ConversationScope::Normal` 用の `egopulse.db` から物理的に隔離するための別データベース。スコープの概要は [architecture.md §6.1](./architecture.md#61-conversationscopeストレージ境界) を参照。

### 4.1 概要

| 項目 | 値 |
|------|----|
| ファイルパス | `{state_root}/runtime/secret.db` |
| 初期化条件 | `channels.discord.channels.*` または `channels.telegram.telegram_channels.*` に `secret: true` エントリが1件以上ある場合 |
| スキーマバージョン管理 | `SECRET_SCHEMA_VERSION` 定数（現行 `13`）。`egopulse.db` の `SCHEMA_VERSION`（現行 `28`）とは独立 |

### 4.2 テーブル構成

`secret.db` は `egopulse.db` の会話・Turn・Tool 台帳を担うサブセット。通常 DB に存在する `sleep_runs`, `sleep_run_steps`, `sleep_step_checkpoints`, `pulse_runs`, `episode_events`, `episode_rollups`, `memory_snapshots` は含まない。秘匿会話も同一の会話順序・競合制御・Turn lifecycle・Tool 実行台帳を持つため、`chats`/`messages`/`sessions` 拡張カラム、`turn_runs`、`tool_calls` を配置する。Secret スコープの Tool claim・結果保存はすべてこの DB で行われ、通常 DB へは書き込まれない。

| テーブル | schema | 備考 |
|---|---|---|
| `chats` | `egopulse.db.chats` と同 schema | `chat_type` に `secret` 等の特殊値は使わない。DB ファイル自体で隔離を表現 |
| `messages` | `egopulse.db.messages` と同 schema | |
| `messages_fts` | `egopulse.db.messages_fts` と同 schema | External Content FTS5 仮想テーブルと 4 トリガー・条件付き初期投入。`messages` の索引対象条件は通常 DB と同じ |
| `sessions` | `egopulse.db.sessions` と同 schema | `messages_json` に tool call block も包含されるため LLM context 復元に影響なし |
| `tool_calls` | `egopulse.db.tool_calls` と同 schema | Secret スコープの Tool 実行台帳。claim・input hash・状態遷移・結果保存を担い、Secret Tool の入出力が通常 DB へ漏れない |
| `llm_usage_logs` | `egopulse.db.llm_usage_logs` と同 schema | この DB 内のレコードはすべて Secret スコープとして扱われる |
| `turn_runs` | `egopulse.db.turn_runs` と同 schema | Secret スコープの Turn 状態機械 |
| `turn_origins` | `egopulse.db.turn_origins` と同 schema | Secret スコープの origin 実行状態 |
| `recoveries` | `egopulse.db.recoveries` と同 schema | Secret スコープの Turn の回復台帳。`source_kind = 'pulse'` の行は持たない |
| `db_meta` | `egopulse.db.db_meta` と同 schema | `SECRET_SCHEMA_VERSION` を管理 |
| `schema_migrations` | `egopulse.db.schema_migrations` と同 schema | |

**Sleep / Pulse 関連テーブル不在の理由**: Sleep Batch・PULSE は `secret.db` にアクセスしない（[security.md §5.2](./security.md#52-構造的保証)）。秘匿内容が長期記憶へ昇格したり、公開チャネルで発言されたりするのを防ぐ。

### 4.3 マイグレーション

`run_migrations()` とは別に `run_secret_migrations()` を使用。`Database::new_secret()` 経由で起動時に呼ばれる。

`egopulse.db` 側の `SCHEMA_VERSION` と衝突しないよう、別定数・別関数で管理する。`messages_fts` の仮想テーブル・4 トリガー・条件付き初期投入は Main / Secret 共通の `MESSAGES_FTS_DDL` 定数を使う（secret schema 13）。

### 4.4 バックアップ

`secret.db` は `egopulse.db` と同一スケジュールでバックアップされる。

| 項目 | egopulse.db 系 | secret.db 系 |
|---|---|---|
| ファイル名 | `egopulse-YYYYMMDD-HHMMSS.db` | `secret-YYYYMMDD-HHMMSS.db` |
| 世代管理 | `max_generations` を独立に適用 | `max_generations` を独立に適用 |
| 起動時バックアップ | VACUUM INTO | VACUUM INTO |
| 定期バックアップ | interval_days ごと | interval_days ごと |

`secret.db` が存在しない環境ではバックアップも生成されない。

---

## 5. バックアップ・復元

### 5.1 バックアップ方式

EgoPulse は SQLite の `VACUUM INTO` コマンドで一貫性スナップショットを取得する。WAL モード稼働中でも schema lock を一瞬取得するだけであり、夜間実行なら書き込みブロックは無視できる。バックアップファイルはパーミッション `0600`（所有者のみ読み書き可）で作成される。FTS5 の External Content 索引も元テーブルの rowid 対応を保ったまま複製される。

### 5.2 バックアップのタイミング

- **起動時バックアップ**: マイグレーション前に1回だけ実行（既存 DB が存在する場合のみ）。最も危険な瞬間（スキーマ変更前）の保険。
- **定期バックアップ**: デフォルトで 7 日ごと 03:00（タイムゾーンは `Config.timezone`）。設定で間隔と時刻を変更可能。

詳細は [config.md §3.9](./config.md#39-db-バックアップ設定dbbackup) を参照。

### 5.3 保存先と命名規則

- **保存先**: `~/.egopulse/runtime/backups/`（本番 DB と同階層）
- **ファイル名**: `egopulse-YYYYMMDD-HHMMSS.db`（タイムゾーンは `Config.timezone`）
- **世代管理**: 直近 `max_generations` 件（デフォルト 12）を保持。超過分は古い順に削除。

### 5.4 復元手順

バックアップからの復元は手動で行う。稼働中のプロセスが DB を置き換えることは安全でないため、CLI は提供しない。

```bash
# 1. サービス停止
systemctl --user stop egopulse

# 2. バックアップから復元（WAL/SHM は削除して新規生成させる）
cp ~/.egopulse/runtime/backups/egopulse-YYYYMMDD-HHMMSS.db \
   ~/.egopulse/runtime/egopulse.db
rm -f ~/.egopulse/runtime/egopulse.db-wal \
      ~/.egopulse/runtime/egopulse.db-shm

# 3. サービス再開
systemctl --user start egopulse
```

### 5.5 ディスク故障対策

バックアップは本番 DB と同じディスクに保存される。ディスク故障に備えるには、別物理ディスクへ定期的に同期する運用をユーザー責任で行う。

```bash
# 例: rsync で別ディスクへ日次同期
rsync -av --delete ~/.egopulse/runtime/backups/ /mnt/external/egopulse-backups/

# または rclone でクラウドストレージへ
rclone sync ~/.egopulse/runtime/backups/ remote:egopulse-backups/
```

---
