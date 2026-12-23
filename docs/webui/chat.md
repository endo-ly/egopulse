# EgoPulse WebUI — Chat Tab

選択中 agent との Web セッション対話、および他チャネル（Discord / Telegram / CLI / TUI / Voice）セッションの read-only 監査を行う画面。

## 1. 画面構成と Read-only 判定

Timeline（履歴・ストリーミング応答）と Composer（入力・送信）の 2 領域のみで構成し、専用ヘッダーは持たない（セッション選択表示は Sidebar に集約）。

`web` 以外のチャネルのセッションは read-only 監査ビューになり、Composer をバナーへ差し替える。

- チャネル表示名: `Discord` / `Telegram` / `the CLI` / `the TUI` / `a voice device`
- 履歴取得は `web` と同じ `GET /api/history?session_key=chat:{id}` を使う

## 2. Timeline とメッセージ表示

- **自動追従**: 最下部からの距離が画面高の 10% 未満のときだけ新着へ追従し、離脱中は右下に `Jump to latest` を表示する
- **空状態**: 新規セッションで 0 件のときは `Start a conversation with {agentName}` を表示する
- **配置**: `user` は右寄せ、`assistant` と `tool_call` は中央（背景なしのフラット表示、カード幅のみ短縮）、`system` は中央

| 要素 | 表示契約 |
|---|---|
| Avatar / ターンヘッダー | assistant ターンの最初の行（ナレーションなしのツール始まりなら最初のツールカード）にだけ表示。`assistant` は `/api/agents/{agent_id}/avatar`（Bearer 認証付き）または頭文字、`user` は非表示 |
| Sender Label | `user:web:default` 形式は `"You"`、agent は `agents.<id>.label`（未設定は `agent_id`）、Pulse 通知は `"Pulse · {agentLabel}"` |
| Timestamp | 当日は `HH:mm`、それ以前は `MM/DD HH:mm`（hover で完全日時） |
| Pulse 通知 | `message_kind: "pulse_notification"` で識別し、meta 領域に `"Pulse"` ラベルと `intention_id` / `started_at` の tooltip を付与（[pulse.md §7](../pulse.md#7-出力保存失敗回復)） |
| Markdown / コード | inline code・画像・リンクを描画し、コードブロックは Copy ボタン必須・**20 行超で折りたたみ** |
| 待機 / ストリーミング | 受諾から初回 delta / `tool_start` までは thinking dots、生成中は末尾に点滅カーソルを表示し `done` で確定 |

### 読み上げ

声を持つ agent の保存済み応答には、`Copy` の隣に `Play` ボタンを表示する（read-only セッションでも同じ）。ストリーミング中など未保存の応答と失敗記録には表示しない。

- 押すと読み上げ計画を作り（[api.md §2.4](../api.md#24-メッセージ読み上げ)）、チャンクを順に再生する。再生中のチャンクの次を先に取得して切れ目なくつなぐ
- 再生・読み込み中は `Stop`（複数チャンクは `Stop 2/5`）になる。停止と別メッセージの再生は、進行中の取得と合成を中止する。同時に再生するのは 1 件のみ
- 失敗はボタンの横に表示する

## 3. Tool 実行カード

同一 assistant ターン内のツール実行は折りたたみカードで表示する（ヘッダーはターン初回行のみ）。

| 状態 | 1 行サマリ | 右端 |
|---|---|---|
| `pending` | `"running…"` | 小 spinner |
| `success` | 入力の主要スカラー値 | `{durationMs}ms` badge |
| `error` | エラー先頭 40 文字 | `"error"` badge |

- **サマリ抽出**: ファイル操作系（`read` / `write` / `edit` 等）は path、`shell` はコマンド文字列、検索系はクエリ、`agent_send` は `→ {to}`、その他は入力 JSON の先頭スカラー値（なければ `"…"`）
- **展開時**: input（pretty-print JSON）と output（種別に応じた言語表示）。5KB 超は段階展開する
- **デフォルト開閉**: `tool_start` / `tool_result` は閉じたまま。エラーは自動展開候補だが、1 ターンに複数エラーがある場合は最新 1 件のみ自動展開する（手動操作状態はセッション表示中に維持）

## 4. Composer と Draft

- **キー操作**: `Enter` で送信、`Shift+Enter` で改行で固定（`Cmd/Ctrl+Enter` は割り当てない）。空入力・送信中・read-only 時は送信不可
- **Placeholder**: 待機中は `"Type a message. / for commands."`、送信中は `"Waiting for response…"`
- **CommandSuggest**: `/` 始まりでスラッシュコマンドを補完（`↑`/`↓` 移動、`Tab`/`Enter` 確定、`Esc` 閉じる。仕様は [commands.md](../commands.md)）
- **Draft 永続化**: `egopulse.draft.{sessionKey}` に debounce 300ms で保存。マウント時・セッション切替時に保存と復元を行い、送信成功時に削除する

## 5. 状態遷移とリアルタイム更新

### メッセージライフサイクル

1. 送信時に canonical ID（`web:{uuid}`）でユーザーメッセージを楽観追加する。この ID は `request_key` および永続化後の `messages.id` と同一
2. WS `chat.send`（`messageId` 必須）を送り、ack を待つ（RPC ID は attempt ごとに発行。canonical ID は ack 不明時の同一 draft 再送でのみ再利用）
   - 受諾で Composer をクリアし、run 単位の待機表示を出す
   - 拒否または 15 秒タイムアウト時は文面を保持してエラー表示（draft 編集・セッション切替後は新 ID を発行）
3. delta 受信時は安定 ID（`turn:{turnId}:assistant:{iteration}`）へ追記。Tool Card は `callId` で別行に表示し、ナレーションなしのツール呼び出しでは空バブルを作らない
4. `done` 受信で同 ID を確定内容へ置換し、履歴再取得後は ID 一致で履歴を優先する（履歴にない live 行のみ保持）
5. Tool 実行中の follow-up は `user_input` の `messageId` で upsert する（昇格した子 Turn も同一 ID）
6. WS 再接続時は未完了 run を `run.subscribe` で再購読する。`replayTruncated` や `run_not_found` では該当 run の live 行を破棄して履歴から再構築する
7. retry で破棄された応答は `assistant_discarded` で削除し、新 ID で stream する

### リアルタイム更新とエラー

- `session_updated`（`chatId` / `sessionKey`）受信で `sessions` と対象履歴キャッシュを無効化（連続イベントはデバウンス）
- `resync: true` 受信時はセッション一覧と全履歴キャッシュを無効化
- イベント未達のフォールバックとして 60 秒間隔でポーリングする
- WS 切断時は `"Connection lost. Retrying…"` トースト、チャットエラーは `system` バブル表示＋Composer 再有効化、HTTP 401 はドラフトを保持したまま AuthModal を表示する
