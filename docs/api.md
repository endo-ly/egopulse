# EgoPulse HTTP API

WebUI・外部 voice client・Webhook 送信元が利用する REST API および WebSocket の仕様。

## 目次

1. [認証](#1-認証)
2. [会話・チャット](#2-会話チャット)
   - [2.1 セッション](#21-セッション)
   - [2.2 メッセージ履歴](#22-メッセージ履歴)
   - [2.3 ストリーミングチャット](#23-ストリーミングチャット)
   - [2.4 メッセージ読み上げ](#24-メッセージ読み上げ)
3. [WebSocket](#3-websocket)
4. [エージェント・スキル](#4-エージェントスキル)
   - [4.1 一覧・プロフィール](#41-一覧プロフィール)
   - [4.2 アバター](#42-アバター)
   - [4.3 prompt ファイル](#43-prompt-ファイル)
   - [4.4 長期記憶](#44-長期記憶)
   - [4.5 スキル](#45-スキル)
5. [自律実行（Sleep / Pulse）](#5-自律実行sleep--pulse)
   - [5.1 Sleep Batch](#51-sleep-batch)
   - [5.2 Pulse](#52-pulse)
6. [設定](#6-設定)
   - [6.1 取得](#61-取得)
   - [6.2 更新](#62-更新)
7. [運用・観測](#7-運用観測)
   - [7.1 ヘルスチェック](#71-ヘルスチェック)
   - [7.2 詳細ステータス](#72-詳細ステータス)
   - [7.3 テレメトリー](#73-テレメトリー)
   - [7.4 メトリクス](#74-メトリクス)
8. [外部連携](#8-外部連携)
   - [8.1 Voice turn](#81-voice-turn)
   - [8.2 Webhook](#82-webhook)
9. [エラーレスポンス](#9-エラーレスポンス)
10. [静的アセット](#10-静的アセット)
11. [Web Push 通知](#11-web-push-通知)

---

## 1. 認証

保護されたエンドポイントは Bearer トークン認証が必要。

```text
Authorization: Bearer <token>
```

| 対象 | トークン設定 | 備考 |
|---|---|---|
| Web API（Voice / Webhook を除く全 `/api/*` と `/telemetry`） | `channels.web.auth_token` | `GET /health` は認証不要 |
| Voice API（`POST /api/voice/turn`） | `channels.voice.auth_token` | Web token とは独立し相互に代用不可。`channels.voice.enabled: false` 時は route 非公開（`404`） |
| Webhook API（`POST /api/webhooks/{receiver_id}`） | `webhooks.receivers.<id>.token` | receiver ごとの独立した token。Web / Voice の認証とは別扱い |

---

## 2. 会話・チャット

### 2.1 セッション

#### 一覧

```text
GET /api/sessions
```

並び順は `pinned` 降順 → `last_message_time` 降順 → `chat_id` 降順。

| フィールド | 型 | 説明 |
|---|---|---|
| `session_key` | `string` | 全チャネル共通の `chat:{chat_id}` 形式 |
| `name` | `string \| null` | ユーザー設定の表示名 |
| `chat_id` | `number` | チャット ID |
| `archived` | `boolean` | アーカイブ状態 |
| `pinned` | `boolean` | ピン状態 |
| `channel` | `string` | チャネル種別（`web`, `discord`, `telegram` 等） |
| `agent_id` | `string` | 所有 agent ID |
| `last_message_time` | `string` | 最新メッセージ時刻（なければ作成時刻、RFC 3339） |
| `last_message_preview` | `string \| null` | 最終メッセージの先頭プレビュー |

#### 更新

```text
PATCH /api/sessions/{chat_id}
```

| フィールド | 型 | 説明 |
|---|---|---|
| `name` | `string \| null` | 表示名（trim 後 1〜200 文字、`null` で解除、省略時は不変） |
| `archived` | `boolean` | アーカイブ状態（省略時は不変） |
| `pinned` | `boolean` | ピン状態（省略時は不変） |

1 つ以上のフィールド指定が必須。成功時は `{"ok": true}` を返し、`session_updated` を配信する。存在しない `chat_id` は `404`、空文字・文字数超過・フィールドなしは `400`。

### 2.2 メッセージ履歴

```text
GET /api/history?session_key=main&limit=300&before_seq=6524
```

| クエリ | 必須 | 既定 | 最大 | 説明 |
|---|:---:|---|---|---|
| `session_key` | 任意 | `"main"` | — | セッション識別キー（未永続セッションは空配列を返す） |
| `limit` | 任意 | `300` | `500` | 取得する committed message の行数（最小 `1`） |
| `before_seq` | 任意 | なし | — | この `seq` より古い行を取得（exclusive）。省略時は最新ページ |

`limit` は DB の `messages` 行数であり、ツールプレビュー除外・ツールカード挿入により表示件数とは一致しない。

```json
{
  "ok": true,
  "session_key": "chat:1",
  "messages": [
    {
      "id": "tool:call_1",
      "sender_id": "assistant",
      "sender_kind": "assistant",
      "content": "{\"tool\":\"read\",\"status\":\"success\",\"result\":\"...\",\"input\":{\"path\":\"a.txt\"}}",
      "timestamp": "2026-04-12T14:00:06Z",
      "message_kind": "tool_call",
      "finish_reason": null,
      "pulse": null
    }
  ],
  "next_before_seq": 6225,
  "newest_seq": 6524
}
```

`next_before_seq` は次の古いページ取得にそのまま渡す（先頭到達・空ページ時は `null`）。`seq` は欠番になり得るため、exclusive 比較で扱う。

| フィールド | 値と契約 |
|---|---|
| `sender_kind` | `user` / `assistant` / `system` |
| `message_kind` | 永続行は `message` / `agent_send` / `system_event` / `turn_failure`、台帳から合成するツールカードは `tool_call` |
| `finish_reason` | 出力上限停止時 `"max_output_tokens"`、それ以外 `null` |
| `message_kind: "tool_call"` | `content` に `{tool, status, result, input, attachments}` の JSON |
| `attachments` | `send_attachment` / `speak` の配信物 `{id, filename, content_type, size_bytes}` |
| `pulse` | Pulse Activation の `{run_id, role, intention_id}`（`role`: `input` / `step` / `output`。Activation 外は `null`） |

`tool_calls.state` からツールカードの `status` への対応は `succeeded` → `success`、`failed` → `error`（サニタイズ済みメッセージ）、`uncertain` → `error`（結果未記録）、`pending` / `running` → `pending`。

エントリは `messages` を `timestamp` 昇順に並べ、各メッセージの直後に紐づくツール呼び出しを `timestamp` 昇順で挿入する。`message_kind = tool_result_preview` の表示用プレビュー行は API から除外し、ツールカードは `tool_calls` 台帳から合成する。assistant の Tool Call 発行行は発言本文だけを保持し、呼び出しはカードとして返す。除外判定は本文の接頭辞ではなく `message_kind` と台帳構造で行う。

### 2.3 ストリーミングチャット

#### 送信

```text
POST /api/send_stream
```

- リクエスト: `session_key`、`message`、`messageId`（`web:<uuid>` 形式）。未永続の新規 Web セッションでは `agent_id` も必須。既存の `chat:{id}` は保存済み `chats.agent_id` を使う。
- レスポンス: `ok: true`、`run_id`（Turn UUID）、`session_key`（永続化後に `chat:{id}` へ切り替わる場合あり）。

| ケース | 動作 |
|---|---|
| 同一 session の入力 | FIFO で直列化。Tool 実行中の入力は既存 Turn の follow-up としてステージング |
| 同一 `messageId` + 同一本文の再送 | 同じ `run_id` を返す（重複生成しない）。完了済み Turn なら保存済み結果を replay |
| `messageId` を別本文で再利用 | `409 Conflict` |
| `message` が 512 KiB を超過 | `413 Payload Too Large` |
| `secret: true` の Discord / Telegram 会話への送信 | `403 Forbidden` |
| slash command | 通常入力と排他で実行。未完了 Turn がある場合は `429` |

#### SSE イベント受信

```text
GET /api/stream?run_id=<uuid>&last_event_id=0
```

`Content-Type: text/event-stream`。`run_id` は必須、`last_event_id` は再接続時に指定する（保持上限 512 イベント・5 分 TTL）。

| イベント | 説明 |
|---|---|
| `replay_meta` | 再接続時の truncated / complete 情報 |
| `status` | 実行状態（`started` / `completed` / `error`） |
| `iteration` | エージェントループのイテレーション番号 |
| `tool_start` | ツール開始（名前と入力パラメータ） |
| `tool_result` | ツール完了（出力・成否・添付メタデータ） |
| `delta` | ストリーミングテキスト差分（安定 `messageId` 付き） |
| `user_input` | staged follow-up の確定（元の `messageId` 付き） |
| `assistant_discarded` | retry で置換された応答の破棄（`messageId` 付き） |
| `done` | 最終応答（安定 `messageId` 付き。出力上限停止時は `finishReason: "max_output_tokens"`） |
| `error` | エラー発生 |

```text
event: delta
data: {"messageId": "turn:<turn-id>:assistant:1", "delta": "今日の東京の天気は"}

event: done
data: {"response": "今日の東京の天気は晴れです。", "messageId": "turn:<turn-id>:assistant:1", "finishReason": "max_output_tokens"}
```

#### 添付ファイル配信

```text
GET /api/attachments/{id}
Authorization: Bearer <channels.web.auth_token>
```

| 項目 | 契約 |
|---|---|
| `id` | `{uuid}.{ext}`。許可拡張子: `mp3` / `wav` / `ogg` / `oga` / `opus` / `m4a` / `aac` / `flac` / `webm` / `bin` |
| 成功応答 | `200`（ファイル全体。Range 非対応） |
| 音声 | `Content-Type: audio/*`、`Content-Disposition: inline` |
| その他 | `Content-Type: application/octet-stream`、`Content-Disposition: attachment` |
| キャッシュ | `Cache-Control: private, no-store` |
| 不正・不存在 | `404`（`attachment_not_found`）。`state_root/runtime/attachments/` 外は読み取り不可 |

### 2.4 メッセージ読み上げ

保存済みの assistant メッセージを、発言した Agent の声で読み上げる。クライアントは計画を作成し、チャンクを順に取得して再生する。

#### 計画の作成

```text
POST /api/sessions/{chat_id}/messages/{message_id}/speech
```

```json
{
  "ok": true,
  "plan_id": "sp_550e8400-e29b-41d4-a716-446655440000",
  "agent_id": "lyre",
  "chunks": [
    { "index": 0, "asset_key": "a3f1...", "ready": true, "url": "/api/speech/plans/sp_550e8400-.../chunks/0" },
    { "index": 1, "asset_key": "9b2c...", "ready": false, "url": "/api/speech/plans/sp_550e8400-.../chunks/1" }
  ]
}
```

`ready` は合成済みかを示す。計画の有効期間は 15 分で、多数の計画を作ると古いものから早く失効する。

#### チャンクの取得

```text
GET /api/speech/plans/{plan_id}/chunks/{index}
```

音声全体を `Content-Type: audio/*` で返す。未合成のチャンクは取得時に合成する。接続を切ると合成を中止する。

| ステータス | コード | 条件 |
|---|---|---|
| `404` | `message_not_found` | 指定セッションにメッセージがない |
| `400` | `message_not_speakable` | assistant の発言でない、または失敗記録 |
| `404` | `voice_not_configured` | Agent に使える声がない |
| `422` | `no_speakable_text` | 読み上げる本文がない |
| `404` | `voice_file_not_found` | 声ファイルがない |
| `404` | `speech_plan_not_found` | 計画がない・失効した、または計画作成後に声やプロバイダー定義が変わった |
| `404` | `speech_chunk_out_of_range` | `index` が計画の範囲外 |
| `413` | `speech_payload_too_large` | 計画のテキストまたは合成した音声が上限超過 |
| `502` | `speech_provider_failed` / `speech_invalid_worker_response` | エンジンの失敗、または不正な応答 |
| `503` | `speech_cancelled` | Runtime の停止などで合成が中止された |
| `504` | `speech_timeout` | `timeout_secs` 超過 |
| `500` | `speech_storage_failed` / `speech_io_failed` | 内部 I/O の失敗 |

エラー本文はコード（`{"ok": false, "error": "<code>"}`）だけを返し、詳細はログに記録する。

---

## 3. WebSocket

`WS /ws`。最大接続数 `64`、最大メッセージサイズ `64KB`、Origin 検証あり。JSON-RPC 風の双方向メッセージングを行う。

### ハンドシェイクと認証

接続時にサーバーが `connect.challenge` を送り、クライアントは `connect` で認証する。`agentId` は未永続の新規 Web セッションで必須、既存の `chat:{id}` では保存済み agent が優先される。

```json
{ "type": "event", "event": "connect.challenge", "payload": { "protocol": 2, "connId": "uuid" } }
```

```json
{
  "type": "req",
  "id": "1",
  "method": "connect",
  "params": { "minProtocol": 2, "maxProtocol": 2, "auth_token": "<web_auth_token>" }
}
```

成功時は `protocol`、`server`（`version`, `connId`）、`features`（利用可能 `methods`: `connect`, `chat.send`, `run.subscribe` / `events`: `connect.challenge`, `chat`, `session_updated`, `tool_start`, `tool_result`, `user_input`, `assistant_discarded`）を返す。

| 接続の制約 | 値 |
|---|---|
| 認証期限 | 接続開始から 10 秒以内に `connect` を完了しなければ切断する |
| フレーム上限 | 1 フレーム 2 MiB。超過時は切断する |
| 送信待ち上限 | 1 フレームの送信が 30 秒以内に完了しなければ切断する |

### `chat.send`

```json
{
  "type": "req",
  "id": "2",
  "method": "chat.send",
  "params": {
    "sessionKey": "main",
    "agentId": "default",
    "message": "こんにちは",
    "messageId": "web:550e8400-e29b-41d4-a716-446655440000"
  }
}
```

成功応答: `{"type":"res","id":"2","ok":true,"payload":{"runId":"uuid","sessionKey":"main","status":"accepted"}}`

- **`messageId` と `req.id`**: `messageId`（`web:<uuid>`）は冪等キーとして永続化後のメッセージ ID と一致する。ACK 不明時の再送では未変更の同一 draft に限り「同じ `messageId` × 新しい `req.id`」を使う。別本文での再利用は `409 Conflict`。
- **直列化と follow-up**: 同一 `sessionKey` は FIFO で処理する。Tool 実行中の入力は永続ステージングされ、親 Turn の `runId` で `queued` ACK を返した後、Tool 結果後に `user_input` event（`messageId`, `senderId`, `text`, `timestamp`）を同じ stream へ送る。
- **複数 Turn interaction**: 途中の `done` / `error` は `terminal: false`、最後の Turn だけが `terminal: true`。
- **slash command**: 未完了 Turn があるセッションでは `busy` を返す。別セッションでは実行できる。
- **本文上限**: `message` が 512 KiB を超える場合は、元の `req.id` を付けて `message_too_large` を返す。接続は維持する。

### イベント受信

すべての実行イベントは `runId` と `sessionKey`（canonical な `chat:{id}`）を持つ。

| イベント | 契約 |
|---|---|
| `chat`（`state: "delta"`） | テキスト差分。安定 ID `turn:{turnId}:assistant:{iteration}` を持ち、同 ID へ追記する |
| `chat`（`state: "done"`） | 1 Turn の確定応答（出力上限停止時は `message.finish_reason: "max_output_tokens"`）。`terminal: true` で interaction 完了。永続 final のない通知は `turn:{turnId}:notice` |
| `chat`（`state: "error"`） | エラー（`errorMessage`）。`terminal: false` なら stream を閉じない。partial 出力はそのまま残る |
| `user_input` | staged follow-up の確定通知（元の `messageId` のまま upsert） |
| `tool_start` | ツール開始（`callId`, `name`, `input`） |
| `tool_result` | ツール完了（`callId`, `name`, `isError`, `preview`［最大 200 文字］, `durationMs`, `attachments`） |
| `assistant_discarded` | retry で破棄された応答（`messageId`）。該当 ID の表示を削除する |
| `session_updated` | 永続化完了通知（`chatId`, `sessionKey`）。取りこぼし時は `resync: true` のみを送り、クライアントは一覧・履歴キャッシュを破棄して再取得する |

`chat` イベントの `seq` は run 内で単調増加する（欠番あり得る）。クライアントは受信した最大 `seq` を再購読時の `lastSeq` に使う。

### `run.subscribe`（再購読）

```json
{ "type": "req", "id": "3", "method": "run.subscribe", "params": { "runId": "uuid", "lastSeq": 12 } }
```

成功応答は `{ "runId", "replayed", "replayTruncated", "done" }`。バッファは最大 512 イベント・完了後 5 分 TTL。

- 同一接続で既に配信中の run は二重転送を避けるため `replayed: 0`。
- `replayTruncated: true`（バッファ退避による欠落あり）のときは、該当 run の live 表示を破棄して履歴から再構築しつつ live 購読を継続する。
- 配信の遅延で実行イベントを取りこぼした場合、サーバーは接続を閉じる。クライアントは再接続後に `lastSeq` から再購読する。
- 期限切れや再起動で run が見つからない場合は `run_not_found` を返す。クライアントは `GET /api/history` から再構築する。

---

## 4. エージェント・スキル

`/api/agents/{agent_id}/*` は未知 agent に `404`（`agent_not_found`）を返し、パスはすべて state root（`~/.egopulse/`）からの相対パスで返す。

### 4.1 一覧・プロフィール

```text
GET /api/agents
GET /api/agents/{agent_id}/profile
```

- **一覧**: `{ "ok": true, "agents": [{ "id", "label", "is_default", "avatar_url", "voice_enabled" }] }`。`avatar_url` は未設定時 `null`、設定済みは `?v=` 付き URL。`voice_enabled` は声とプロバイダーが解決できるかを示す。
- **プロフィール**: 実効 LLM 設定・bot 紐づけ・system prompt ソースを返す。

| フィールド | 説明 |
|---|---|
| `profile.id` / `label` / `is_default` / `reasoning_effort` | 基本設定 |
| `profile.llm[]` | 実効 provider / model（先頭は profile なし `channel: null`、続いて profile を持つチャネルごと）と解決元（`profile` / `agent` / `global_default` / `provider_default`） |
| `profile.bindings` | `discord_bot` / `telegram_bot`（未設定は `null`） |
| `profile.mcp_servers` | 公開 MCP server（`all: true` は全 server、`servers` に制限値） |
| `profile.prompt_sources` | `soul`（`scope` / `path` / `chars`）、`rules[]`（注入順）、`secret`（`path` / `exists` のみ。本文・文字数は含めない）、`memory`（2 ファイル文字数）、`skills`（利用可能数） |

### 4.2 アバター

agent アイコン画像の保存・配信・削除。クライアントが 256×256 にリサイズして送信する（サーバー側の画像処理はない）。

| 操作 | エンドポイント | 契約 |
|---|---|---|
| アップロード | `PUT /api/agents/{agent_id}/avatar` | `image/png` / `image/jpeg` / `image/webp`、上限 1 MiB（超過 `413`、未対応形式 `415`、空 body `400`、未知 agent `404`）。`avatar_url`（`?v=<updated_at>`）を返す。上書き可 |
| 取得 | `GET /api/agents/{agent_id}/avatar` | `Content-Type` / `ETag` / `Cache-Control: private, max-age=3600` 付き。未設定・未知 agent は `404` |
| 削除 | `DELETE /api/agents/{agent_id}/avatar` | `{"ok": true}`（未設定でも成功する冪等操作） |

### 4.3 prompt ファイル

```text
GET /api/agents/{agent_id}/files/{kind}
PUT /api/agents/{agent_id}/files/{kind}
```

`kind` は `soul` / `rules` / `secret`。

| kind | `layers` の順 | `applied` の規則 |
|---|---|---|
| `soul` | `agent` → `global` | 内容のある最初の層のみ（フォールバック） |
| `rules` | `global` → `agent` | 内容のある層すべて（累積） |
| `secret` | `agent` のみ | 内容があれば `true`（Secret スコープの turn でのみ注入） |

- GET は各層に `{scope, path, content, applied, exists, hash}` を返す。`content` は trim 済み本文（欠損・空は `null`）、`hash` は trim 済み本文の SHA-256（欠損・空は空文字のハッシュ）。
- PUT 本文は `{scope, content, expected_hash}`。trim して保存し、非空時は末尾に改行を付ける。`expected_hash` が一致しないと `409` で変更しない。成功時は GET と同じ `layers` を返す。
- 空の `content` は空ファイルとして保存する（`content: null` / `exists: true` / `applied: false`）。シンボリックリンク経由や読み取り不能ファイルは上書きしない。

| ステータス | コード | 条件 |
|---|---|---|
| `400` | `invalid_prompt_file_kind` | 未知の `kind` |
| `400` | `invalid_prompt_file_scope` | 未知の `scope` または該当 kind にない層 |
| `400` | `invalid_expected_hash` | `expected_hash` が空 |
| `400` | `prompt_file_not_writable` | 保存先または親ディレクトリがシンボリックリンク |
| `404` | `agent_not_found` | 未知の agent |
| `409` | `prompt_file_conflict` | `expected_hash` 不一致 |
| `413` | `prompt_file_too_large` | 256 KiB 超 |
| `500` | `internal_error` | I/O エラー |

### 4.4 長期記憶

```text
GET /api/agents/{agent_id}/memory
GET /api/agents/{agent_id}/memory/history?limit=20
```

- **現在値**: 公開済み長期記憶 `memory.episodic` / `memory.semantic`（未作成・空は空文字）を返す。不正な `agent_id` は `400`。
- **変更履歴**: `limit` は既定 `20`、最大 `100`。`episodic` / `semantic` をまたぎ、公開済み Sleep run（`success` / `partial_failure`）で内容が変化した snapshot を新しい順に `{run_id, file, created_at, content_before, content_after}` で返す。

### 4.5 スキル

```text
GET /api/skills
GET /api/skills/{name}
GET /api/skills/{name}/files/{path}
```

- **一覧**: `skills[]`（`name`, `description`, `source`: `builtin` / `workspace`）。
- **単体**: 一覧項目に加え `path`（相対）、`platforms` / `deps` / `required_env`、`instructions`（frontmatter 除く本文）、`files[]`（同梱ファイル、隠しファイル・ビルド成果物・シンボリックリンク除外、最大 200 件）。未知は `404`（`skill_not_found`）。
- **同梱ファイル**: `{ "ok": true, "content": "..." }`。一覧と同じ除外規則を適用する。エラーは `404`（`skill_file_not_found`）、256 KiB 超 `413`（`skill_file_too_large`）、非 UTF-8 `415`（`skill_file_not_text`）。

---

## 5. 自律実行（Sleep / Pulse）

Run 一覧（`GET /api/sleep/runs` / `GET /api/pulse/runs`）は共通のカーソルページングを使う。

| クエリ | 必須 | 既定 | 契約 |
|---|:---:|---|---|
| `agent_id` | 必須 | — | エージェント ID |
| `status` | 任意 | すべて | カンマ区切り。未知値は `400`（`invalid_status`） |
| `before` | 任意 | — | 前ページ末尾の `{started_at}\|{id}`。同時刻の run を取りこぼさずに遡れる。パース不可は `400`（`invalid_before`） |
| `limit` | 任意 | `20` | 最大 `200` |

`runs` は `started_at` 降順・`id` 降順、`has_more` は古いページの有無を示す。

### 5.1 Sleep Batch

#### Run 一覧・詳細

```text
GET /api/sleep/runs?agent_id={agent_id}&status={status}&before={before}&limit={limit}
GET /api/sleep/runs/{run_id}
```

| フィールド | 説明 |
|---|---|
| `status` | `running` / `success` / `partial_failure` / `failed` / `skipped` |
| `trigger` | `manual` / `scheduled` / `backfill` |
| `error_message` | `failed` はエラー、`skipped` は理由 |
| `session_count` | 対象セッション数 |
| `changed_memory` | 変化のあった記憶（`episodic` → `semantic` 順）。`success` / `partial_failure` のみ |

詳細は `run`（一覧と同項目）、`snapshots`（確定済みは `episodic` / `semantic` の 2 件フルセット）、`steps`（パイプライン順。`step`: `event_extraction` / `episodic_update` / `semantic_update`、`status`: `pending` / `running` / `success` / `failed` / `skipped`、時刻・トークン・`error_message`）を返す。`skipped` run はステップとスナップショットを持たない。

#### 次回の Sleep 判定

```text
GET /api/agents/{agent_id}/sleep/next
```

未知 agent は `404`。`outlook` に `scheduler_enabled`、`targeted`、`next_check_at`（RFC 3339、無効・対象外は `null`）、`pending_messages`、`threshold`（超過で実行、以下でスキップ）を返す。

### 5.2 Pulse

#### 定義と次回発火

```text
GET /api/agents/{agent_id}/pulse
```

未知 agent は `404`。`pulse` に `enabled`（パース不能時 `null`）、`error`（パースエラー）、`timezone`、`default_delivery`、`intentions[]`（`id`, `enabled`, `attention`, `schedule`, `delivery`, `target`, `next`, `recent_runs`［直近 10 件］）を返す。`target` が解決できない場合 `null`（発火時 `skipped`）。

| `next.state` | 意味 |
|---|---|
| `scheduled` | `at` に発火する |
| `due_now` | 時刻経過済み、次のスキャンで発火する |
| `attempted_this_period` | 今期間は実行済み（`interval` は翌日の再試行予定があれば `scheduled`） |
| `attempted_once` | `once` が実行済み（自動リトライなし） |
| `no_upcoming` | 今後の発火がない |

#### Run 一覧・詳細

```text
GET /api/pulse/runs?agent_id={agent_id}&status={status}&before={before}&limit={limit}
GET /api/pulse/runs/{run_id}
```

`status` は `running` / `success` / `failed` / `skipped`。各 run は `id`, `agent_id`, `intention_id`, `status`, `started_at`, `finished_at`, `output_kind`（`notify` / `silent`）, `output_text`, `error_message` を含む。詳細はさらに `attention_snapshot` と `delivery`（`{channel, external_chat_id, session_key}`）を返す（未知 run は `404`）。

---

## 6. 設定

### 6.1 取得

#### 実効スナップショット

```text
GET /api/config
```

環境変数オーバーライド適用後の実効値スナップショットを返す。

| フィールド | 型 | 説明 |
|---|---|---|
| `revision` | `number` | 設定世代。更新が成功するたびに増加 |
| `fingerprint` | `string` | 設定 YAML と `.env` を連結した SHA-256。更新時の楽観的同時実行制御に使用 |
| `config_path` | `string` | 設定ファイルパス |
| `env_overrides` | `object` | 環境変数で上書き中のフィールドパス → 変数名 |
| `general` | `object` | 既定 agent / provider / model、timezone、履歴・compaction、`log_level`、`state_root`、`defaults` |
| `agents` | `array` | `id`, `label`, `is_default`, `provider`, `model`, `reasoning_effort`, `discord_bot`, `telegram_bot`, `effective`, `profiles`, `voice`, `available_voice_files` |
| `providers` | `array` | `id`, `label`, `base_url`, `default_model`, `models`, `api_key`（秘密の状態）, `api_key_optional`, `header_names`, `used_by` |
| `speech` | `object` | `tts`: `enabled`, `default_provider`, `max_concurrency`, `max_chunk_chars`, `cache_max_bytes`, `providers`（ID 昇順）, `defaults`, `audio_formats` |
| `channels` | `object` | `web` / `discord` / `telegram` / `voice`（Bot と許可チャネルの各設定。token は秘密の状態） |
| `sleep` | `object` | `sleep_batch` の各値と `effective`（解決後の provider / model） |
| `pulse` | `object` | `tick_interval`, `default_tick_interval`（Duration 文字列） |
| `webhooks` | `array` | `id`, `token`（秘密の状態）, `channel`, `thread`, `agent` |
| `backup` / `web_fetch` | `object` | 各設定値 |

- `speech.tts.enabled` は `speech.tts` の有無。無効時は `default_provider: null`、数値は既定値、`providers: []` を返す。`defaults` と `audio_formats` は有無によらず同じ値を返す。
- `speech.tts.providers[]` は `id`, `kind`, `timeout_secs`, `options`, `used_by` に加え、`command`（`command` / `worker`）、`idle_timeout_secs`（`worker`）、`base_url`, `model`, `response_format`, `api_key`（秘密の状態。`openai_speech`）を持つ。`used_by` は `voice.provider` で明示参照している Agent。
- `speech.tts.defaults` はプロバイダー定義で省略した項目に適用する既定値: `timeout_secs`, `idle_timeout_secs`, `response_format`。
- `speech.tts.audio_formats` は `response_format` に指定できる音声形式の拡張子一覧（`string[]`）。先頭は `defaults.response_format`。
- `agents[].voice` は `null` または `{file, preset, provider, effective_provider, file_exists}`（`file_exists` は `file` 指定時のみ boolean）。`available_voice_files` は声ディレクトリのファイル名（隠しファイルを除き昇順）。

秘密の状態は `{ "kind": "env" | "exec" | "literal" | null, "ref": string | null, "origin": "process" | "dotenv" | null, "configured": boolean }`。`ref` は `env` の変数名、`origin` は取得元（プロセス環境変数 / `.env`）を示す。秘密値・`exec` のコマンド・provider の追加ヘッダ値は返さない。

#### MCP 定義

```text
GET /api/config/mcp
```

| フィールド | 説明 |
|---|---|
| `files` | 探索順の定義ファイル / ディレクトリ（後のものが同名サーバーを上書き） |
| `servers` | `name`, `transport`, `command`（プログラム名のみ）, `endpoint`（`scheme://host[:port]` のみ）, `env_keys`, `header_keys`, `request_timeout_secs` |
| `error` | 定義を読めなかった理由 |

args、env / header の値、endpoint のパス・query・認証情報は返さない。接続状態は `GET /api/status` の `mcp` を参照する。

#### YAML

```text
GET /api/config/yaml
```

`{ "path", "revision", "fingerprint", "content" }` を返す。`content` は正規化して再シリアライズした YAML で、`api_key` / `auth_token` / `token` のリテラル値、SecretRef の `command`、provider `headers` の文字列値を `********` に置換する。値を持たないヘッダ（会話単位で自動付与）は `null`、`env` SecretRef の `id` はそのまま残す。

### 6.2 更新

| API | 本文のフィールド |
|---|---|
| `PATCH /api/config/general` | `default_agent`, `default_provider`, `default_model`, `timezone`, `max_history_messages`, `compaction_enabled`, `compaction_reserve_tokens`, `compaction_keep_recent_tokens`, `compaction_model_overrides` |
| `PATCH /api/config/agents/{agent_id}` | `label`, `provider`, `model`, `reasoning_effort`, `discord_bot`, `telegram_bot`, `voice`（`{file?, preset?, provider?}` で全体を置換、`null` で解除。空文字は未指定） |
| `PATCH /api/config/providers/{provider_id}` | `label`, `base_url`, `default_model`, `models`（モデル ID 配列。既存メタデータ維持）, `api_key`（`{"action": "replace", "value": "..."}` または `{"action": "remove"}`） |
| `PATCH /api/config/sleep` | `enabled`, `schedule`, `agents`（`null` は全 agent）, `provider`, `model`, `reasoning_effort`, `retry_max_attempts`（初回含む、1 以上）, `retry_interval_minutes` |
| `PATCH /api/config/pulse` | `tick_interval`（Duration 文字列） |
| `PATCH /api/config/speech/tts` | `enabled`, `default_provider`, `max_concurrency`, `max_chunk_chars`, `cache_max_bytes`, `providers` |

- 本文には必須の `expected_fingerprint` と変更するフィールドだけを含める（省略フィールドは不変、`null` 許容フィールドは `null` で未設定に戻す）。
- provider 更新では `default_model` をモデル一覧に必ず含める（なければ追加する）。
- API key の更新値は `.env` に保存し、YAML には SecretRef 参照名を記録する。新規参照名は `{PROVIDER_ID}_API_KEY`、プロセス環境変数で上書き済みなら `EGOPULSE_{PROVIDER_ID}_API_KEY` を使う。複数秘密が同じ参照を共有している場合、Replace はその provider 専用の参照名へ切り替える。
- プロセス環境変数から解決されている API key の Replace / Remove は `400 api_key_managed_by_process_env`。保存先候補の両方がプロセス環境変数または他秘密と競合する場合は `400 api_key_env_override_conflict`。
- Remove は `.env` の該当キーも削除する（同じ変数を参照する他 SecretRef が残る場合は保持）。必須 provider での Remove は `400 invalid_config`（`missing_provider_api_key`）。
- 同一 env 変数に異なる値を持つ SecretRef が残る保存は `400 invalid_config`（`config_secret_conflict`）で拒否する（値はエラーメッセージに含めない）。

`speech/tts` の固有の規則:

- `enabled: true` は未設定の `speech.tts` を既定値で作成する。`enabled: false` はプロバイダー定義を含めて `speech.tts` を削除する。`speech.tts` がない状態で `enabled: true` なしに他の項目を送ると `400 speech_tts_disabled`。
- `providers` は送った ID だけを変更する。`null` は削除、オブジェクトは定義全体の追加または置換。省略した項目は既定値になる。
- `openai_speech` の `api_key` は provider 更新と同じ `{"action": "replace" | "remove"}` 形式で、省略すると現在のキーを維持する。新規参照名は `TTS_{PROVIDER_ID}_API_KEY`（名前の衝突時の扱いは provider の API key と同じ）。
- 空または重複する ID は `400 invalid_provider_id`。
- いずれかの Agent が `voice.provider` で参照しているプロバイダーの削除（`enabled: false` を含む）は `400 provider_in_use`。`default_provider` が指すプロバイダーを、`default_provider` を変えずに削除すると `400 invalid_config`。

| ステータス | 内容 |
|---|---|
| `200` | `GET /api/config` と同一形式 |
| `400` | `invalid_config` / `config_reload_forbidden` / `invalid_tick_interval` / `empty_api_key` / `api_key_managed_by_process_env` / `api_key_env_override_conflict` / `speech_tts_disabled` / `provider_in_use` / `invalid_provider_id` |
| `404` | `agent_not_found` / `provider_not_found` |
| `409` | `config_conflict`（`expected_fingerprint` 不一致。最新を GET して再送する） |

---

## 7. 運用・観測

### 7.1 ヘルスチェック

認証不要の最小 liveness probe。内部診断情報は返さない。

```text
GET /health
```

正常時は `200 OK`（`{"ok": true}`）、DB 不良・shutdown 中・critical task failure・稼働中チャネルなしの場合は `503 Service Unavailable`（`{"ok": false}`）を返す。

### 7.2 詳細ステータス

```text
GET /api/status
Authorization: Bearer <channels.web.auth_token>
```

```json
{
  "ok": true,
  "version": "0.1.0",
  "uptime_secs": 86400,
  "pid": 12345,
  "db": { "ok": true },
  "accepting_inputs": true,
  "shutdown_started": false,
  "critical_task_failure": null,
  "owned_task_count": 4,
  "channels": {
    "web": { "state": "running", "last_error": null, "last_activity": "2026-05-23T10:00:00Z" },
    "discord": { "state": "starting", "last_error": null, "last_activity": null },
    "telegram": { "state": "failed", "last_error": "bot token rejected", "last_activity": null }
  },
  "mcp": {
    "connected": [
      { "name": "filesystem", "transport": "stdio", "tools": ["read_file"] }
    ],
    "failed": []
  },
  "active_turns": 2,
  "recent_errors_count": 3,
  "instance_lock": { "held": true },
  "bash_sandbox": { "enabled": true }
}
```

`instance_lock` は保有状態だけを返し、ロックファイルの絶対パスは含めない。`bash_sandbox` は無効な場合に `reason` を含む。

### 7.3 テレメトリー

JSON 形式でメトリクス・直近ターン履歴・サニタイズ済みエラー概要を返す。raw payload・prompt・token は含めない。

```text
GET /telemetry
Authorization: Bearer <channels.web.auth_token>
```

| フィールド | 型 | 説明 |
|---|---|---|
| `metrics` | `object` | メトリクス名 → `[{labels, value}]` |
| `recent_turns` | `array` | 直近 100 件（新しい順）。要素: `trace_id`, `agent_id`, `channel`, `started_at`, `duration_secs`, `ok` |
| `recent_errors` | `array` | 直近 100 件。要素: `at`, `trace_id`, `error_kind`, `agent_id`, `channel`, `summary` |

`metrics` に含まれる主要メトリクス:

| メトリクス | 型 | 説明 |
|---|---|---|
| `egopulse_turns_total` | counter | 処理済みターン総数（ラベル: `agent`, `channel`） |
| `egopulse_turn_errors_total` | counter | ターンエラー総数（ラベル: `kind`, `agent`） |
| `egopulse_llm_tokens_total` | counter | LLM トークン消費量（ラベル: `direction`, `provider`） |
| `egopulse_tool_calls_total` | counter | ツール呼び出し総数（ラベル: `tool`, `status`） |
| `egopulse_active_turns` | gauge | 実行中のターン数 |

### 7.4 メトリクス

```text
GET /api/metrics?range={24h|7d|30d}&agent={agent_id}
```

通常スコープのみを集計する。未知 `range` は `400 invalid_range`、未知 `agent` は `404 agent_not_found`。

| パラメータ | 契約 |
|---|---|
| `range` | 任意、既定 `7d`。`24h` は UTC の時単位（DST フォールバックでも別バケット）、`7d` / `30d` は `Config.timezone` のローカル日単位。表示ラベルは `Config.timezone` |
| `agent` | 任意。`usage` と `reliability` を対象 agent に絞る（`agents` は常に全 agent） |

| フィールド | 説明 |
|---|---|
| `range` | `key`, `start`（UTC）, `end`, `bucket`（`hour` / `day`）, `timezone` |
| `usage.totals` | `tokens`, `input_tokens`, `output_tokens`, `cached_input_tokens`, `cache_reported_input_tokens`（cache hit 率の分母）, `llm_calls`。`input_tokens` / `tokens` は Sleep を含むが `llm_calls` は含まない |
| `usage.previous_tokens` | 直前の同長期間の合計トークン |
| `usage.series` | バケットごとの `start`, `by_agent`, `by_kind` |
| `usage.by_kind` | `kind`（`agent_loop` / `pulse` / `sleep` / `compaction`）, `tokens`, `llm_calls`（Sleep は run 数） |
| `usage.by_model` | `provider`, `model`, `llm_calls`, `input_tokens`, `output_tokens`, `cached_input_tokens`, `cache_reported_input_tokens`（Sleep を除く） |
| `usage.pulse_intentions` / `pulse_unattributed` | 同 agent の `[started_at, finished_at]` に入る run へ帰属させた利用量と未帰属分 |
| `reliability.turns` | `total`, `previous_total`, `completed`, `failed`, `cancelled`, `uncertain`, `running`, `duration_p50_ms`, `duration_p95_ms` |
| `reliability.turn_failure_kinds` / `tool_failure_kinds` | `kind`, `count` |
| `reliability.tools` | `tool`, `calls`, `failed`（終端した呼び出しのみ） |
| `reliability.runs` | `pulse`（`total`, `failed`）, `sleep`（`total`, `failed`, `partial_failure`。`skipped` を除く） |
| `reliability.recent_failures` | 新しい順に最大 20 件（`at`, `source`, `agent_id`, `kind`, `summary`, `session_key`, `run_id`） |
| `agents` | 全 agent の `agent_id`, `label`, `turns`, `failed_turns`, `tokens`, `last_active_at`, `pulse_runs`, `pulse_failed`, `last_sleep_status` |

---

## 8. 外部連携

### 8.1 Voice turn

STT 済みテキストを同期的に処理し、応答テキストを返す。エラーコードは [§9](#9-エラーレスポンス)。

```text
POST /api/voice/turn
Authorization: Bearer <channels.voice.auth_token>
Content-Type: application/json
```

| フィールド | 必須 | 既定 | 契約 |
|---|:---:|---|---|
| `text` | 必須 | — | trim 後の空文字は拒否 |
| `surface` | 任意 | `channels.voice.default_surface` | 空文字と `:` を拒否 |
| `session_key` | 任意 | `channels.voice.default_session` | 空文字と `:` を拒否 |
| `user_id` | 任意 | `voice-user` | `surface_user` に使用 |
| `source` | 任意 | `unknown` | 発生源（session 識別・認可には使わない） |
| `agent_id` | 任意 | `default_agent` | 処理する agent |

```json
{
  "ok": true,
  "response": "はい、聞こえています。",
  "session_key": "main",
  "surface": "stackchan",
  "surface_thread": "stackchan:main",
  "agent_id": "default",
  "trace_id": "550e8400-e29b-41d4-a716-446655440000"
}
```

履歴は `channel=voice`、`surface_thread={surface}:{session_key}` として保存する。LLM の user message 本文には `text` のみを渡す。

### 8.2 Webhook

外部イベントを受け取り、target channel 上のエージェントターンを enqueue する。応答は target channel の通常配送経路で送られる。

```text
POST /api/webhooks/{receiver_id}
Authorization: Bearer <webhooks.receivers.<id>.token>
Content-Type: application/json
```

- 成功時は永続化完了後に `202 Accepted` を返す。永続化後のスケジューラ容量不足は拒否せず deferred で再投入する。
- 再起動後の自動再開は受付済み・入力確定済みの状態に限り、モデル反復開始後は再実行しない。
- 永続化前の拒否は `429`、永続化の失敗は `500`（`internal`）、同一 `request_key` の別本文再送は `409`（`request_conflict`）、payload の上限超過は `413`（`payload_too_large`）、未設定 `receiver_id` は `404`（`webhook_receiver_not_found`）。コード一覧は [§9](#9-エラーレスポンス)。

#### Target 解決

| 項目 | 値 |
|---|---|
| `channel` / `chat_type` | `target.channel` |
| `surface_user` | `webhook:{receiver_id}` |
| `surface_thread` | `target.thread`（Web target は `web:` prefix 剥離・空値は `main`） |
| `agent_id` | `target.agent`（省略時 `default_agent`） |
| `origin_id` | イベントごとの UUID |
| `scope` | Discord / Telegram は対象チャネルの `secret` 値で決定、Web は常に `Normal` |

#### Payload 整形と検証

- **EgoGraph Pipelines**: `source == "urn:egograph:pipelines"` または `type == "egograph.pipelines.workflow_failed"` のときは `type / workflow_id / run_id / error_message / custom_message` を抽出して整形する。
- **Generic JSON**: 上記以外は receiver id と整形済み JSON をそのまま渡す。
- **検証条件**: 定義済み `receiver_id`、token 一致、payload 64 KiB 以下、`target.channel` が登録済みかつ `voice` 以外、解決後 agent が存在、非 Web target の `target.thread` が空でない、Discord / Telegram の `target.thread` が `channels.<channel>` の登録エントリに解決できること（未解決は拒否）。

---

## 9. エラーレスポンス

共通形式:

```json
{
  "ok": false,
  "error": "error_code",
  "message": "エラーの詳細"
}
```

| コード | HTTP | 説明 |
|---|:---:|---|
| `unauthorized` | `401` | 認証トークンが無効または未設定 |
| `web_auth_not_configured` | `500` | サーバーに `auth_token` が未設定 |
| `invalid_params` | `400` | リクエストパラメータが不正 |
| `invalid_agent_id` | `400` | Voice API で未設定の `agent_id` が指定された |
| `surface_not_allowed` | `403` | Voice surface が allowlist 外 |
| `turn_failed` | `500` | Voice turn の処理失敗 |
| `config_conflict` | `409` | `expected_fingerprint` 不一致 |
| `config_reload_forbidden` | `400` | 再起動必須フィールドの実行中変更 |
| `webhook_receiver_not_found` | `404` | receiver が未定義 |
| `payload_too_large` | `413` | リクエスト本文が上限を超過（Webhook 64 KiB、アバター 1 MiB、Voice 2 MiB） |
| `invalid_target` | `400` | Webhook target channel 未登録・`voice`・agent 不在・thread 空 |
| `invalid_target_scope` | `400` | Webhook の Discord / Telegram target thread が channel map に解決できない |
| `session_queue_full` | `429` | 対象セッションの未完了 Turn が上限（32）に達した（拒否時は永続化されない） |
| `global_queue_full` | `429` | Runtime 全体の未完了 Turn が上限（512）に達した（拒否時は永続化されない） |
| `tracker_full` | `429` | origin 追跡が上限に達し新規 origin を拒否した |
| `chain_terminated` | `429` | 同一 origin の chain が既に終了している |
| `shutdown` | `429` | Runtime が shutdown 中 |
| `request_conflict` | `409` | 同一 `messageId` / `request_key` が別本文で再利用された |
| `invalid_subscription` | `400` | Push 購読の `endpoint` が https URL でない、または鍵情報が空 |
| `invalid_patch` | `400` | Push 購読設定の更新本文が不正 |
| `push_delivery_failed` | `502` | テスト通知の送信に失敗（購読は保持） |
| `not_found` | `404` | Push 購読 ID またはメッセージ等の対象が存在しない |
| `internal` / `internal_error` | `500` | サーバー内部エラー |

---

## 10. 静的アセット

| パス | 内容 |
|---|---|
| `GET /` | `index.html`（WebUI エントリポイント） |
| `GET /favicon.ico` | ファビコン |
| `GET /icon.png` | アプリアイコン |
| `GET /assets/*` | JS / CSS / 画像等の静的ファイル |

その他のパスはすべて `index.html` にフォールバックする（SPA ルーティング）。

---

## 11. Web Push 通知

すべて Bearer 認証（`channels.web.auth_token`）配下に置く。JSON は snake_case。購読オブジェクトは秘密情報を含めない。

### 購読オブジェクト

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "notify_turn_completed": true,
  "notify_turn_failed": true,
  "notify_pulse": true,
  "show_preview": false
}
```

`endpoint` / `p256dh` / `auth` / VAPID 秘密鍵は応答・ログに含めない。新規作成時は種別がすべて有効・プレビュー無効の既定値になる。

### エンドポイント

| 操作 | 応答 |
|---|---|
| `GET /api/push/vapid-public-key` | `{"public_key": "<base64url(パディングなし)、非圧縮65バイト点>"}`。未生成なら鍵ペアを生成して返す |
| `POST /api/push/subscriptions` | 本文 `{"endpoint": string, "keys": {"p256dh": string, "auth": string}}`。`endpoint` が未登録なら新規作成し、登録済みなら鍵情報と User-Agent を更新して ID と設定を保持する。購読オブジェクトを返す |
| `PUT /api/push/subscriptions/{id}` | 本文は POST と同じ。新規作成せず、`endpoint` と鍵情報だけを更新して設定を保持する。不在は `404` |
| `PATCH /api/push/subscriptions/{id}` | 本文は `notify_turn_completed` / `notify_turn_failed` / `notify_pulse` / `show_preview` の部分集合。購読オブジェクトを返す。不在は `404` |
| `DELETE /api/push/subscriptions/{id}` | 1 件を冪等に削除し `{"ok": true}` を返す |
| `DELETE /api/push/subscriptions` | すべての購読を削除し `{"ok": true}` を返す |
| `POST /api/push/subscriptions/{id}/test` | その購読へテスト通知を 1 件送る。成功は `{"status": "sent"}`、送信先不存在は購読を削除して `{"status": "gone"}`、購読不在は `404`、その他の送信失敗は `502` |

- `endpoint` は https URL、`p256dh` と `auth` は空でないことが必須。
- テスト通知の payload は `chat_id` を持たず、`path` は `/config`、`tag` は固定値になる。

### Push payload

```json
{
  "title": "Default Agent",
  "body": "新しい応答があります",
  "tag": "chat-1",
  "path": "/agents/default/chat/s/chat:1",
  "chat_id": 1
}
```

| フィールド | 型 | 説明 |
|---|---|---|
| `title` | `string` | 通知の件名。agent の表示名、失敗時は `{表示名} — 失敗`、Pulse は `Pulse · {表示名}` |
| `body` | `string` | 本文。プレビュー有効時はメッセージ先頭 200 字（空白・改行を 1 行へ正規化）、無効時は種別ごとの固定文 |
| `tag` | `string` | 会話通知は `chat-{chat_id}`。同一タグの通知は後発で置き換える |
| `path` | `string` | 遷移先。会話通知は `/agents/{agent_id}/chat/s/chat:{chat_id}`、テスト通知は `/config` |
| `chat_id` | `number` | 対象会話 ID。テスト通知では省略 |

サーバーは各購読の公開鍵で payload を暗号化し、VAPID 署名付きで送信する。TTL は 24 時間、緊急度は `normal`、会話通知は `Topic: chat-{chat_id}` を付ける。送信先不存在（404 / 410）の購読は削除し、認証不整合（401 / 403）は警告を記録して保持し、その他の失敗・タイムアウトは記録のみで購読を保持する。
