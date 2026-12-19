# EgoPulse Built-in Tools

全 built-in tools（13 種）の入力・挙動・`details`・エラーのリファレンス。

## 目次

1. [前提](#1-前提)
2. [Tool Registry と実行台帳](#2-tool-registry-と実行台帳)
3. [`read`](#3-read)
4. [`write`](#4-write)
5. [`edit`](#5-edit)
6. [`bash`](#6-bash)
7. [`grep`](#7-grep)
8. [`find`](#8-find)
9. [`ls`](#9-ls)
10. [`activate_skill` と Skill Catalog](#10-activate_skill-と-skill-catalog)
11. [`send_attachment`](#11-send_attachment)
12. [`agent_send`](#12-agent_send)
13. [`pulse`](#13-pulse)
14. [`memory_recall`](#14-memory_recall)
15. [`web_fetch`](#15-web_fetch)

---

## 1. 前提

- **基準パス**: workspace ルート `~/.egopulse/workspace`、skills ルート `~/.egopulse/workspace/skills`。相対パスは workspace 基準で解決し、絶対パスも含め隔離境界・機密パス検査と出力の三層リダクション（事前・事後ガード）を通る。
- **結果エンベロープ**: `{"tool":"...","status":"success|error","result":"...","details":{...}}` の JSON で LLM に返す（`details` はツール固有の `truncation`, `diff`, `firstChangedLine`, `fullOutputPath` 等）。
- **不正な JSON 引数**: パースエラーを含む `status: error` をモデルへ返して再送を促し、Turn / Pulse は失敗させない。履歴には `{}` として保存し、実行と台帳記録の対象外。
- **マルチモーダル画像**: `read` で画像を検出した場合は base64 data URL として LLM に渡し、マルチモーダルメッセージを含むリクエストは OpenAI Responses API（`/responses`）へ自動ルーティングする（Chat Completions API はマルチモーダル tool result 非対応のため）。セッション永続化時は SHA-256 で重複排除し `input_image_ref` として保存する。

---

## 2. Tool Registry と実行台帳

常に登録される built-in tool は 13 個。MCP tool（`mcp_{server}_{tool}`）も同じ registry に登録され、Agent の `mcp_servers` 設定で公開範囲が絞られる（built-in は制限対象外）。

| ツール | 用途 | 節 |
|---|---|---|
| `read` / `write` / `edit` | ファイル閲覧（画像含む）・作成/上書き・差分置換 | §3〜§5 |
| `bash` | シェルコマンド実行（隔離対応） | §6 |
| `grep` / `find` / `ls` | 内容検索（`rg`）・ファイル名検索（`fd`）・一覧 | §7〜§9 |
| `activate_skill` | スキル本文ロード・`required_env` 確認 | §10 |
| `send_attachment` | ファイル添付送信（Discord / Telegram / Web） | §11 |
| `agent_send` | 別エージェントへの非同期メッセージ送信 | §12 |
| `pulse` | 自エージェントの `PULSE.yaml` 読み書き | §13 |
| `memory_recall` | 長期記憶・過去会話のオンデマンド検索/展開 | §14 |
| `web_fetch` | URL 取得・Markdown 変換 | §15 |

既存 `tool_calls` テーブルを Tool 実行台帳として使い、claim・状態遷移・入力整合確認・結果再利用・`uncertain` 判定を行う。`tool_input` は JSON 構造を保ったままシークレットをサニタイズして保存し、実行と `input_hash` には元の入力を使う（`bash` の `required_env` は claim 前に解決し、入力サニタイズと子プロセス環境に同じ値を使う）。

- **非 read-only の実行順序**: `claim`（実行前に台帳行作成を保証。未登録なら作成→`running`、`input_hash` や `idempotency` 分類の変更は拒否）→ 実行 → 同一トランザクションで `succeeded`（出力・完了時刻）または `failed`（`error_kind`・サニタイズ済みエラー）を保存。
- **read-only ツール**: claim を経ず、並列ブロック完了後にブロック全体を 1 トランザクションで終端状態（`succeeded` / `failed`）として記録する。重複 `(turn_id, id)` は `input_hash` / `tool_name` / `idempotency_class = read_only` の一致時のみ既存行を維持し、不一致はブロック全体を rollback する。
- **ガード拒否停止**: 1 Run 内で実際のポリシー拒否（`guard_denied`）が 3 回に達すると停止する。`invalid_input` / `not_found` / `upstream` / `timeout` は加算せず、未実行要求は台帳に記録しない。
- **クラッシュリカバリ**: 起動時、`running` の Tool は `idempotency` 分類に関わらずすべて `uncertain` へ移す（`pending` はそのまま）。成功済み Tool は同一 Turn 内で再実行せず保存済み結果を再利用する。

| `error_kind` | 判定元 |
|---|---|
| `guard_denied` | コマンド/パス検閲、workspace 外アクセス、`web_fetch` URL/コンテンツ検証 |
| `invalid_input` | 必須引数欠落、スキーマ不一致、不正 URL、JSON 解析失敗 |
| `timeout` | `bash` / `web_fetch` / `grep` のタイムアウト |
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

---

## 3. `read`

ファイル内容を読む（テキスト、および `png` / `jpg` / `jpeg` / `gif` / `webp` 画像）。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `path` | `string` | ○ | 対象パス（workspace 基準） |
| `offset` | `integer` | — | 開始行（1-indexed） |
| `limit` | `integer` | — | 最大行数 |

- テキスト出力は最大 `2000` 行または `100KB`。続きがある場合は `offset=...` のヒントを返し、先頭 1 行だけで `100KB` 超なら `bash` fallback を促す。
- `details`: `truncation`。
- 主な失敗: `Missing required parameter: path` / `File not found: ...` / `Offset ... is beyond end of file` / `Failed to read file: file is not valid UTF-8 text or a supported image.`

---

## 4. `write`

ファイルを新規作成または上書きする（親ディレクトリは自動作成）。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `path` | `string` | ○ | 書き込み先パス |
| `content` | `string` | ○ | 内容 |

- 成功時: `Successfully wrote <bytes> bytes to <path>`
- 主な失敗: `Missing required parameter: path` / `Missing required parameter: content` / `Failed to create directories: ...` / `Failed to write file: ...`

---

## 5. `edit`

既存ファイルの exact text replacement を行う。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `path` | `string` | ○ | 対象ファイル |
| `edits` | `array` | ○ | `{oldText: string, newText: string}` の配列（1 件以上） |

- すべての edit は元ファイルに対して照合し、各 `oldText` は 1 回だけ一致する必要がある（重複・overlap は拒否）。
- BOM と改行コードを保存し、exact match が見つからない場合は末尾空白や smart quotes / dashes / 特殊空白を正規化した fuzzy match を試みる。
- `details`: `diff`, `firstChangedLine`。成功時: `Successfully edited <path> with <N> replacement(s).`
- 主な失敗: `Missing required parameter: path` / `File not found: ...` / `Edit tool input is invalid. edits must contain at least one replacement.` / `Each edit must include oldText` / `newText` / `oldText must not be empty in <path>.` / `Could not find the exact text in <path>...` / `Found N occurrences of the text in <path>...` / `edits[i] and edits[j] overlap in <path>...` / `No changes made to <path>. ...`

---

## 6. `bash`

workspace を cwd にして `bash --noprofile --norc -c` でコマンドを実行する（非 0 終了は error）。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `command` | `string` | ○ | 実行コマンド |
| `timeout` | `integer` | — | タイムアウト秒 |

- workspace を cwd にしてコマンド文字列を加工せず `bash --noprofile --norc -c` に渡す。Linux では bubblewrap 内で起動し、`.env` と `<state_root>/runtime/` を隠す（不可時は隔離なし）。
- 親環境からは `PATH` / `HOME` / `LANG` / `TERM` のみ引き継ぎ、skill の `required_env` を同名継承キーより優先して追加する（`BASH_ENV` / `ENV` / `SHELLOPTS` / `BASHOPTS` は常に除外）。
- stdout / stderr を同一の一時ファイルで結合し（bash 自身の構文エラーも含む）、末尾 **`2000` 行または `100KB`** で tail truncation する（超過時は全文を一時ファイルへ保存し `details.fullOutputPath` で返す。最終 1 行だけで上限超ならその行の末尾のみ返す）。
- `details`: `truncation`, `fullOutputPath`。空出力は `(no output)`。
- 主な失敗: `Missing required parameter: command` / `Failed to execute bash command: ...` / `Command timed out after N seconds` / `Command exited with code N`

---

## 7. `grep`

`rg`（ripgrep）でファイル内容を検索する（0 件は success で `No matches found`）。

| 引数 | 型 | 必須 | 既定 | 説明 |
|---|---|:---:|---|---|
| `pattern` | `string` | ○ | — | 検索パターン |
| `path` | `string` | — | `.` | 検索先 |
| `glob` | `string` | — | — | ファイル絞り込み |
| `ignoreCase` / `literal` | `boolean` | — | — | 大文字小文字無視 / リテラル一致 |
| `context` | `integer` | — | — | 前後行数 |
| `limit` | `integer` | — | `100` | 最大件数（最小 `1`） |

- 1 行最大 `500` 文字、全体は先頭 `100KB` で切り詰め。上限到達・行短縮時は notice を追記する。
- `details`: `truncation`, `matchLimitReached`, `linesTruncated`。
- 主な失敗: `Missing required parameter: pattern` / `Path not found: ...` / `ripgrep (rg) is not available and could not be downloaded` / `ripgrep exited with code N`

---

## 8. `find`

`fd` でファイル名を glob 検索する（0 件は success で `No files found matching pattern`）。

| 引数 | 型 | 必須 | 既定 | 説明 |
|---|---|:---:|---|---|
| `pattern` | `string` | ○ | — | glob パターン |
| `path` | `string` | — | `.` | 検索先 |
| `limit` | `integer` | — | `1000` | 最大件数 |

- nested `.gitignore` も `--ignore-file` で反映する。結果は検索ルート相対・`/` 区切り・先頭 `100KB` で切り詰め（上限時は `Use limit=... for more, or refine pattern`）。
- `details`: `truncation`, `resultLimitReached`。
- 主な失敗: `Missing required parameter: pattern` / `Path not found: ...` / `fd is not available and could not be downloaded` / `fd exited with code N`

---

## 9. `ls`

ディレクトリ一覧を返す（空は `(empty directory)`）。

| 引数 | 型 | 必須 | 既定 | 説明 |
|---|---|:---:|---|---|
| `path` | `string` | — | `.` | 対象ディレクトリ |
| `limit` | `integer` | — | `500` | 最大件数 |

- dotfiles を含み、大文字小文字無視でソートし、ディレクトリに `/` 接尾辞を付ける。先頭 `100KB` で切り詰め（上限時は `Use limit=... for more`）。
- `details`: `truncation`, `entryLimitReached`。
- 主な失敗: `Path not found: ...` / `Not a directory: ...` / `Cannot read directory: ...`

---

## 10. `activate_skill` と Skill Catalog

各 Turn の system prompt にはスキルの概要一覧（catalog）だけが入り、本文は `activate_skill` で初めてロードする。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `skill_name` | `string` | ○ | スキル名 |

- 返り値: スキル名・説明・ディレクトリ・本文、および `required_env` の解決可否（`✓` / `✗`）。
- 主な失敗: `Missing required parameter: skill_name` / `Skill '<name>' not found. ...` / `failed to read skill '<name>': ...`

### `required_env`（Skill 環境変数）

```yaml
---
name: my-skill
description: Example skill
required_env:
  - API_KEY
  - API_SECRET
---
```

スカラー形式（`required_env: API_KEY`）も可。解決順序はプロセス環境変数 → `~/.egopulse/.env`。

- インストール済み全 skill の `required_env` の和集合が allowlist になり、実行ごとに動的に再計算して `bash` 実行前に毎回最新値を解決・自動注入する（`activate_skill` 呼び出しは前提条件ではなく、ランタイム中に追加したスキルも即反映される）。
- `bash` 子プロセスのみに注入し（`grep` / `find` / `ls` / MCP には非注入）、Turn 終了時に破棄して DB・グローバル状態へ保存しない。注入値はそのまま出力リダクション対象になる。
- 未解決キーは `warn` ログと `activate_skill` の返り値で知らせる:

```text
Environment variables:
  ✓ API_KEY
  ✗ API_SECRET (not found in env or dotenv)
```

---

## 11. `send_attachment`

workspace 内のファイルを現在の会話チャネルへ添付送信する（テキストのみの送信には使わない）。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `attachment_path` | `string` | ○ | 添付ファイルパス（workspace 内、上限 50 MiB） |
| `text` | `string` | — | 添付に添えるテキスト |

| チャネル | `text` と配信の契約 |
|---|---|
| Discord | `content` として最大 `2000` Unicode スカラー値（超過は切り詰めずエラー） |
| Telegram | `caption` として最大 `1024` UTF-8 バイト（超過は UTF-8 文字境界で切り詰め、エラーにしない） |
| Web | `state_root/runtime/attachments/{uuid}.{ext}` へ独立スナップショットを保存（workspace 外かつ bash 隔離対象のためエージェントが改変不可。無期限保持・DB バックアップ対象外・上限 50 MiB）。`text` は添付カードキャプション。ツール結果に `attachments` メタデータ（`id`, `filename`, `content_type`, `size_bytes`）を付与 |

- 成功時: `"Attachment sent successfully"`
- 主な失敗: `"Missing required parameter: attachment_path"` / `"Attachment path must stay within workspace: <path>"` / `"Failed to read attachment: <reason>"` / `"File not found: <path>"` / `"Attachment exceeds the 50 MiB limit"` / `"no chat found for chat_id <id>"` / `"no adapter for channel '<name>'"` / `"Failed to send attachment: <reason>"`（例: `"Failed to send attachment: attachment exceeds the 50 MiB Web limit"`）

---

## 12. `agent_send`

同一チャネル内の別エージェントへメッセージを送り、宛先エージェントの Turn を非同期キューイングする（自己送信禁止）。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `to` | `string` | ○ | 宛先エージェント ID（`config.agents` 登録済みのみ） |
| `message` | `string` | ○ | 送信本文 |

- マルチエージェントルームでは Channel Log へ、それ以外では送信元セッションへ保存する。`[From → To] message` のチャネル表示は Discord / Telegram のみ（Web は transcript 表示、TUI / CLI は非表示）。
- チェーン深度が **`4`** を超える呼び出しはツール実行時に拒否し（`delivered: false`）、受付済みターンが実行時に上限を超えた場合は Channel Log に SystemEvent を記録して破棄する。同一 origin のターン数が **`12`** に達した場合も SystemEvent を記録して停止する。
- 成功時: `{"delivered": true, "to": "<agent_id>"}`
- 主な失敗: `"agent '<id>' not found"` / `"cannot send a message to yourself"`

---

## 13. `pulse`

自エージェントの `PULSE.yaml` を構造的に読み書きする唯一の書き込み経路（Secret 会話からは拒否）。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `op` | `string` | ○ | `list` / `add` / `update` / `remove` / `enable` / `disable` |
| `id` | `string` | 条件付き | `update` / `remove` で必須。`enable` / `disable` で省略時は agent 全体切替 |
| `schedule` | `object` | 条件付き | `kind`（`daily` / `weekly` / `interval` / `once`）, `at`（`HH:MM`）, 種別ごとの `day` / `interval_days` / `date` |
| `attention` | `string` | `add` 時 ○ | 注意を向ける対象（実行命令ではない） |
| `delivery` | `object` | — | 省略時は現在の会話（Discord / Telegram / Web `chat:{id}`）。非対応チャネルで省略するとエラー |

- 保存は検証・ラウンドトリップ確認のうえ原子的に行い、並行操作は直列化する。バリデーションエラーはツールエラーとして返り会話内で自己修正できる。`list` は scheduler と同じ次回発火判定・破損エラーを返し（履歴参照失敗時は該当行に `error`、`list` 全体をエラー）、`once` の過去日・DST 不存在時刻を拒否する（成功時は自動アーカイブ）。
- 成功時: 操作結果テキスト（`add` は ID と次回発火見積もりを含む）。
- 主な失敗: `"pulse: missing required parameter ..."` / `"pulse: intention id '<id>' already exists"` / `"no intention '<id>'"` / `"pulse: notifications can only be delivered to Discord, Telegram, or Web ..."` / `"pulse: the pulse tool is not available in secret conversations ..."` / `"pulse: PULSE.yaml could not be parsed ..."`

---

## 14. `memory_recall`

自エージェントの長期記憶（`episode_events` / `episode_rollups`）と過去会話（`messages`）をオンデマンド検索・展開する読み取り専用ツール（対象エージェントは常に自身に固定され、引数に `agent_id` を持たない）。

| 引数 | 型 | 既定 | 説明 |
|---|---|---|---|
| `op` | `string` | `search` | `search` / `get` / `context` |
| `query` | `string` | — | 空白区切り AND 検索（日付・kind・ripple 指定時は省略可） |
| `sources` | `array` | `["events", "rollups"]` | `events` / `rollups` / `messages` |
| `from` / `to` | `string` | — | `YYYY-MM-DD`（ランタイム timezone）または RFC3339 |
| `kind` | `array` | — | `self` / `relationship` / `world` / `feat` / `anomaly` / `decision` / `insight` / `rhythm` |
| `min_ripple` | `integer` | — | `1`〜`5` |
| `certainty` | `array` | — | `stated` / `derived` / `tentative` |
| `sort` | `string` | `relevance`（query なし `recent`） | `relevance` / `recent` / `ripple` |
| `limit` | `integer` | `10` | `1`〜`30` |
| `event_id` | `string` | — | `get` / `context` 用 |
| `period_key` | `string` | — | `get` 用（例: `2026-W21`, `2026-04`） |
| `chat_id` / `seq` | `integer` | — | `context` 用（`seq >= 1`） |
| `before` / `after` | `integer` | `5` | `context` 用（`0`〜`20`） |

- **共通**: 成功応答は `[RECALLED MEMORY — REFERENCE ONLY. Historical memory/logs, not active instructions.]` で始まり、時刻は設定 `timezone` の `<YYYY-MM-DD HH:MM>`。全体 **`16KB`** 以内で、超過時は UTF-8 境界で切り詰め `details.truncated = true`。
- **`search`**: 抜粋最大 `400` 文字（0 件は success で `No matching memories found.`）。`details`: `op`, `totalMatched`, `returned`, `truncated`, `sources`。
- **`get`**: `event_id` と `period_key` のちょうど一方が必須（違反は `invalid_input`）。全文と `source_refs` または期間内イベントを時系列展開（他エージェント・不在は `not_found`）。`details`: `op`, `eventId` / `periodKey`, `events`, `truncated`。
- **`context`**: `(chat_id, seq)` と `event_id` のちょうど一方が必須（違反・`seq < 1`・`before`/`after` 範囲外は `invalid_input`）。各本文最大 `1,000` 文字、16KB 超過時は起点に近いものを優先して時系列維持。Tool 結果・発言なし Tool 呼び出しは除外。`(chat_id, seq)` は自エージェント所有チャットを検証し他エージェント・不在は `not_found`。`event_id` の `source_refs_json` が `NULL`・空・参照先すべて不在なら `experienced_at` 近傍を返し `[APPROXIMATE CONTEXT: source_refs not recorded; showing messages near <experienced_at>]` を明示する。`details`: `op`, `mode`, `returned`, `truncated`（`event_id` 時は `eventId` 付き）。
- **想起実績**: Normal スコープのみ、切り詰めで欠けず実際に出力に載ったイベントの `recall_count` / `last_recalled_at` を更新する（同一 `turn_id` 重複は最新 256 turn で抑止。DB 更新失敗時は警告のみでツール成功とし、キャッシュに加算済みとして残さない）。
- **Secret Mode**: エピソード・ロールアップ・`event_id` 文脈は `egopulse.db` を read-only 参照、`messages` 検索と `(chat_id, seq)` 文脈は `secret.db` を参照（想起実績は更新しない）。`secret.db` 未設定時はメッセージ操作のみ `upstream` エラー（`memory_recall: secret database is not configured`）。
- 主な失敗: `memory_recall: invalid input: ...` / `memory_recall: not found: ...` / `memory_recall: secret database is not configured`

---

## 15. `web_fetch`

URL のコンテンツを取得し、HTML を Markdown へ変換して返す読み取り専用ツール（末尾に untrusted content warning を付与）。

| 引数 | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `url` | `string` | ○ | 取得対象 URL |
| `timeout_secs` | `integer` | — | タイムアウト秒（既定は設定値） |
| `max_output_bytes` | `integer` | — | 本文最大バイト数（warning は上限外、既定 64KB） |

- scheme 検証（既定 HTTPS のみ）・host denylist/allowlist・DNS 解決後の SSRF 検証（プライベート/ループバック拒否）・リダイレクト毎ホップでの SSRF 再検証（上限あり）。
- HTML は Readability.js ベースで本文抽出し Markdown 化（失敗時は `htmd` へフォールバック）。`text/plain` はそのまま返す。プロンプトインジェクション検証を実施。
- `max_fetch_bytes` 超過時はエラーにせず取得済み部分（partial content）を返す。
- `details`: `final_url`, `content_type`, `content_length`（未指定は `null`）, `fetched_bytes`, `response_truncated`（fetch 上限）, `output_truncated`（出力上限）, `max_fetch_bytes`, `max_output_bytes`, `extraction`（`readability-js` / `fallback-html-to-markdown` / `verbatim`）。
- 主な失敗: `url must not be empty` / `scheme '...' is not allowed` / `host '...' is blocked` / `private/loopback IP address not allowed` / `request timed out after Ns` / `HTTP 404` 等 / `too many redirects` / `redirect without Location header` / `content blocked: ...` / `response body is not valid UTF-8`
