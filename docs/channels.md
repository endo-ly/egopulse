# EgoPulse チャネル仕様

Web / Discord / Telegram / Voice / TUI / CLI の各チャネルと Webhook Trigger の接続方式・挙動・制約のリファレンス。

## 目次

1. [共通仕様](#1-共通仕様)
2. [Web](#2-web)
3. [Discord](#3-discord)
4. [Telegram](#4-telegram)
5. [Voice](#5-voice)
6. [TUI](#6-tui)
7. [CLI](#7-cli)
8. [Webhook Trigger](#8-webhook-trigger)

---

## 1. 共通仕様

全チャネルは統一されたアダプタ経由で登録され、エージェントループはチャネル実装を意識せず応答を配送する。

### 共通入力境界

Discord や Telegram などの受信チャネルは、プラットフォーム固有の受信判定・mention 解析・添付取得を行ったうえで正規化済み入力を Runtime の共通入力境界へ渡す。共通入力境界は次の 3 点を一貫して担う。

- 会話コンテキストの構築とストレージスコープ（`Normal` / `Secret`）の反映
- Multi-Agent Room の人間発言の Channel Log 保存
- durable Turn の生成とスケジューラ投入

### チャネル横断の設定決まり方

| 項目 | 決まり方 |
|---|---|
| エージェント選択 | DM は `default_agent`、チャネルは `agents` リスト、Multi-Agent Room は @mention |
| プロバイダー / モデル | Agent 設定。チャネル単位の上書きは Agent の `profiles` のみ |
| 人格（`SOUL.md`） | エージェント別 → グローバルの順で解決 |

---

## 2. Web

### 接続と入出力契約

Axum HTTP サーバーが `channels.web.host:port` で待ち受け、WebSocket（`/ws`）と SSE（`/api/stream`）でストリーミング配信する。

| 経路 | 契約 |
|---|---|
| メッセージ受信 | `POST /api/send_stream` または WebSocket `chat.send`。いずれも共通の durable Turn 投入経路を通る |
| 応答配送 | 通常応答は SSE / WS ストリーミングで配信する。Pulse など他起点の通知はセッション履歴への永続化で反映する |
| セッション更新通知 | 永続化完了後に WebSocket で `session_updated` を配信する。取りこぼし時は `resync` で再同期を促し、定期ポーリングをフォールバックとする |
| 履歴ページング | 300 行単位で `seq` カーソルにより取得する |
| Pulse 表示 | 履歴には最終応答に加えて Activation の経過（合成入力・途中発話・ツールカード）も保存され、UI は `pulse` メタデータで折りたたむ |
| コマンドパレット検索 | 読み込み済みの履歴だけが対象で、折りたたまれた Pulse の経過は含まない |
| 再接続リプレイ | SSE（`last_event_id`）と WS（`run.subscribe`）は最大 512 イベント・完了後 5 分 TTL で保持する。期限切れ時は `run_not_found` を返すため履歴から再構築する。WS の配信が遅延して実行イベントを取りこぼすとサーバーが接続を閉じ、クライアントは再接続して再購読する |
| メッセージ読み上げ | 声を持つ Agent の保存済み応答を、利用者の操作で合成して再生する |
| 添付ファイル | `send_attachment` と `speak` が `runtime/attachments/`（workspace 外）に保存し、`GET /api/attachments/{id}` を Bearer 認証で配信する。1 ファイル 50 MiB 上限・無期限保持・DB バックアップ対象外 |
| 対象 agent | 既存の `chat:{id}` 再開時は保存済み `chats.agent_id` を使い、新規 Web セッションだけ `default_agent` を使う |

### セッション管理

- セッションの識別子は `chat:{id}` で不変。表示名は任意で、重複や後からの変更を許す。
- 新規セッション作成時に付けた名前は、初回送信がサーバーに受理されて `chat:{id}` として永続化された時点で保存する（未送信の名前は保存しない。待機中に別セッションへ移動しても保存する）。
- アーカイブは一覧の表示制御だけで、履歴・記憶・Turn は保持され、開いて送信できる。`archived` と `pinned` が両方真のときはアーカイブを優先し、ピン状態は保持する。
- エージェント切替時の自動選択はアーカイブ済みを除外し、該当がなければ新規会話の状態（毎回一意な draft キー）にする。
- 名前変更・ピン・アーカイブは他チャネル（Discord / Telegram / CLI / TUI）のセッションにも適用でき、チャネル本体の設定には影響しない。セッション ID（`chat:{id}`）は Pulse 等の配送先指定に使う。

### 制約

- 認証トークン未設定時は `/api/*` へアクセスできない。
- WebSocket 最大接続数は 64。1 フレームの上限は 2 MiB で、超過すると接続を切断する。
- メッセージ本文の上限は 512 KiB（REST / WebSocket 共通）で、超過した入力はエラー応答で拒否する。
- 同一セッションの通常入力は FIFO で直列化される。Tool 実行中の入力は既存 Turn の follow-up として永続ステージングされ、Tool 結果後に同じ interaction へ引き継がれる。
- ACK 不明時の明示的な再送は、未変更の同じ draft に限り同じ `messageId`（`request_key`）と新しい WS RPC ID を使う。別本文での再利用は `409 Conflict` で拒否される。
- スラッシュコマンドは未完了 Turn を持つセッションでは `busy` となり、完了まで通常入力と排他になる。

---

## 3. Discord

### 接続方式

`serenity` で Discord Gateway WebSocket に接続し、`channels.discord.bots` の Bot ごとにクライアントを起動する。必要な Gateway Intent は `GUILD_MESSAGES`、`DIRECT_MESSAGES`、`MESSAGE_CONTENT`。

### ルーティングと制約

添付ファイルは `workspace/media/inbound/` にダウンロードする。

| 入力 | 応答する agent |
|---|---|
| DM | グローバル `default_agent` |
| Single-Agent チャネル（`multi_agent: false`） | `agents[0]` に紐づく Bot のみ受信し、その agent が応答 |
| Multi-Agent Room（`multi_agent: true`、@mention あり） | @mention された Bot に紐づく agent |
| Multi-Agent Room（@mention なし） | 応答なし（Channel Log のみ保存） |

- **受信判定**: 人間発言は `require_mention` に従い、受理されると該当チャンネル/スレッドのボット間チェーン状態をリセットする。他 Bot からの発言は `require_mention` に関わらず自 Bot への明示的な @mention が必須で、チェーン上限超過時は拒否する。自 Bot の発言は常に無視する。
- **ボット間チェーンガード**: チャンネル/スレッド単位で最大深さ 5・TTL 300 秒。
- **応答と制約**:
  - 1 メッセージ 2000 文字で自動分割する。HTTP タイムアウトは 10 秒、429（Rate Limit）は `Retry-After`（不在時は 2 秒）だけ待って最大 3 回リトライする。待機時間が 300 秒を超える場合は待たずに送信失敗とする。
  - 本文中のユーザー mention（`<@user_id>`）だけを `allowed_mentions.users` に指定し、role / everyone mention は許可しない。
  - 入力中表示（`/typing`）はキュー待機中ではなく、ターン実行中だけ更新する。
  - `channels` マップに含まれるチャンネルだけに応答する（マップが空ならギルドメッセージは全拒否、DM は常に許可）。
  - Single-Agent チャネルでは `agents[0].discord_bot` 以外の Bot は無視する。
  - スラッシュコマンドは `channels` 登録済みチャンネルなら mention・チェーンガード対象外で常に有効。
  - 同一 Bot に複数 agent が紐づく Multi-Agent Room では、@mention だけで一意に決まらないため `agents` 順で最初の agent が応答する。

### ツール進捗表示

チャネル個別の `tool_progress: true` 設定（既定 `false`）で有効になる。

- ターン開始から 5 秒未満で完了する場合は進捗を投稿しない。5 秒を超えてもツール実行中なら 1 件のメッセージを投稿し、以降のイベントごとに編集更新して完了後も残置する。
- 状態表記は完了 `✓ <name> (<duration>s)`、エラー `✗ <name> (<duration>s) エラー`、実行中 `... <name>`、先行発言（narration）`💬 <text>`。最終応答は別メッセージで投稿するため進捗には含めない。
- 編集間隔は最小 800ms で間引きし、本文が 2000 文字を超える場合は最新行を優先して切り詰める。
- ツール引数と結果プレビューは進捗本文に含めない（公開チャネルへの漏洩防止）。
- 最終応答送信が進捗更新の遅延で長時間ブロックされないよう、進捗終了待ちには短いタイムアウトを設ける。

### Multi-Agent Room

`multi_agent: true` のチャネルでは、複数エージェントが公開会話ログを共有する。

| シナリオ | Channel Log | Agent Session |
|---|---|---|
| @mention されたエージェント | 保存 | 保存（Channel Context 注入） |
| @mention なしの人間発言 | 保存のみ | — |
| Bot 応答 | 保存 | 保存 |
| Single-Agent チャネル | — | 保存 |

- **Channel Context**: LLM 呼び出し時に、対象エージェントへの直接入力と自身の assistant / tool イベントを除いた直近 30 件の公開会話（ユーザー発言・他エージェントの最終応答・`agent_send`）を一時的に注入する。system / tool の内部イベントは含めない。
- **`agent_send` 表示**: 送信元ラベル（未設定時は ID）を使い `[Lyre → Vega] 本文` の形式で表示する。宛先エージェントの応答は非同期実行され、完了後に同じチャネルへ送信される。

### Bot 作成手順

1. [Discord Developer Portal](https://discord.com/developers/applications) でアプリケーションを作成する。
2. Bot ページでトークンを生成し、Privileged Gateway Intents の `MESSAGE CONTENT INTENT` を有効化する。
3. OAuth2 URL Generator で Scopes に `bot`、Permissions に `Send Messages`・`Read Message History`・`Attach Files` を選ぶ。
4. 生成された URL でサーバーへ招待する。

---

## 4. Telegram

### 接続方式

`teloxide` の Long Polling で接続し、起動時に既存 Webhook を削除してポーリングへ切り替える。Bot ごとに独立した Dispatcher が動作する。

### ルーティングと制約

エージェント選択・ボット間チェーンガード（深さ 5・TTL 300 秒）・Turn 直列化・Multi-Agent Room の Channel Log 保存は [Discord（§3）](#3-discord) と同じ。Telegram 固有の差分は次のとおり。

- 添付ファイル（写真［最大サイズ］・ドキュメント・音声）を `workspace/media/inbound/` にダウンロードする。
- `channels` マップに含まれるチャットだけに応答し、チャネル（Channel）メッセージは無視する。
- `require_mention` は既定 `false`（即応答）、`true` のときは `@mention` または `/command@botname` が必須。
- 1 メッセージ 4096 文字で自動分割する。
- Bot API を直接呼ぶ進捗・添付・音声送信の 429 リトライは Discord と同じ契約に従い、`Retry-After` ヘッダがない場合は応答本文の `parameters.retry_after` を待機時間に使う。

### ツール進捗表示

遅延開始・編集式累積ログ・引数/結果の非表示・既定無効の基本契約は [Discord（§3）](#3-discord) と同じ。Telegram では `editMessageText` で更新し、4096 文字上限で最新行を優先して切り詰める。Telegram の 48 時間編集制限は短時間のターン中には影響せず、編集失敗時は警告ログを出して最終応答送信を継続する。

### Bot 作成手順

1. [@BotFather](https://t.me/BotFather) で `/newbot` を実行し、表示名とユーザー名（末尾 `bot` 必須）を設定する。
2. 発行されたトークンを `bots.<bot_id>.token` に設定する。
3. グループで使う場合はプライバシーモードを無効化する（`/setprivacy` → Disable）。
4. `agents.<id>.telegram_bot` でエージェントと Bot を紐付ける。

---

## 5. Voice

### 接続方式と責務境界

外部 voice client が STT 済みテキストを同期 HTTP API `POST /api/voice/turn` へ送る。専用 listener は持たず、`channels.web.host:port` の Axum サーバーに同居する。

- 有効化（`channels.voice.enabled: true`）には `channels.web.enabled: true` と `channels.voice.auth_token` の設定が必須。Web token では代用できない。
- 無効時はルート自体を公開せず `404` を返す。
- この API で EgoPulse はテキスト turn の処理だけを担当する。音声取得・Wake Word・録音・STT・TTS・再生はクライアント（例: `stackchan-bridge`、`surface=stackchan`）の責務。

### セッション識別

| 項目 | 値 |
|---|---|
| `channel` / `chat_type` | `voice` |
| `surface_user` | request の `user_id` |
| `surface_thread` | `{surface}:{session_key}` |
| `agent_id` | request の `agent_id`（省略時 `default_agent`） |

`surface` と `session_key` は trim 後に空文字や区切り文字 `:` を含められない。`allowed_surfaces` を指定した場合は列挙された surface だけを受理する。

### 制約

- 同期テキスト turn のみ対応。ストリーミング・partial response・barge-in・EgoPulse 起点の自発発話は非対応。
- outbound 配送は非対応（呼び出すとエラーを返す）。
- LLM の user message 本文へ渡すのは request の `text` のみ。

---

## 6. TUI

### 接続方式と画面構成

Ratatui の Inline viewport で動作し、Runtime の Unix ソケット（`<state_root>/runtime/egopulse.sock`）へ接続する。代替スクリーンは使わず、確定済みの会話は端末本来のスクロールバックへ出力し、画面下端の viewport だけを再描画する。

- **アクティブターン領域**: ストリーミング本文、iteration、ツールカード
- **入力コンポーザ**: 1〜8 行、入力履歴・ブラケットペースト対応
- **状態行**: セッション、agent、model、実行状態、終了操作
- **セッションオーバーレイ**: `/sessions` で表示（`j/k`・上下キーで移動、`Enter` で切替、`n` で新規、`Esc` で閉じる）

### 起動・セッション・制約

- `egopulse --session <NAME>` は指定セッションを開く（未知の名前は新規セッション）。省略時は最終更新セッションか新規コンテキストを開く。
- 起動時にプロトコルバージョンを確認する。Runtime 未起動時は自動起動せず `egopulse gateway start` / `egopulse run` を案内して終了し、端末高さ 10 行未満でもエラー終了する。
- Runtime 停止時は接続エラーで終了する。TUI 終了や切断で Runtime は停止しない。
- 表示履歴は確定済みメッセージとツール実行記録から構成する。
- 同時実行ターンは 1 件。Tool 実行中の通常入力は follow-up としてステージングされ、Tool 結果後に同じ Turn へ引き継がれる。
- **非対応**: ファイル添付、ターンの中断、画像、独自マウス処理、IME 変換中プレビュー。

### コンポーザ操作

| キー | 操作 |
|---|---|
| `Enter` | 送信 |
| `Alt+Enter` / `Shift+Enter` | 改行 |
| `↑` / `↓` | 行移動（行端では履歴移動） |
| `Ctrl+Left` / `Alt+B`・`Ctrl+Right` / `Alt+F` | 単語移動 |
| `Ctrl+W` / `Ctrl+U` / `Ctrl+K` | 削除 |
| `Tab` / `Esc` | スラッシュコマンド補完の確定 / 候補を閉じる |
| `Ctrl+C` | 入力中は消去、空入力なら終了 |

---

## 7. CLI

`egopulse -p [PROMPT]` は標準入出力で動作する非対話モード。

- 位置引数 `PROMPT` または非 TTY の stdin を受け取る。
- 装飾なしの応答本文を stdout、ログを stderr へ出力する。
- ストリーミング・ファイル添付は非対応。

---

## 8. Webhook Trigger

Webhook は会話チャネルではなく、外部イベントで target channel（Discord / Telegram / Web）上のエージェントターンを起動する trigger である。エンドポイントの認証・payload 整形・エラーコードは [api.md §8.2](./api.md#82-webhook) を参照。

- **受付契約**: `POST /api/webhooks/{receiver_id}` は、ターン受付の永続化完了後に `202 Accepted` を返す。永続化後のメモリ上スケジューラ容量不足は拒否せず deferred で再投入する。永続化前の拒否は、容量不足・停止中が `429 Too Many Requests`、同一イベント ID の別本文再利用が `409 Conflict`、永続化の失敗が `500 Internal Server Error` を返す。
- **スコープと配送先**: `channel` と `scope`（`Normal` / `Secret`）は target channel の設定から決まり、応答は target channel の通常配送経路へ送られる。
- **履歴**: payload は Channel Log には保存せず、target セッションの通常の入力履歴として保存する。
