# EgoPulse コマンド仕様

`egopulse` CLI サブコマンドとチャットスラッシュコマンドのリファレンス。

## 目次

1. [CLI サブコマンド](#1-cli-サブコマンド)
   - [1.1 コマンド一覧](#11-コマンド一覧)
   - [1.2 グローバルオプション](#12-グローバルオプション)
   - [1.3 `egopulse gateway`](#13-egopulse-gateway)
   - [1.4 `egopulse sleep`](#14-egopulse-sleep)
   - [1.5 `egopulse events extract`](#15-egopulse-events-extract)
2. [チャットスラッシュコマンド](#2-チャットスラッシュコマンド)
   - [2.1 共通ルール](#21-共通ルール)
   - [2.2 コマンド一覧](#22-コマンド一覧)
   - [2.3 主なコマンドの動作](#23-主なコマンドの動作)

---

## 1. CLI サブコマンド

ターミナルから `egopulse` として実行し、プロセスの起動・設定・運用を扱う。

### 1.1 コマンド一覧

| コマンド | 引数 | 説明 | 設定ファイル |
|---|---|---|:---:|
| `egopulse` | `[--session <SESSION>]` | 起動済み Runtime に接続する Inline TUI | 必須 |
| `egopulse setup` | なし | 対話型設定ウィザード（秘密入力は非表示） | 不要 |
| `egopulse -p [PROMPT]` | `[--session <SESSION>]` `[--continue]` | 非対話実行。応答本文だけを stdout に出力 | 必須 |
| `egopulse run` | なし | Local API と有効チャネルを前景で起動 | 必須 |
| `egopulse gateway <ACTION>` | [§1.3](#13-egopulse-gateway) | systemd ユーザーサービスの管理 | 必須 |
| `egopulse sleep` | `[--agent <AGENT>]` | 手動 Sleep Batch を実行 | 必須 |
| `egopulse events extract` | `[--agent]` `[--from]` `[--to]` | 過去セッションからエピソードイベントを再抽出 | 必須 |
| `egopulse update` | なし | 最新リリースへ更新 | 不要 |

- **引数なし `egopulse`**: `--session` 省略時は最終更新セッションを開き、保存済みセッションがなければ新規コンテキストを作る。Runtime が未起動のときは自動起動せず、`egopulse gateway start` または `egopulse run` の案内を表示して終了する。
- **`-p` / `--print`**: `PROMPT` 省略時は非 TTY の stdin を読み込み、両方指定時は空行 2 つで連結する。ログとエラーは stderr に出力する。終了コードはプロンプトなしが `2`、その他のエラーが `1`、Ctrl-C が `0`。
- **セッション指定**: `--session` は保存時の生のセッション識別子で照合するため、表示名を変更しても影響を受けない。一致するセッションがなければその名前の新規セッションとして扱う。`--continue` は最終更新セッションを再開する。

### 1.2 グローバルオプション

| オプション | 説明 |
|---|---|
| `--version` | バージョン表示 |
| `--help` | ヘルプ表示 |

### 1.3 `egopulse gateway`

| アクション | 説明 |
|---|---|
| `install` | systemd ユニットを作成・有効化・起動 |
| `start` | インストール済みサービスを起動 |
| `stop` | サービスを停止 |
| `restart` | サービスを再起動 |
| `uninstall` | サービスの無効化・停止・削除 |
| `status [--json]` | 稼働状態・メトリクス・ターン履歴・エラー概要を表示 |

`status` は実行中のサービスに対して `/health`（認証なし）と `/api/status`・`/telemetry`（Bearer 認証付き）から情報を取得する。認証失敗・タイムアウト・JSON パース失敗時は `systemctl --user status` の出力へフォールバックする。

```bash
egopulse gateway status
egopulse gateway status --json
```

### 1.4 `egopulse sleep`

指定エージェントの会話履歴から長期記憶を更新する。

| 項目 | 契約 |
|---|---|
| `--agent <AGENT>` | 対象エージェント ID。省略時は `config.default_agent` |
| 必須設定 | `egopulse.config.yaml` に有効な provider 設定があること |
| 実行条件 | 新規メッセージ数が閾値（`64`）以下の場合はスキップして終了 |
| 終了コード | 成功時 `0`、すでに実行中（AlreadyRunning）のとき `1` |

### 1.5 `egopulse events extract`

過去セッションの会話履歴からエピソードイベントを再抽出する（バックフィル）。

```bash
egopulse events extract [--agent <AGENT>] [--from <DATE>] [--to <DATE>]
```

| オプション | 契約 |
|---|---|
| `--agent` | 対象エージェント ID。省略時は `config.default_agent` |
| `--from` | 開始日時（RFC3339 または `YYYY-MM-DD`）。省略時は制限なし |
| `--to` | 終了日時（RFC3339 または `YYYY-MM-DD`）。省略時は制限なし。`YYYY-MM-DD` 指定時は当日を含む（翌日 00:00 exclusive） |

同一期間を再実行すると、以前のバックフィル由来イベントを原子的に置換し、通常の Sleep 由来イベントは保持する。

```bash
egopulse events extract --from 2025-01-01 --to 2025-06-01
egopulse events extract --agent lyre --from 2025-03-01
```

---

## 2. チャットスラッシュコマンド

Telegram / Discord / TUI / Web チャットで `/` から始まるメッセージとして送信する。

### 2.1 共通ルール

- **即時処理**: `/` で始まる入力はエージェントループを通らずに処理され、セッション履歴にも残らない。未定義のコマンドは `"Unknown command."` を返す。
- **メンション前置**: Telegram / Discord のグループでは `@botname /model` の形式でも認識する。
- **設定の永続化**: `/provider`・`/model` の変更は即座に YAML 設定ファイルへ反映する。
- **秘匿情報**: 応答に API キーや Bot トークンの値を含めない。

### 2.2 コマンド一覧

#### セッション管理

| コマンド | 引数 | 説明 |
|---|---|---|
| `/new` | なし | 新規セッションを開始（会話コンテキストを空にする） |
| `/compact` | `[instructions]` | 手動で Context Compaction を実行 |
| `/sessions` | なし | 保存済みセッションの切替オーバーレイを開く（TUI 専用） |

#### プロバイダー・モデル操作

`--scope` は `global` または `agent:<id>` を指定できる（省略時は現在のエージェント）。

| コマンド | 引数 | 説明 |
|---|---|---|
| `/providers` | なし | 全プロバイダー一覧を表示（アクティブ印付き） |
| `/provider` | なし | 現在のスコープのプロバイダーとモデルを表示 |
| `/provider <name>` | `[--scope <SCOPE>]` | プロバイダーを切替（モデルは新プロバイダーの既定値へリセット） |
| `/provider reset` | `[--scope <SCOPE>]` | プロバイダー設定を既定値へリセット |
| `/models` | `[--scope <SCOPE>]` | 現在のプロバイダーで利用可能なモデル一覧を表示 |
| `/model` | なし | 現在のスコープのプロバイダーとモデルを表示 |
| `/model <name>` | `[--scope <SCOPE>]` | モデルを切替 |
| `/model reset` | `[--scope <SCOPE>]` | モデル設定をプロバイダーの既定値へリセット |

| スコープ | `/provider` の更新先 | `/model` の更新先 |
|---|---|---|
| `global` | `config.default_provider` | `config.default_model` |
| `agent:<id>`（省略時を含む） | `agents.<id>.provider` | `agents.<id>.model` |

#### スキル・システム操作

| コマンド | 引数 | 説明 |
|---|---|---|
| `/skills` | なし | `skills_dir` から読み込まれたスキル名と説明を一覧表示 |
| `/status` | なし | 現在のセッション・チャネル状態を表示（provider / model / session / skills） |
| `/restart` | なし | プロセス再起動（未実装。`"Not implemented yet."` を返す） |

### 2.3 主なコマンドの動作

- **`/new`**: 現在のセッションの会話コンテキストをリセットし、`"Session cleared."` を返す。過去のメッセージ履歴とツール実行記録は削除されない。
- **`/compact [instructions]`**: 閾値チェックと `compaction.enabled` に関わらず Context Compaction を実行し、保持境界より前を要約して checkpoint を更新する。`instructions` は要約の焦点として渡され、アーカイブ Markdown は `<state_root>/runtime/groups/<channel>/<chat_id>/conversations/` に出力される。応答は次のいずれか。
  - `"Compacted N messages to M."`
  - `"Nothing to compact in this session."`（要約対象がない）
  - `"Session changed while compacting; nothing was saved. Run /compact again."`（同時更新との競合）
  - `"Compaction failed: ..."`
- **`/status`**: 現在のセッション内の情報（チャネル・プロバイダー・モデル・セッション状態）を表示する。稼働中のプロセス診断には `egopulse gateway status`（[§1.3](#13-egopulse-gateway)）を使う。

```text
Status
Channel: telegram
Provider: openrouter
Model: gpt-5
Session: active (12 messages)
```
