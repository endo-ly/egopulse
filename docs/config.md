# EgoPulse 設定仕様

全設定フィールドの型・制約・デフォルト値と、解決・反映・秘密参照のリファレンス。

## 目次

1. [基本方針とデフォルトパス](#1-基本方針とデフォルトパス)
2. [完全 YAML 例](#2-完全-yaml-例)
3. [完全フィールドリファレンス](#3-完全フィールドリファレンス)
   - [3.1 グローバル設定](#31-グローバル設定)
   - [3.2 プロバイダー定義（`providers.<id>`）](#32-プロバイダー定義providersid)
   - [3.3 Web チャネル（`channels.web`）](#33-web-チャネルchannelsweb)
   - [3.4 Discord チャネル（`channels.discord`）](#34-discord-チャネルchannelsdiscord)
   - [3.5 Telegram チャネル（`channels.telegram`）](#35-telegram-チャネルchannelstelegram)
   - [3.6 Voice チャネル（`channels.voice`）](#36-voice-チャネルchannelsvoice)
   - [3.7 Sleep Batch 設定（`sleep_batch`）](#37-sleep-batch-設定sleep_batch)
   - [3.8 Pulse 設定（`pulse`）](#38-pulse-設定pulse)
   - [3.9 DB バックアップ設定（`db.backup`）](#39-db-バックアップ設定dbbackup)
   - [3.10 Web Fetch 設定（`web_fetch`）](#310-web-fetch-設定web_fetch)
   - [3.11 エージェント定義（`agents.<id>`）](#311-エージェント定義agentsid)
   - [3.12 Webhook 設定](#312-webhook-設定)
   - [3.13 音声合成（`speech.tts`）](#313-音声合成speechtts)
4. [モデル解決チェーン](#4-モデル解決チェーン)
5. [SecretRef と環境変数オーバーライド](#5-secretref-と環境変数オーバーライド)
6. [プロバイダープリセット](#6-プロバイダープリセット)
7. [セットアップウィザード（`egopulse setup`）](#7-セットアップウィザードegopulse-setup)
8. [設定の反映・再起動要否・秘匿フィールド](#8-設定の反映再起動要否秘匿フィールド)
9. [音声合成の実行契約](#9-音声合成の実行契約)

---

## 1. 基本方針とデフォルトパス

- すべての設定を単一 YAML（`~/.egopulse/egopulse.config.yaml`）に集約する。OpenAI 互換 API を前提とし、`base_url` の切り替えで各プロバイダーに対応する。
- プロバイダー・モデルはエージェント単位（`agents.<id>`）で指定する。Web / Discord / Telegram / Voice は独立した入力面としてセッションを分離する。
- 秘匿値は YAML 上で SecretRef として参照し、実値は `.env` に保存する。外部 API レスポンスは秘密値を返さず、設定有無と参照名だけを返す。
- セットアップウィザードはプロバイダーを 1 つだけ生成する。複数プロバイダーの追加は YAML を直接編集する（既存プロバイダーの編集は WebUI からも行える）。

| 用途 | パス | 備考 |
|---|---|---|
| 設定ファイル | `~/.egopulse/egopulse.config.yaml` | 固定（CLI・環境変数で変更不可） |
| シークレットファイル | `~/.egopulse/.env` | 設定ファイルと同ディレクトリ固定（`state_root` 変更の影響を受けない）。`KEY=VALUE` 形式・権限 `0600` |
| データディレクトリ | `~/.egopulse/runtime/` | DB、socket、attachments 等（`state_root` 配下） |
| ワークスペース | `~/.egopulse/workspace` | エージェント作業領域（`state_root` 配下） |

---

## 2. 完全 YAML 例

```yaml
default_provider: openrouter
default_model: null
default_agent: default
timezone: Asia/Tokyo
log_level: info
max_history_messages: 50
compaction:
  enabled: true
  reserve_tokens: 16384
  keep_recent_tokens: 20000
  model_overrides:
    "openrouter/large-context-model":
      reserve_tokens: 400000

agents:
  default:
    label: Default Agent
    provider: null
    model: null
    reasoning_effort: medium
  alice:
    label: Alice
    provider: openrouter
    model: anthropic/claude-sonnet-4
    reasoning_effort: high
    discord_bot: main
  reviewer:
    label: Reviewer
  lyre:
    label: Lyre
    provider: sakura
    model: preview/Kimi-K2.6
    discord_bot: lyre
    profiles:
      voice:
        provider: openrouter
        model: gpt-4.1-mini
    voice:
      file: lyre.voice.gguf

providers:
  openrouter:
    label: OpenRouter
    base_url: https://openrouter.ai/api/v1
    api_key:
      source: env
      id: OPENROUTER_API_KEY
    default_model: anthropic/claude-sonnet-4
    headers:
      x-client-name: egopulse
    models:
      anthropic/claude-sonnet-4:
        context_window_tokens: 200000
        model_instructions: |
          Prefer concise, action-first responses.
      google/gemini-2.5-pro:
        context_window_tokens: 1048576
        model_instructions_file: prompts/gemini-instructions.md
      openai/gpt-4.1:
        context_window_tokens: 1048576
  ollama:
    label: Ollama (Local)
    base_url: http://127.0.0.1:11434/v1
    api_key: null
    default_model: llama3.2
    models:
      llama3.2: {}
      codellama: {}

channels:
  web:
    enabled: true
    host: 127.0.0.1
    port: 10961
    auth_token:
      source: env
      id: WEB_AUTH_TOKEN
    allowed_origins:
      - http://localhost:3000

  discord:
    enabled: true
    bots:
      main:
        token:
          source: env
          id: DISCORD_BOT_TOKEN
      lyre:
        token:
          source: env
          id: DISCORD_BOT_TOKEN_LYRE
    channels:
      "1234567890123456789": {}
      "9876547890123456789":
        require_mention: true
        agents: [alice, reviewer]
        multi_agent: true
        secret: true
        tool_progress: true

  telegram:
    enabled: false
    telegram_bots:
      default:
        token:
          source: env
          id: TELEGRAM_BOT_TOKEN
    telegram_channels:
      "-1001234567890": {}
      "-1009876543210":
        require_mention: true
        agents: [alice, reviewer]
        multi_agent: true
        secret: true

  voice:
    enabled: true
    auth_token:
      source: env
      id: EGOPULSE_VOICE_AUTH_TOKEN
    default_surface: stackchan
    default_session: main
    allowed_surfaces:
      - stackchan

sleep_batch:
  enabled: true
  provider: openrouter
  model: openai/gpt-4o-mini
  reasoning_effort: high
  schedule: "04:00"
  agents:
    - default
    - sub-agent
  retry:
    max_attempts: 3
    interval_minutes: 5

pulse:
  tick_interval: "1h"

db:
  backup:
    enabled: true
    interval_days: 7
    time: "03:00"
    max_generations: 12

web_fetch:
  allowed_schemes:
    - https
  timeout_secs: 15
  max_fetch_bytes: 524288
  max_output_bytes: 65536
  allow_private_ips: false
  denylist: []
  allowlist: []
  content_validation:
    enabled: true
    strict_mode: false
    max_scan_bytes: 65536

speech:
  tts:
    default_provider: irodori_local
    providers:
      irodori_local:
        kind: worker
        command: [irodori-cpu, worker, --model, /path/to/model.gguf]
```

---

## 3. 完全フィールドリファレンス

### 3.1 グローバル設定

| フィールド | 型 | 必須 | デフォルト | 説明 |
|---|---|:---:|---|---|
| `default_provider` | `string` | ○ | なし | `providers` マップのキーを参照 |
| `default_model` | `string \| null` | — | `null` | プロバイダーの `default_model` をグローバルに上書き |
| `default_agent` | `string` | — | `"default"` | `agents` マップのキーを参照 |
| `state_root` | `string` | — | `~/.egopulse` | 状態ディレクトリ（絶対パスのみ）。Runtime と TUI はここから Local API ソケットを解決 |
| `timezone` | `string` | — | `"UTC"` | IANA タイムゾーン（例: `Asia/Tokyo`）。Sleep / Pulse / バックアップ / 会話時刻で使用 |
| `log_level` | `"info" \| "debug" \| "warn" \| "error"` | — | `"info"` | ログ出力レベル |
| `max_history_messages` | `usize` | — | `50` | セッション復元時のフォールバック取得件数 |
| `compaction.enabled` | `bool` | — | `true` | 自動 compaction の有効化（`false` でも手動 `/compact` は実行可能） |
| `compaction.reserve_tokens` | `usize` | — | `16384` | 出力・tool schema・安全マージン用に確保する token 数（0 以上。context window 以上でもエラーにせず使用可能量 0 扱い） |
| `compaction.keep_recent_tokens` | `usize` | — | `20000` | 原文のまま保持する直近履歴の下限 token 数（0 以上） |
| `compaction.model_overrides` | `map` | — | `{}` | `provider/model` 完全一致で `reserve_tokens` / `keep_recent_tokens` を個別上書き（`enabled` は全体設定を使用） |

### 3.2 プロバイダー定義（`providers.<id>`）

| フィールド | 型 | 必須 | 説明 |
|---|---|:---:|---|
| `label` | `string` | 推奨 | UI 上の表示名 |
| `base_url` | `string` | ○ | OpenAI 互換 API エンドポイント URL |
| `api_key` | `string \| SecretRef \| null` | 条件付き | `localhost` 系・`openai-codex` では不要。SecretRef 可 |
| `default_model` | `string` | ○ | このプロバイダーのデフォルトモデル |
| `models` | `map<string, ModelConfig>` | — | モデル一覧とメタデータ |
| `headers` | `map<string, string \| null>` | — | 追加 HTTP ヘッダ（小文字正規化、既定ヘッダより優先、SecretRef 不可）。`null`（空欄）は会話ごとの自動識別子 |

#### `ModelConfig`

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `context_window_tokens` | `usize` | カタログ → `128000` | コンテキスト上限（明示設定が最優先） |
| `max_output_tokens` | `usize` | カタログ → `16384` | 最大出力トークン（context window に収まるようリクエスト時に切り下げ。打ち切り判定は本値を基準にする） |
| `model_instructions` | `string` | なし | インラインのモデル固有指示（`<model-instructions>` として注入）。`model_instructions_file` と排他 |
| `model_instructions_file` | `string` | なし | モデル固有指示ファイル（相対パスは設定ファイル基準）。`model_instructions` と排他 |

- **メタデータ解決順**: 明示設定 → 同梱モデルカタログ（`provider/model` 完全一致。プロバイダー ID の別名を吸収し、ルーティングモデルや提供終了モデルは未登録扱い）→ 未知モデル既定値（`128000` / `16384`）。
- **出力上限**: 接続先の API 形式に合わせて上限パラメータを自動選択する（公式 OpenAI / Azure は `max_completion_tokens`、その他 OpenAI 互換は `max_tokens`、Responses API は `max_output_tokens`）。
- **DeepSeek thinking 履歴**: `provider` または `model` に `deepseek` を含むか `base_url` ホストが `deepseek.com` 配下の場合、assistant 応答の `reasoning_content` を保持して次回履歴へ送る。
- **値なしヘッダ（`null`）**: インストール・スコープ・会話の組み合わせごとの UUID を自動付与し、ルーティング・キャッシュ割り当てを会話単位へ分散する（再起動をまたいでも同じ値）。空応答（有効な tool call も可視本文もなし）を返したときに新しい値へ切り替わる（リテラル値は不変）。会話を持たない Sleep はエージェント単位、単発 CLI はプロセス単位。

```yaml
providers:
  opencode-go:
    base_url: https://opencode.ai/inference/go/openai/v1
    api_key: { source: env, id: OPENCODE_GO_API_KEY }
    default_model: glm-5.3
    headers:
      x-opencode-session:     # 会話ごとに自動生成（保存時は null）
      x-client-name: egopulse # 固定値
```

### 3.3 Web チャネル（`channels.web`）

| フィールド | 型 | 必須 | デフォルト | 説明 |
|---|---|:---:|---|---|
| `enabled` | `bool` | — | `false` | Web UI の有効化 |
| `host` | `string` | — | `"127.0.0.1"` | バインドホスト |
| `port` | `u16` | — | `10961` | バインドポート |
| `auth_token` | `string \| SecretRef` | 有効時 ○ | なし | Web 認証トークン（SecretRef 可） |
| `allowed_origins` | `[string]` | — | `[]` | WebSocket CORS 許可オリジン |

### 3.4 Discord チャネル（`channels.discord`）

| フィールド | 型 | 必須 | デフォルト | 説明 |
|---|---|:---:|---|---|
| `enabled` | `bool` | — | `false` | Discord Bot の有効化 |
| `bots` | `map<BotId, {token}>` | 有効時 ○ | なし | Bot 定義（有効時は 1 件以上必須）。`token` は SecretRef 可 |
| `channels` | `map<u64, DiscordChannelConfig>` | — | なし | 許可チャンネル（キー存在 = 許可、Bot 横断で共有） |

Single-Agent チャネルでは `agents[0]` に紐づく Bot だけが受信し、`agents[1..]` の Bot や別 Bot は応答しない。

| `DiscordChannelConfig` | 型 | デフォルト | 説明 |
|---|---|---|---|
| `require_mention` | `bool` | `false` | `true` のとき @mention 必須 |
| `agents` | `[string]` | `[]`（正規化後 `[default_agent]`） | 使用するエージェント ID リスト |
| `multi_agent` | `bool` | `false` | `true` で複数エージェント応答（`agents` に 2 件以上必要） |
| `secret` | `bool` | `false` | `true` で `secret.db` へ物理隔離（Sleep / Pulse 非参照。Web / TUI 未対応） |
| `tool_progress` | `bool` | `false` | `true` で 5 秒超ターンに編集式のツール進捗を投稿 |

### 3.5 Telegram チャネル（`channels.telegram`）

> Discord が `bots` / `channels` なのに対し、Telegram は `telegram_bots` / `telegram_channels` とプレフィックス付きで非対称。

| フィールド | 型 | 必須 | デフォルト | 説明 |
|---|---|:---:|---|---|
| `enabled` | `bool` | — | `false` | Telegram Bot の有効化 |
| `telegram_bots` | `map<BotId, {token}>` | 有効時 ○ | なし | Bot 定義（有効時は必須）。`token` は SecretRef 可 |
| `telegram_channels` | `map<i64, TelegramChatConfig>` | — | なし | 許可チャット（キー存在 = 許可） |

`TelegramChatConfig` の各フィールド（`require_mention` / `agents` / `multi_agent` / `secret` / `tool_progress`）は Discord（§3.4）と同定義。

### 3.6 Voice チャネル（`channels.voice`）

| フィールド | 型 | 必須 | デフォルト | 説明 |
|---|---|:---:|---|---|
| `enabled` | `bool` | — | `false` | Voice API（`POST /api/voice/turn`）の有効化 |
| `auth_token` | `string \| SecretRef` | 有効時 ○ | なし | Voice 専用 Bearer token（Web token と共有不可） |
| `default_surface` | `string` | — | `"voice"` | `surface` 省略時の値 |
| `default_session` | `string` | — | `"main"` | `session_key` 省略時の値 |
| `allowed_surfaces` | `[string]` | — | `[]` | 空は全許可、非空は列挙された surface のみ許可 |

起動時検証: `enabled: true` のときに `auth_token` が未設定・空、または `channels.web.enabled: false` の場合は起動エラー。`channels.web.auth_token` へのフォールバックはない。

### 3.7 Sleep Batch 設定（`sleep_batch`）

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `sleep_batch.enabled` | `bool` | `false` | Sleep Batch の有効化 |
| `sleep_batch.provider` | `string \| null` | `null` | 専用プロバイダー（`null` は `default_provider`） |
| `sleep_batch.model` | `string \| null` | `null` | 専用モデル（`null` は `default_model` → provider 既定値） |
| `sleep_batch.reasoning_effort` | `string \| null` | `null` | 推論量（そのまま API の `reasoning_effort` / `reasoning.effort` へ渡す） |
| `sleep_batch.schedule` | `string \| null` | `null` | 自動実行時刻（`HH:MM`、`enabled: true` 時は必須） |
| `sleep_batch.agents` | `list \| null` | `null` | 対象エージェント（`null` は全 agent、空配列は実行なし） |
| `sleep_batch.retry.max_attempts` | `uint` | `3` | run 全体失敗時の最大試行回数（初回含む、1 以上） |
| `sleep_batch.retry.interval_minutes` | `uint` | `5` | 再試行間隔（分） |

### 3.8 Pulse 設定（`pulse`）

Pulse の有効・無効はエージェントごとの `agents/{agent_id}/PULSE.yaml`（`enabled`）で制御する。

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `pulse.tick_interval` | `string` | `"1m"` | due scan の基本周期（例: `30s`, `5m`, `1h`, `1h30m`）。`once` の次回発火が周期内ならその時刻に起床する |

### 3.9 DB バックアップ設定（`db.backup`）

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `db.backup.enabled` | `bool` | `true` | `false` で起動時・定期ともに停止 |
| `db.backup.interval_days` | `u32` | `7` | 定期バックアップ間隔（日、1 以上） |
| `db.backup.time` | `string` | `"03:00"` | 実行時刻（`HH:MM`、`Config.timezone` 解釈） |
| `db.backup.max_generations` | `u32` | `12` | 保持世代数（1 以上。超過分は古い順に削除） |

起動時バックアップは既存 DB がある場合のみマイグレーション前に 1 回実行する。

### 3.10 Web Fetch 設定（`web_fetch`）

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `web_fetch.allowed_schemes` | `[string]` | `["https"]` | 許可する URL scheme |
| `web_fetch.timeout_secs` | `u64` | `15` | タイムアウト秒 |
| `web_fetch.max_fetch_bytes` | `usize` | `524288` | 最大フェッチサイズ（超過時は取得済み部分を返す） |
| `web_fetch.max_output_bytes` | `usize` | `65536` | HTML 処理後本文の最大バイト数（warning は上限外） |
| `web_fetch.allow_private_ips` | `bool` | `false` | プライベート / ループバック IP 許可 |
| `web_fetch.denylist` | `[string]` | `[]` | ブロックするホスト（`*.prefix` 対応） |
| `web_fetch.allowlist` | `[string]` | `[]` | 許可ホスト（空で全許可） |
| `web_fetch.content_validation.enabled` | `bool` | `true` | コンテンツ検証の有効化 |
| `web_fetch.content_validation.strict_mode` | `bool` | `false` | 低信頼度ヒットでもブロック |
| `web_fetch.content_validation.max_scan_bytes` | `usize` | `65536` | インジェクションスキャン上限バイト |

### 3.11 エージェント定義（`agents.<id>`）

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `label` | `string` | エージェント ID | UI 上の表示名 |
| `provider` | `string \| null` | `null` | エージェント固有プロバイダー |
| `model` | `string \| null` | `null` | エージェント固有モデル |
| `reasoning_effort` | `string \| null` | `null` | 推論量（`profiles` の切り替えとは独立して Agent から解決） |
| `discord_bot` | `string \| null` | `null` | 紐づく Discord Bot ID |
| `telegram_bot` | `string \| null` | `null` | 紐づく Telegram Bot ID |
| `mcp_servers` | `[string] \| null` | `null` | 公開する MCP server 名（`null` は全許可、`[]` は MCP tool なし。Turn 開始時のスナップショットで判定） |
| `profiles` | `map<channel, {provider, model}>` | `{}` | チャネル別オーバーライド |
| `voice` | `{file \| preset, provider} \| null` | `null` | エージェントの声（[§3.13](#313-音声合成speechtts)） |

### 3.12 Webhook 設定

Webhook は会話チャネルではなく、外部イベントを target channel 上の Turn へ投入する trigger 設定。

```yaml
webhooks:
  receivers:
    egograph:
      token: { source: env, id: EGOPULSE_WEBHOOK_EGOGRAPH_TOKEN }
      target:
        channel: discord
        thread: "1234567890123456789"
        agent: default
```

| フィールド | 型 | 必須 | デフォルト | 説明 |
|---|---|:---:|---|---|
| `token` | `string \| SecretRef` | ○ | なし | receiver 専用 Bearer token |
| `target.channel` | `string` | ○ | なし | 稼働中の `discord` / `telegram` / `web`（`voice` は不可） |
| `target.thread` | `string` | 条件付き | なし | 非 Web では必須。Web の空値は `main` |
| `target.agent` | `string` | — | `default_agent` | 行動するエージェント ID |

Discord / Telegram target の `target.thread` は、対応する `channels.discord.channels` / `channels.telegram.telegram_channels` の登録エントリへ解決できる必要がある（未登録・不正値は `400 invalid_target_scope` で拒否し、`Normal` へ降格しない）。解決できたチャネルの `secret` 値でスコープを決める（Web は常に `Normal`）。

### 3.13 音声合成（`speech.tts`）

エージェントのテキスト読み上げ（Web UI のメッセージ再生と [`speak` ツール](./tools.md#16-speak)）の設定。`speech.tts` がなければ読み上げは無効。`channels.voice`（[§3.6](#36-voice-チャネルchannelsvoice)）とは独立している。

```yaml
speech:
  tts:
    default_provider: irodori_local
    max_concurrency: 1
    max_chunk_chars: 220
    cache_max_bytes: 536870912
    providers:
      irodori_local:            # 常駐プロセス
        kind: worker
        command: [irodori-cpu, worker, --model, /path/to/model.gguf, --decoder, /path/to/decoder.gguf]
        idle_timeout_secs: 300
        timeout_secs: 60
        options: {}
      cli_tts:                  # チャンクごとに起動するコマンド
        kind: command
        command: [irodori-cpu, say, --model, /path/to/model.gguf, --voice, "{voice_file}", --output, "{output_file}"]
      openai_compat:            # OpenAI 互換 HTTP API
        kind: openai_speech
        base_url: http://127.0.0.1:8080/v1
        model: tts-1
        api_key: { source: env, id: TTS_API_KEY }   # 認証不要なサーバーでは省略
        response_format: wav

agents:
  lyre:
    label: Lyre
    voice:
      file: lyre.voice.gguf     # agents/lyre/voice/lyre.voice.gguf
  alice:
    label: Alice
    voice:
      preset: alloy             # プロバイダーの声の名前
      provider: openai_compat   # 省略時は default_provider
```

#### 全体設定

| フィールド | 型 | デフォルト | 検証 | 説明 |
|---|---|---|---|---|
| `default_provider` | `string \| null` | `null` | `providers` に存在する ID | `voice.provider` を持たない声が使うプロバイダー |
| `max_concurrency` | `usize` | `1` | 1〜32 | 全プロバイダー合計の同時合成数 |
| `max_chunk_chars` | `usize` | `220` | 20〜2000 | 1 回に合成する最大文字数 |
| `cache_max_bytes` | `u64` | `536870912`（512 MiB） | 1048576（1 MiB）以上 | 音声キャッシュの上限（[§9.5](#95-音声キャッシュ)） |
| `providers` | `map<id, Provider>` | `{}` | — | プロバイダー定義。ID は小文字へ正規化 |

#### プロバイダー定義（`providers.<id>`）

| フィールド | 対象 `kind` | デフォルト | 検証・説明 |
|---|---|---|---|
| `kind` | 全種（必須） | なし | `command` / `worker` / `openai_speech` |
| `command` | `command` / `worker` | なし | 実行ファイルと引数の配列。先頭要素は必須 |
| `idle_timeout_secs` | `worker` | `300` | 1 以上。無通信のワーカーを停止するまでの秒数 |
| `base_url` | `openai_speech` | なし | `http` / `https` の URL（`/v1` まで含める） |
| `model` | `openai_speech` | なし | 空でない文字列 |
| `api_key` | `openai_speech` | なし | SecretRef・平文・`${VAR_NAME}` 形式（[§5](#5-secretref-と環境変数オーバーライド)） |
| `response_format` | `openai_speech` | `wav` | `mp3` / `wav` / `ogg` / `oga` / `opus` / `m4a` / `aac` / `flac` / `webm` |
| `timeout_secs` | 全種 | `60` | 1 以上。1 チャンクの合成の上限秒数 |
| `options` | 全種 | `{}` | エンジン固有パラメータ。`worker` と `openai_speech` に渡し、`command` には渡さない |

`command` と `options` は設定 API・YAML 表示でそのまま返るため、秘密値を書かない（`openai_speech` の認証は `api_key` を使う）。

#### エージェントの声（`agents.<id>.voice`）

| フィールド | 型 | 説明 |
|---|---|---|
| `file` | `string` | `<state_root>/agents/<agent_id>/voice/` に置く声ファイルの名前 |
| `preset` | `string` | プロバイダーが持つ声の名前 |
| `provider` | `string \| null` | 使用するプロバイダー。省略時は `default_provider` |

- `file` と `preset` はちょうど一方を指定する。
- `file` はファイル名だけを指定する（`/`・`\`・`..`・先頭の `.` は不可）。ファイルの有無は設定読み込みでは検査せず、合成時にエラーになる（`openai_speech` は名前だけを使うためファイル不要）。
- `voice.provider` も `default_provider` もないエージェントは声を持たない扱いになり、再生ボタンと `speak` ツールが提示されない。
- 声ファイルはファイル操作ツールから書き込めない（[security.md §2](./security.md#2-事前検査)）。利用者が直接配置する。

---

## 4. モデル解決チェーン

プロバイダーとモデルは、それぞれ独立して次の優先順位で解決する。

```text
モデル:       agent.profiles[channel].model  → agent.model    → config.default_model    → provider.default_model
プロバイダー: agent.profiles[channel].provider → agent.provider → config.default_provider
```

- `agent.provider` だけを設定しても、そのプロバイダーの `default_model` は自動適用されない（`model` もチェーンで独立解決）。
- `/provider`・`/model` の既定更新対象は現在のエージェント（`agents.<id>`）。チャネル別設定には `--scope` を明示する。
- `reasoning_effort` はモデル解決チェーンとは独立し、Agent の設定値をそのまま使う（省略時は API 既定動作）。

---

## 5. SecretRef と環境変数オーバーライド

秘匿フィールド（`api_key`, `auth_token`, `bot_token`, webhook `token`）は平文の代わりに SecretRef オブジェクトで参照できる。`speech.tts.providers.<id>.api_key` は文字列 `"${VAR_NAME}"` も `source: env` の参照として扱う。

| `source` | フィールド | 解決順序 / 挙動 |
|---|---|---|
| `env` | `id: VAR_NAME` | プロセス環境変数 → `~/.egopulse/.env` |
| `exec` | `command: "cmd"` | コマンドを実行し stdout を取得（10 秒タイムアウト） |

```yaml
providers:
  openai:
    api_key: { source: env, id: OPENAI_API_KEY }
channels:
  discord:
    bots:
      main:
        token: { source: exec, command: "pass show discord/bot_token" }
```

- 解決元は保持される。`.env` に書き込むのは `.env` 由来または新規保存の値だけで、プロセス環境変数由来の値は EgoPulse の管理外として扱う。
- 同じ `env` の `id` を複数 SecretRef が参照する場合、解決値は一致していなければならない（不一致での保存は `config_secret_conflict` で拒否）。WebUI で共有参照の API key を置換すると、その provider 専用の参照名へ切り替わる。

**環境変数名の規約**: プロバイダーは `{PROVIDER_ID}_API_KEY`（プロセス環境変数で上書き済みの場合、WebUI 新規保存は `EGOPULSE_{PROVIDER_ID}_API_KEY`）、TTS プロバイダーは `TTS_{PROVIDER_ID}_API_KEY`、Web は `WEB_AUTH_TOKEN`、Voice は任意の SecretRef ID（推奨 `EGOPULSE_VOICE_AUTH_TOKEN`）、Discord は `DISCORD_BOT_TOKEN`、Telegram は `TELEGRAM_BOT_TOKEN`。

### 環境変数オーバーライド

YAML / SecretRef 解決結果より優先されるプロセス環境変数。

| 環境変数 | 対象フィールド | 型 |
|---|---|---|
| `LOG_LEVEL` | `log_level` | `string` |
| `WEB_HOST` | `channels.web.host` | `string` |
| `WEB_PORT` | `channels.web.port` | `u16` |
| `WEB_ENABLED` | `channels.web.enabled` | `bool` |
| `WEB_AUTH_TOKEN` | `channels.web.auth_token` | `string` |
| `WEB_ALLOWED_ORIGINS` | `channels.web.allowed_origins` | `string`（カンマ区切り） |

Discord / Telegram Bot トークンは SecretRef（`source: env`）経由で解決し、直接オーバーライドは非対応。

---

## 6. プロバイダープリセット

セットアップウィザードで選択できるプリセット一覧（選択時に `base_url` と推奨 `default_model` を自動入力）。

| ID | サービス | `base_url` |
|---|---|---|
| `openai` | OpenAI | `https://api.openai.com/v1` |
| `openai-codex` | OpenAI Codex (OAuth) | `https://chatgpt.com/backend-api/codex` |
| `openrouter` | OpenRouter | `https://openrouter.ai/api/v1` |
| `ollama` | Ollama (local) | `http://127.0.0.1:11434/v1` |
| `google` | Google AI | `https://generativelanguage.googleapis.com/v1beta/openai` |
| `aliyun-bailian` | Alibaba Cloud Bailian | `https://coding.dashscope.aliyuncs.com/v1` |
| `alibaba` | Alibaba Cloud (Qwen / DashScope) | `https://dashscope.aliyuncs.com/compatible-mode/v1` |
| `qwen-portal` | Qwen Portal (OAuth) | `https://portal.qwen.ai/v1` |
| `deepseek` | DeepSeek | `https://api.deepseek.com/v1` |
| `synthetic` | Synthetic | `https://api.synthetic.new/openai/v1` |
| `chutes` | Chutes | `https://llm.chutes.ai/v1` |
| `moonshot` | Moonshot AI | `https://api.moonshot.cn/v1` |
| `mistral` | Mistral AI | `https://api.mistral.ai/v1` |
| `azure` | Microsoft Azure AI | `https://YOUR-RESOURCE.openai.azure.com/openai/deployments/YOUR-DEPLOYMENT` |
| `bedrock` | Amazon AWS Bedrock | `https://bedrock-runtime.YOUR-REGION.amazonaws.com/openai/v1` |
| `zhipu` | Zhipu AI (GLM / Z.AI) | `https://open.bigmodel.cn/api/paas/v4` |
| `zai` | Z.AI Coding | `https://api.z.ai/api/coding/paas/v4` |
| `minimax` | MiniMax | `https://api.minimax.io/v1` |
| `cohere` | Cohere | `https://api.cohere.ai/compatibility/v1` |
| `tencent` | Tencent AI Lab | `https://api.hunyuan.cloud.tencent.com/v1` |
| `xai` | xAI (Grok) | `https://api.x.ai/v1` |
| `nvidia` | NVIDIA NIM | `https://integrate.api.nvidia.com/v1` |
| `huggingface` | Hugging Face | `https://router.huggingface.co/v1` |
| `together` | Together AI | `https://api.together.xyz/v1` |
| `local` | Local OpenAI-compatible | `http://127.0.0.1:1234/v1` |
| `lmstudio` | LM Studio (local) | `http://127.0.0.1:1234/v1` |
| `custom` | Custom | ユーザー入力 |

---

## 7. セットアップウィザード（`egopulse setup`）

対話型で最小限の設定を収集し、保存前にバックアップを取って YAML と `.env` を書き出す。秘密入力（API key / Bot Token）のみ非表示入力になる。

| 順 | 項目 | 入力・既定値 | 既存設定の再実行時（prefill） |
|---|---|---|---|
| Q1 | Agent Label | text（空時は `"Default"`）。ID は表示名から自動生成 | `agents.<default_agent>.label` |
| Q2 | Provider | 27 プリセット + `Custom`（`Custom` 時のみ `base_url` を追加入力） | `default_provider`（非一致は `Custom`） |
| Q3 | Model | preset は select（`Custom model...` で自由入力可）、`Custom` は text | `providers.<id>.default_model` |
| Q4 | API Key | password（非 localhost の空欄時は確認プロンプト） | YAML 上で平文文字列の場合のみ |
| Q5 | Web Channel | confirm（既定 `yes`）。`auth_token` は未設定時のみ自動生成・非表示 | `channels.web.enabled` |
| Q6 | Discord | confirm（既定 `no`、`yes` のみ Bot Token を入力・空は拒否） | `channels.discord.enabled` |
| Q7 | Telegram | confirm（既定 `no`、`yes` のみ Bot Token を入力・空は拒否） | `channels.telegram.enabled` |

- 確認画面で `no` を選ぶと「最初からやり直す / 中止 / そのまま保存」を選べる。
- 既存 YAML がパース不能な場合は警告後に空の既定値で続行するか確認する。質問しない既存設定は上書きされず、無効にしたチャネルの設定も `enabled: false` で残る。

---

## 8. 設定の反映・再起動要否・秘匿フィールド

### 更新インターフェース

| インターフェース | 対象 |
|---|---|
| YAML 手動編集 | 全フィールド（再起動必須変更を伴うファイル監視リロードは拒否） |
| `egopulse setup` | Agent / Provider / Model / Web / Discord / Telegram 初期設定 |
| WebUI（`/api/config`） | General / Agent / Provider / Speech / Sleep / Pulse の再起動不要フィールド（`expected_fingerprint` 不一致は `409 Conflict`） |
| スラッシュコマンド（`/provider`, `/model`） | プロバイダー・モデル |

- YAML と `.env` の保存世代が一致しない場合は、混在防止のため読み込みを拒否する。
- 検証・永続化に失敗した編集、および一時的なファイル欠損時は、現在有効なスナップショットを保持する。
- 各 Turn は開始時の設定世代を完了まで固定して使う。再起動時に設定が変わっていた未完了の Turn は、安全な再開条件を満たさないため失敗扱いになる。

### 再起動要否

| 区分 | フィールド | 反映範囲 / 理由 |
|---|---|---|
| 再起動不要 | `default_provider` / `default_model` / `default_agent`、`agents.<id>.*`、`providers.<id>.*`、`timezone`、`compaction.*`、`max_history_messages`、`models.<model>.*`、`sleep_batch.*`、`pulse.*`、`speech.*`、`channels.web.auth_token` / `allowed_origins`、`channels.voice.auth_token` / `default_surface` / `default_session` / `allowed_surfaces`、`channels.discord.channels`、`channels.telegram.telegram_channels`、`webhooks.receivers.*` | 新しい Turn または次回のスケジューラ周期から反映 |
| 再起動必要 | `log_level`、`web_fetch.*`、`db.backup.*`、`state_root` / secret DB 要否、`channels.web.enabled` / `host` / `port`、`channels.discord.enabled` / `bots`、`channels.telegram.enabled` / `telegram_bots`、`channels.voice.enabled` | リスナー・Bot 接続・ロガー・永続化境界の構築を伴うため実行中変更を拒否 |

### 秘匿フィールド

以下は API レスポンスで値を返さない（秘密の状態 `{kind, ref, origin, configured}`、`providers.<id>.headers.*` はヘッダ名のみ返す。`exec` SecretRef のコマンドも非公開）。

- `providers.<id>.api_key`
- `providers.<id>.headers.*`
- `speech.tts.providers.<id>.api_key`
- `channels.web.auth_token`
- `channels.voice.auth_token`
- `channels.discord.bots.<bot_id>.token`
- `channels.telegram.telegram_bots.<bot_id>.token`
- `webhooks.receivers.<id>.token`

### 3 つのバージョン概念

| 概念 | 出典 | 役割 |
|---|---|---|
| DB schema version | `db_meta.schema_version` | SQLite スキーマ版数（未対応版は起動拒否） |
| Config revision | 設定スナップショットの `revision` | 成功した設定交換ごとに進む世代番号 |
| Local API protocol version | WS handshake の `protocol` | TUI ↔ Runtime 接続版数（不一致時は拒否） |

---

## 9. 音声合成の実行契約

合成エンジンと EgoPulse の間の入出力仕様。設定項目は [§3.13](#313-音声合成speechtts)。

### 9.1 共通の処理

読み上げ対象のテキストから、コードブロック・表・画像・URL を除き、リンクは表示文字列だけを残し、見出し・引用・箇条書き・強調などの記号を外す。空行で区切られた段落ごとに文単位で `max_chunk_chars` 以下のチャンクへまとめ（長すぎる文は読点などで、それでも超える場合は文字数で分割）、チャンクごとに合成する。何も残らないテキストは読み上げできない。

- 合成結果は 1 チャンク 50 MiB が上限で、空の出力はエラー。
- `command` / `worker` のプロセスは隔離されず、Runtime の環境変数を引き継ぐ。タイムアウトやキャンセル時はプロセスグループごと強制終了する。
- `speech.tts` の変更は再起動なしで次の読み上げ要求から反映する。このときプロバイダーを作り直し、旧ワーカーを強制終了する（旧ワーカーで実行中の合成は失敗する）。

### 9.2 `command` プロバイダー

チャンクごとに `command` をシェルを介さず起動する。引数内の次のプレースホルダーを置換する（`--output={output_file}` のような引数の一部でもよい）。

| プレースホルダー | 置換後 |
|---|---|
| `{voice_file}` | 声ファイルの絶対パス。`preset` の声ではエラー |
| `{voice}` | 声ファイルの絶対パス、または `preset` 名 |
| `{output_file}` | 出力先の一時ファイルパス（拡張子 `.wav`） |
| `{text}` | チャンクのテキスト |

- **テキスト入力**: `{text}` を含まない場合、テキストは UTF-8 で標準入力へ書き込んで閉じる。通常はこちらを使う。
- **`{text}` を引数にする場合**: `-` で始まる本文がオプションと解釈されないよう、`--` の後ろに置く。引数の本文はプロセス一覧に表示される。
- **音声出力**: `{output_file}` を含む場合はそのファイルを読み、含まない場合は標準出力を読む。
- **形式**: 出力の先頭バイトで WAV / MP3 / Ogg / FLAC / AAC を判定し、判定できなければエラー。
- **失敗**: 非 0 終了はエラーとし、標準エラー出力の末尾 4 KiB を理由に含める。

### 9.3 `worker` プロバイダー

`command` を最初の合成時に起動して常駐させ、標準入出力の JSON Lines（1 行 1 メッセージ）で通信する。リクエストは 1 件ずつ送り、応答を受け取るまで次を送らない。

リクエスト（標準入力）:

```json
{"text":"こんにちは。","voice":"/home/user/.egopulse/agents/lyre/voice/lyre.voice.gguf","output":"/tmp/egopulse-tts-AbC123.wav","options":{}}
```

| フィールド | 内容 |
|---|---|
| `text` | チャンクのテキスト |
| `voice` | 声ファイルの絶対パス、または `preset` 名 |
| `output` | 音声を書き出す先。空の一時ファイル（拡張子 `.wav`）が作成済み |
| `options` | プロバイダー定義の `options` |

応答（標準出力）:

```json
{"ok":true,"path":"/tmp/egopulse-tts-AbC123.wav","mime_type":"audio/wav"}
{"ok":false,"error":"voice model could not be loaded"}
```

| フィールド | 必須 | 内容 |
|---|:---:|---|
| `ok` | ○ | 合成の成否 |
| `path` | — | 書き出し先。指定する場合はリクエストの `output` と同じファイルに限る（他のパスは拒否） |
| `mime_type` | — | `audio/mpeg` / `audio/wav` / `audio/ogg` / `audio/mp4` / `audio/aac` / `audio/flac` / `audio/webm`。内容から判定した形式と矛盾するとエラー。`audio/mp4` と `audio/webm` は内容から判定できないため指定が必要 |
| `error` | — | 失敗理由（先頭 256 文字を使用） |

- 音声は必ず `output` のファイルへ書く。シンボリックリンクに置き換えた場合は読み取らない。
- 応答は改行で終わる UTF-8 の 1 行とする。リクエストと応答はそれぞれ 1 行 64 KiB まで。
- 標準出力には応答以外を書かない。ログは標準エラー出力へ書く（`debug` ログに記録される）。
- `ok: false` はワーカーを維持する。不正な応答（JSON でない・2 行以上・上限超過・`path` の不一致など）、EOF、タイムアウト、キャンセルではワーカーを強制終了し、次の合成で起動し直す。
- `timeout_secs` はリクエスト送信から応答までに適用し、順番待ちは含まない。
- `idle_timeout_secs` の間リクエストがないワーカーと、Runtime 停止時のワーカーは強制終了する（終了通知は送らない）。

### 9.4 `openai_speech` プロバイダー

`POST {base_url}/audio/speech` へ JSON を送り、応答本文を音声として受け取る。`api_key` があれば `Authorization: Bearer` で送る。

| 本文のキー | 値 |
|---|---|
| `model` | 設定の `model` |
| `input` | チャンクのテキスト |
| `voice` | `preset` 名。`file` 指定時はファイル名から最後の拡張子を除いた名前（`lyre.voice.gguf` → `lyre.voice`） |
| `response_format` | 設定の `response_format` |
| その他 | `options` の各キー（上記 4 キーは上書きできない） |

2xx 以外の応答と、`Content-Type` が JSON または `text/*` の応答はエラー。形式は本文の先頭バイトで判定し、判定できなければ `response_format` とみなす。

### 9.5 音声キャッシュ

- 合成したチャンクは `<state_root>/runtime/assets/audio/` に保存し（ディレクトリ `0700`、ファイル `0600`）、同じ内容の合成には再利用する。
- キーはプロバイダー ID と定義（`kind`・`command`、または `base_url`・`model`・`response_format`）、声（ファイルの内容、`preset` 名。`openai_speech` の `file` は名前）、テキスト、`options` で決まる。`api_key` とタイムアウトの変更ではキャッシュを保つ。
- 合計が `cache_max_bytes` を超えると、最後に使ったのが古いものから削除する（書き込んだ直後の 1 件は残す）。
- Secret スコープの会話の合成はキャッシュを読み書きせず、ディスクに残さない。
- 同じチャンクへの同時要求は 1 回の合成を共有し、待つ側がいなくなった合成は中止する。
