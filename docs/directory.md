# EgoPulse ディレクトリ構成

`~/.egopulse/` 以下のディレクトリ・ファイル配置仕様。

## 目次

1. [全体構成](#1-全体構成)
2. [各ディレクトリの責務](#2-各ディレクトリの責務)
   - [2.1 直下（設定・人格・ルール・MCP）](#21-直下設定人格ルールmcp)
   - [2.2 `skills/`（組み込みスキル）](#22-skills組み込みスキル)
   - [2.3 `runtime/`（永続状態）](#23-runtime永続状態)
   - [2.4 `workspace/`（エージェント作業領域）](#24-workspaceエージェント作業領域)
3. [バイナリと systemd ユニット](#3-バイナリと-systemd-ユニット)
4. [パス解決ルール](#4-パス解決ルール)

---

## 1. 全体構成

```text
~/.egopulse/
├── egopulse.config.yaml
├── egopulse.config.backups/
├── .env
│
├── SOUL.md
├── souls/
│   └── friendly.md
├── AGENTS.md
│
├── agents/
│   ├── default/
│   │   └── SOUL.md
│   └── alice/
│       ├── SOUL.md
│       ├── AGENTS.md
│       ├── PULSE.yaml
│       ├── voice/               # 声ファイル（voice.file 指定時）
│       └── memory/
│           ├── episodic.md
│           └── semantic.md
│
├── skills/
│   └── egopulse/SKILL.md
│
├── mcp.json
├── mcp.d/
│
├── runtime/
│   ├── egopulse.db
│   ├── secret.db                # secret: true のチャネル設定時のみ作成
│   ├── backups/                 # DB バックアップ
│   ├── egopulse.sock            # 稼働中 Runtime の Local API Unix socket
│   ├── bash-sandbox-hidden.txt  # bash 隔離で隠した場所に見せる方針メッセージ
│   ├── assets/
│   │   ├── images/
│   │   └── audio/               # 音声合成キャッシュ
│   ├── attachments/             # Web へ配信した添付ファイルのスナップショット
│   └── groups/
│       └── {channel}/{chat_id}/conversations/
│
└── workspace/
    ├── skills/
    │   └── my-custom-skill/SKILL.md
    └── .tmp/
```

---

## 2. 各ディレクトリの責務

### 2.1 直下（設定・人格・ルール・MCP）

| パス | 責務 |
|---|---|
| `egopulse.config.yaml` | ランタイム設定（プロバイダー、チャネル、モデル等） |
| `egopulse.config.backups/` | セットアップウィザードが生成する設定バックアップ |
| `.env` | SecretRef（`source: env`）・skill の `required_env`・MCP 設定が参照する秘密値（権限 `0600`） |
| `SOUL.md` | グローバル人格定義 |
| `souls/` | 複数人格定義 |
| `AGENTS.md` | グローバルルール（全チャットで共有） |
| `agents/{agent_id}/` | エージェント別設定（`SOUL.md` / `AGENTS.md` / `SECRET.md` / `PULSE.yaml` / `memory/` / `voice/`） |
| `mcp.json` / `mcp.d/` | MCP サーバー定義（後のファイルが同名サーバーを上書き） |

`agents/{agent_id}/memory/` には読み込み専用の長期記憶 `episodic.md`（出来事・履歴）と `semantic.md`（知識・定義）を置く。存在しないファイルは system prompt から省略される。

### 2.2 `skills/`（組み込みスキル）

EgoPulse に同梱されるスキル。バイナリの更新・起動時に上書き展開される。

- `src/assets/builtin-skills/egopulse/` の固定ファイルと、`docs/` 配下の全ファイル（`references/` 下へ相対パス維持でコピー）がビルド時にバイナリへ埋め込まれ、起動時に `state_root/skills/egopulse/` へ展開される。
- ユーザーが追加・編集するスキルは `workspace/skills/` に置く。同名スキルがある場合はユーザースキルを優先する。

### 2.3 `runtime/`（永続状態）

| パス | 責務 |
|---|---|
| `egopulse.db` | 通常スコープの SQLite DB |
| `secret.db` | `secret: true` の会話専用 SQLite DB |
| `backups/` | DB の自動バックアップ保存先 |
| `egopulse.sock` | 稼働中 Runtime の Local API 用 Unix ドメインソケット |
| `bash-sandbox-hidden.txt` | bash 隔離時に非公開パスへ見せる方針メッセージ |
| `assets/` | 会話中に生成・参照されるバイナリアセット。`audio/` は上限付きの音声合成キャッシュ（[config.md §9.5](./config.md#95-音声キャッシュ)） |
| `attachments/` | `send_attachment` が Web へ配信したファイルのスナップショット（`{uuid}.{ext}`、元ファイルと独立、無期限保持）。DB バックアップ対象外のため必要に応じて別途バックアップする |
| `groups/{channel}/{chat_id}/conversations/` | compaction で出力された会話アーカイブ（Markdown） |

> 過去に作られたチャット別 `AGENTS.md`（`runtime/groups/{channel}/{chat_id}/AGENTS.md`）が残存する場合があるが、system prompt 構築時には読み込まれない。ルールはグローバル `AGENTS.md` とエージェント別 `agents/{agent_id}/AGENTS.md` の 2 層累積。

### 2.4 `workspace/`（エージェント作業領域）

全チャットで共有されるエージェントの作業領域。

| パス | 責務 |
|---|---|
| `skills/` | ユーザーが追加するスキル定義（`SKILL.md`） |
| `.tmp/` | bash ツールのスクリプトキャッシュ・一時ファイル |

ファイル操作ツール（`read` / `write` / `edit` / `grep` / `find`）の相対パスと bash ツールのカレントディレクトリは `workspace/` が基準になる。

---

## 3. バイナリと systemd ユニット

| ファイル | パス | 備考 |
|---|---|---|
| バイナリ | `~/.local/bin/egopulse` | ワンライナーインストール / `egopulse update` の配置先 |
| systemd ユニット | `~/.config/systemd/user/egopulse.service` | `egopulse gateway install` が生成（ユーザーサービスとして管理） |

---

## 4. パス解決ルール

エージェントのファイルアクセスは相対パスを `workspace/` 基準で解決し、絶対パスはそのまま扱う。正規化とシンボリックリンク検査のうえで、次の領域が保護・隔離される。

- `<state_root>/runtime/` 配下
- 他エージェントの `agents/{other_id}/` 配下
- 自エージェントの保護ファイル（`memory/`・`voice/`・`PULSE.yaml` への書き込み、Normal スコープでの `SECRET.md`）

検索ルートが保護ディレクトリの祖先にある場合も、`grep` / `find` の結果から保護ディレクトリは除外される。
