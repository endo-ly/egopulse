# EgoPulse ディレクトリ構成

`~/.egopulse/` 以下のディレクトリ・ファイル配置仕様。

## 目次

1. [全体構成](#1-全体構成)
2. [各ディレクトリの責務](#2-各ディレクトリの責務)
3. [バイナリとsystemdユニット](#3-バイナリとsystemdユニット)
4. [パス解決ルール](#4-パス解決ルール)

---

## 1. 全体構成

```
~/.egopulse/
├── egopulse.config.yaml
├── egopulse.config.backups/
│
├── SOUL.md
├── souls/
│   └── friendly.md
│
├── AGENTS.md
│
├── agents/
│   ├── default/
│   │   └── SOUL.md
│   └── alice/
│       ├── SOUL.md
│       ├── AGENTS.md
│       ├── PULSE.yaml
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
│   ├── egopulse.sock      # 稼働中 Runtime の Local API Unix socket
│   ├── bash-sandbox-hidden.txt  # bash の隔離で隠した場所に見せる方針メッセージ
│   ├── assets/
│   ├── attachments/       # Web へ配信した添付ファイルのスナップショット
│   ├── groups/
│   │   ├── telegram/
│   │   │   └── {chat_id}/
│   │   │       └── conversations/
│   │   └── discord/
│   │       └── {chat_id}/
│   │           └── conversations/
│
└── workspace/
    ├── skills/
    │   └── my-custom-skill/SKILL.md
    └── .tmp/
```

### レイヤー分類

| レイヤー | 配置 | 内容 |
|---|---|---|
| 設定 | 直下 | config.yaml, config.backups/ |
| 人格 | 直下 | SOUL.md, souls/, agents/ |
| ルール | 直下 | AGENTS.md (グローバル) |
| 組み込みスキル | skills/ | EgoPulse に同梱されるスキル |
| MCP | 直下 | mcp.json, mcp.d/ |
| 永続状態 | runtime/ | DB, assets, チャット別ルール, アーカイブ |
| ワークスペース | workspace/ | エージェントの作業領域, ユーザースキル |

---

## 2. 各ディレクトリの責務

### 2.1 直下 — 設定・人格・ルール・MCP

| パス | 責務 |
|---|---|
| `egopulse.config.yaml` | ランタイム設定（プロバイダー、チャネル、モデル等） |
| `egopulse.config.backups/` | セットアップウィザードが生成する設定バックアップ |
| `SOUL.md` | デフォルト人格定義。system prompt の先頭に注入される |
| `souls/` | 複数人格定義。チャネルやチャットに人格を紐付ける場合に使用 |
| `AGENTS.md` | グローバルルール。全チャットで共有 |
| `agents/` | エージェント別設定。各 `agents/{agent_id}/` 配下に SOUL.md / AGENTS.md / PULSE.yaml / memory/ を配置 |
| `mcp.json` | MCP サーバー定義 |
| `mcp.d/` | MCP 追加設定ファイル群 |

#### agents/{agent_id}/memory/ — 長期記憶

エージェントごとの長期記憶ファイルを配置する。記憶は読み込み専用で、system prompt の Long-term Memory セクションに注入される。

```text
agents/
└── {agent_id}/
    ├── SOUL.md            # エージェント個別の SOUL
    ├── AGENTS.md          # エージェント個別の Memories
    └── memory/            # 長期記憶
        ├── episodic.md    # エピソード記憶
        └── semantic.md    # 意味記憶
```

| ファイル | 内容 | 備考 |
|---|---|---|
| `episodic.md` | 過去のやり取りや出来事の記録 | 存在しない場合はセクションごと省略 |
| `semantic.md` | 知識や概念の定義、学習済み情報 | 存在しない場合はセクションごと省略 |

### 2.2 skills/ — 組み込みスキル

EgoPulse に同梱されるスキル。バイナリのアップデートで上書きされる。

```
skills/
└── egopulse/
    ├── SKILL.md
    └── references/
        ├── architecture.md
        ├── config.md
        └── ...
```

#### ビルド時生成と実行時展開

| 段階 | 処理 |
|---|---|
| ビルド時 | `build.rs` が `src/assets/builtin-skills/egopulse/`（固定ソース）と `docs/`（リファレンス）を `$OUT_DIR/builtin-skills/egopulse/` にコピーし、`include_dir` でバイナリに埋め込む |
| 実行時 | ランタイム初期化時に `expand_builtin_skills()` が埋め込みツリーを `state_root/skills/egopulse/` へ展開する。同名ファイルは上書きされる |

- `src/assets/builtin-skills/egopulse/SKILL.md` は手書きの固定ファイル（repo にコミット）
- `docs/` 配下の全ファイルは `references/` 下に相対パス維持でコピーされる
- 生成されたファイルは `$OUT_DIR` に置かれ、repo にはコミットされない

### 2.3 runtime/ — 永続状態

| パス | 責務 |
|---|---|
| `egopulse.db` | SQLite。会話履歴、セッション、ツール呼び出し記録 |
| `assets/` | 会話中に生成・参照される画像等のバイナリアセット |
| `attachments/` | `send_attachment` が Web へ配信したファイルのスナップショット。`{uuid}.{ext}` で保存し、元の workspace ファイルから独立する。保存期間は無期限（自動削除なし）。DB バックアップ（`runtime/backups/`）には含まれないため、必要ならこのディレクトリを別途バックアップする |
| `groups/` | チャット別永続データのルート |

### 2.4 runtime/groups/ — チャット別アーカイブ

チャット毎に独立したディレクトリを持ち、会話アーカイブを配置する。

```text
groups/
├── telegram/{chat_id}/conversations/   ← compaction アーカイブ
├── discord/{chat_id}/conversations/
```

| パス | 責務 |
|---|---|
| `{channel}/{chat_id}/conversations/` | compaction によって生成される過去会話のアーカイブファイル |

> **注**: チャット別 `AGENTS.md`（`runtime/groups/{channel}/{chat_id}/AGENTS.md`）はアーカイブ目的で残存する可能性があるが、system prompt 構築時には読み込まれない。ルールはグローバル `AGENTS.md` + エージェント別 `agents/{agent_id}/AGENTS.md` の2層累積。

### 2.5 workspace/ — エージェント作業領域

全チャットで共有されるエージェントの作業領域。

| パス | 責務 |
|---|---|
| `skills/` | ユーザーが追加するスキル定義ファイル（SKILL.md） |
| `.tmp/` | bash ツールのスクリプトキャッシュ、一時ファイル |

エージェントが read / write / edit / grep / find ツールで相対パスを指定した場合、この `workspace/` を基準に解決される。bash ツールの `current_dir` もここになる。

### 2.6 スキルの2層構造

| パス | 種別 | 管理者 |
|---|---|---|
| `~/.egopulse/skills/` | 組み込みスキル | バイナリのアップデートで上書き |
| `~/.egopulse/workspace/skills/` | ユーザースキル | ユーザーが自由に追加・編集 |

SkillManager は両方をスキャンし、同名スキルがある場合はユーザースキルを優先する。

---

## 3. バイナリとsystemdユニット

`~/.egopulse/` 外にあるが、EgoPulseの実行に関わるファイル。

| ファイル | パス | 備考 |
|---|---|---|
| バイナリ | `~/.local/bin/egopulse` | `install-egopulse.sh` / `egopulse update` で配置 |
| systemdユニット | `~/.config/systemd/user/egopulse.service` | `gateway install` が自動生成。`/etc/systemd/system/` には置かない |

---

## 4. パス解決ルール

エージェントのファイルアクセスは jail なし。相対パスは `workspace/` 基準、絶対パスはそのまま通る。

### 4.1 隔離境界

`path_guard` は解決済みパスを正規化してから `RuntimePathPolicy` で検査し、次の領域を遮断する。検査は read / write / edit / grep / find / ls に適用される。

| 対象 | 拒否する操作 | 理由 |
|---|---|---|
| `<state_root>/runtime/` 配下 | 読み取り・書き込み | DB・バックアップ・会話アーカイブ・添付スナップショット等の私有データ |
| `<state_root>/agents/` ディレクトリ自体 | 読み取り・書き込み | 他エージェント一覧・横断検索の防止 |
| `<state_root>/agents/{other_id}/` 配下 | 読み取り・書き込み | 他エージェント領域の隔離 |
| `<state_root>/agents/{self_id}/memory/` 配下 | 書き込み | 記憶公開（MemoryLoader）との競合防止。読み取りは許可 |
| `<state_root>/agents/{self_id}/PULSE.yaml` | 書き込み | 編集は `pulse` ツール経由に限定。読み取りは許可 |
| `<state_root>/agents/{self_id}/SECRET.md` | Normal スコープでの読み取り・書き込み | Secret スコープでは許可 |

`grep` / `find` は検索ルートが `runtime/` または `agents/` の祖先にある場合、検索ルートからの相対パスで保護ディレクトリを `rg` の `--glob` / `fd` の `--exclude` から除外し、出力も同じ境界でフィルタする。`ls` は一覧エントリを同じ境界でフィルタする。`workspace/my-app/runtime/` のような保護ディレクトリとは無関係な同名ディレクトリは除外しない。

### 4.2 機密パス

機密パス（`.ssh`, `.aws`, `.gnupg`, `.env`, `/proc/self/*` 等）は `path_guard` がブロックする。このチェックは read / write / edit / grep / find / ls / bash の全ツールで適用される。パスは symlink と `..` を正規化してから比較し、保護領域への symlink 経由の迂回も拒否する。詳細は [security.md §2](./security.md#2-事前検査) を参照。
