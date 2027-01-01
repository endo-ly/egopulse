# EgoPulse セキュリティガード

LLM エージェントによるシークレット窃取と意図しない私有データ露出を防ぐ多層防御の仕様。

## 目次

1. [全体構成](#1-全体構成)
2. [事前検査](#2-事前検査)
3. [事後処理](#3-事後処理)
4. [制約事項](#4-制約事項)
5. [Secret Mode 隔離戦略](#5-secret-mode-隔離戦略)
6. [Local API の trust boundary](#6-local-api-の-trust-boundary)
7. [Bash と検索ツールの隔離](#7-bash-と検索ツールの隔離)
8. [Web Push 通知](#8-web-push-通知)

---

## 1. 全体構成

```text
ツール実行要求
    │
    ▼
┌─────────────────────────────────┐
│  事前検査                        │
│  ├ コマンド検閲  (bash のみ)     │
│  └ パス検閲     (全ツール)       │
├─────────────────────────────────┤
│  ツール実行                      │
│  └ bash・検索の隔離 (§7)         │
├─────────────────────────────────┤
│  事後処理                        │
│  └ 出力リダクション (全ツール)    │
└─────────────────────────────────┘
    │
    ▼
  結果をエージェントに返却
```

---

## 2. 事前検査

遮断メッセージは方針の最終判断を示し、値の読み出しや回避経路は案内しない。

**3 回停止ルール**: 1 Turn / 1 Pulse 内でポリシー拒否（`guard_denied`）が 3 回に達すると、その Run の後続 Tool 実行をすべて停止する。次のモデル要求では Tool 定義を外して打ち切り報告を促し、`warn` ログを残す。Pulse で報告を生成できないか `PULSE_OK` が返った場合は固定の停止通知を送る。

### コマンド検閲（`bash`）

シェルのクォート・エスケープ・演算子・コマンド置換（`$(...)` / `` `...` ``）を解釈して各コマンドセグメントを検査し、パス基底名・先頭 `\`・代入・`command` / `exec` ラッパー・シェル経由実行（`sh` / `bash` / `dash` / `zsh` / `ksh` の `-c` 系オプション、`eval`）も再帰的に検証する。

| パターン | 理由 | 回避手段 |
|---|---|---|
| `env` / `printenv` | 環境変数の全ダンプ | なし（必要な値は skill の `required_env` で注入） |
| `set`（引数なし） | シェル変数・関数の全ダンプ | `set -e` 等のオプション付きは許可 |
| `/proc/self/*`・`/proc/thread-self/*`・`/proc/<pid>/*` | プロセス内部情報の読み取り | なし |

### パス検閲（`bash` / `read` / `write` / `edit` / `grep` / `find` / `ls` / `send_attachment`）

- **ディレクトリ**: `.ssh`, `.aws`, `.gnupg`, `.kube`, `.config/gcloud`
- **ファイル**: `.env`, `.env.local`, `.env.production`, `.env.development`, `auth.json`, `credentials`, `credentials.json`, `token.json`, `secrets.yaml`, `secrets.json`, `id_rsa`, `id_ed25519`, `id_ecdsa`, `id_dsa`（公開鍵含む）, `.netrc`, `.npmrc`
- **絶対パス**: `/etc/shadow`, `/etc/gshadow`, `/etc/sudoers`, `/proc/self/*`, `/proc/thread-self/*`, `/proc/<pid>/*`（`/proc/cpuinfo` 等の非数値エントリは許可）。コマンド内パスは `.` / `..` セグメントを正規化してから照合する

### ランタイム隔離境界

| 対象 | モード | 扱い |
|---|---|---|
| `<state_root>/runtime/` 配下 | Read / Write | 常に拒否 |
| `agents/` 自体 | Read / Write | 常に拒否（他エージェント一覧・横断検索防止） |
| `agents/{other_id}/` 配下 | Read / Write | 常に拒否 |
| `agents/{self_id}/memory/` 配下 | Write | 拒否（読み取り許可） |
| `agents/{self_id}/voice/` 配下 | Write | 拒否（読み取り許可。bash の隔離は読み取り専用にしない） |
| `agents/{self_id}/PULSE.yaml` | Write | 拒否（`pulse` ツール経由を強制） |
| `agents/{self_id}/SECRET.md` | Normal の Read / Write | 拒否（Secret スコープのみ許可） |

### 検証機能と Bash 環境

- **正規化と symlink 検証**: `..` を解決し、最長の既存祖先から正規化したうえで、入力パスと正規化後パスの両方について各要素の symlink を拒否する（`/tmp`・`/var` は例外。`workspace` に入るまでの祖先が workspace の祖先・一致にある間は検査を省略し、入った後の要素はすべて検査）。検査済みのパスは要素ごとに symlink をたどらずに開くため、検査後の差し替え攻撃（TOCTOU）を防ぐ。
- **検索・一覧の除外**: `grep` / `find` は保護ディレクトリを除外パターンで外し、出力パスも再検査し、`.gitignore` 探索でも保護ディレクトリへ立ち入らない（Normal スコープの自エージェント領域では `SECRET.md` も除外）。`ls` も同じ境界でフィルタする。
- **bash の検査と環境**: コメントを含むコマンド文字列全体を検査する（エスケープ引用符やコマンド置換をコメント扱いしない）。起動は `--noprofile --norc -c` で、親環境からは `PATH` / `HOME` / `LANG` / `TERM` のみ引き継ぎ、skill の `required_env` を追加する。`BASH_ENV` / `ENV` / `SHELLOPTS` / `BASHOPTS` は常に除外する。

---

## 3. 事後処理

全ツール（MCP 含む）の出力に対して 3 層のリダクションを適用する。

### 値ベースリダクション

既知のシークレット値と完全一致する文字列を `[REDACTED:<キー名>]` に置換する（空文字は除外、重複排除、長い値から順に置換）。

| 登録対象 | 条件 |
|---|---|
| `providers.*.api_key`、`speech.tts.providers.*.api_key`、`channels.*.auth_token`、Bot token、webhook token、`codex.bearer_token` | 常に登録 |
| `mcp.<server>.headers.<key>` / `env.<key>` | 接続済み server の解決値と定義ファイル内のリテラル値（`Bearer <token>` は `<token>` 単体も登録。リテラル収集時は `exec` 等を解決しない） |
| `dotenv.<KEY>` | `.env` の全値（更新はツール結果ごとに反映） |
| `skill_env.<KEY>` | Turn に注入された skill の `required_env` |
| 秘密参照（`env` / `exec`）由来の値 | 長さに関わらず登録 |
| 参照を経ないリテラル値 | 12 文字以上かつ Shannon エントロピー 3.0 bit/文字以上のみ（キー名が秘密を示すのに条件を満たさない `.env` の値は、キー名のみ起動時に `warn`） |

### パターンベースリダクション

既知のシークレットプレフィックスに一致する値を `[REDACTED:secret]` に置換する（境界は空白・引用符・改行・セミコロン）。

| プレフィックス | サービス |
|---|---|
| `sk-` / `sk-or-` / `sk-ant-` | OpenAI / OpenRouter / Anthropic |
| `xoxb-` / `xapp-` | Slack Bot / App Token |
| `ghp_` / `gho_` / `ghu_` / `ghs_` / `github_pat_` | GitHub Tokens |
| `glpat-` | GitLab PAT |
| `AKIA` / `ASIA` | AWS Access Key / Temporary Key |
| `AIza` | Google API Key / OAuth |
| `sk_live_` / `sk_test_` / `rk_live_` | Stripe Keys |

### 文脈ベースリダクション

値・プレフィックスの後に適用し、秘密保持を示す文脈の値を `[REDACTED:secret]` に置換する（偽陰性回避を優先する）。

| 規則 | 対象形式 | 条件 |
|---|---|---|
| 代入形 | `KEY=VALUE`, `key: value`, `"key": "value"`（キー名に `api_key`, `secret`, `token`, `password`, `passwd`, `authorization`, `access_key`, `private_key`, `credential`） | 20 文字以上、エントロピー 3.5 bit/文字以上、lower / upper / digit のうち 2 種以上。パス・URL・プレースホルダー・`REDACTED` 含有値は除外 |
| Authorization | `Authorization: Bearer / Basic / Token <値>` | 8 文字以上 |
| Bearer | `Bearer <値>` | 16 文字以上かつ文字クラス 2 種以上 |
| URL クエリ | `access_token`, `id_token`, `refresh_token`, `token`, `api_key`, `apikey`, `sig`, `signature`, `code`, `x-amz-signature`, `x-amz-credential`, `x-amz-security-token` | 8 文字以上 |

- 代入形の除外例: パス（`/`、`./`、`../`、`~` 始まり）、URL（`http(s)://` 始まり）、プレースホルダー（`$`、`{`、`*` 始まり、`REDACTED` 含有）、小文字のみの snake_case（`authorization_code_flow` 等）や数字のみの値。
- `ps eww` や環境変数ダンプのように空白区切りで並ぶ `KEY=VALUE` も 1 件ずつ検出される。

### 保証範囲と限界

出力リダクションはツール出力経由の偶発的な露出を抑える防御であり、プロセス外への書き出し阻止は §7 の隔離が担う。Prompt Injection で秘密値を加工・断片化して出す経路の完全封止は保証しない。

---

## 4. 制約事項

| 制約 | 影響・運用上の扱い |
|---|---|
| Compaction アーカイブ / API 入力 | 三層リダクションを適用（送信前・要約後）。アーカイブの権限は `0600` |
| 伏せられた行の `edit` | `read` 時に秘密風の値が伏せられると、`edit` の `old_string` が一致しない |
| Web 添付配信 | `runtime/attachments/` は bash 隔離対象。Bearer 認証必須、音声以外は `application/octet-stream` + `attachment` で配信 |
| MCP の秘密参照 | workspace 側 `mcp.json` による意図的な外部送信の迂回は §7 の対象外 |
| MCP の agent 別公開 | 接続済み server プロセスは全 server の資格情報を持つ。分離するには server 定義自体を分ける |
| 音声合成プロセス | `command` / `worker` は bash の隔離外で、Runtime の権限と環境変数を持って動く。信頼できる実行ファイルだけを設定する。設定 YAML を書き換えられる主体は、任意のコマンドを隔離外で実行できる |
| 音声合成の送信先 | `openai_speech` は読み上げテキストを `base_url` へ送る（Secret スコープの `speak` を含む） |

---

## 5. Secret Mode 隔離戦略

`secret: true` のチャネル（Discord / Telegram）を通常経路から物理隔離する多層防御。

| 項目 | Normal スコープ | Secret スコープ |
|---|---|---|
| DB ファイル | `egopulse.db` | `secret.db`（権限 `0600` の独立バックアップ） |
| Compaction アーカイブ | `runtime/groups/` | `runtime/secret_groups/` |
| 画像アセット | `runtime/assets/images/`（ディレクトリ `0700`、ファイル `0600`） | ディスク保存せず `secret.db` 内にインライン保持 |
| 音声キャッシュ | `runtime/assets/audio/` | 保存しない |

- **構造的保証**: Sleep Batch と Pulse は `secret.db` へ接続する経路を持たない。`pulse` ツールは Secret 会話からの呼び出しを拒否する。
- **想起の境界**: `memory_recall` は Secret スコープでも長期記憶を `egopulse.db` から読み取り専用で参照し、会話検索と文脈のみ `secret.db` から引く（想起実績は更新しない）。Normal スコープから `secret.db` は見えない。`secret.db` が未設定の場合、メッセージ系の操作だけがエラーになり通常記憶の参照は継続できる。
- **ログ Redaction**: Secret Turn のログスパンは `scope = "secret"` を持ち、メッセージ本文やツール入出力は記録しない（ツール名・status・トークン数・エラーメタ情報のみ）。
- **既知の制限**: ツール実行による `secret.db` 外への書き出し阻止、SQLCipher 暗号化、WebUI / TUI での秘密チャット表示は未対応。

---

## 6. Local API の trust boundary

Runtime と TUI 間の Local API は `<state_root>/runtime/egopulse.sock`（Unix ドメインソケット、権限 `0600`）で提供する。同一 OS ユーザー向けの操作面であり、ネットワーク越しの認証境界ではない。

ソケットに接続できるプロセスはセッション一覧・履歴閲覧、Agent Turn 実行、スラッシュコマンド実行、follow-up 登録を行える。Linux で §7 の隔離が有効なら、bash 子プロセスからはこのソケットが見えない。`state_root` は絶対パスで指定し、Runtime と TUI の解決基準を揃える。

---

## 7. Bash と検索ツールの隔離

字句検査（§2）をスクリプトや動的パス組み立てで迂回されるリスクに備え、Linux では `bash` / `grep` / `find`（`rg` / `fd`）の子プロセスを bubblewrap（`bwrap`）内で起動し、私有データと秘密を OS レベルで隠す。

- **守る範囲**: 通常の手段（`cat`, `sqlite3`, スクリプト, `ps`）による私有データ・秘密へのアクセス。隠した場所に触れると回避しないよう方針メッセージが表示される。
- **守らない範囲**: `systemd-run` / `docker` 等で隔離外へプロセスを起動する意図的迂回、ディスク装置の直接読み取り。

| 隠す対象 | 方法 |
|---|---|
| `<state_root>/runtime/` | tmpfs で覆い `HIDDEN_BY_POLICY.txt`（方針メッセージ）だけを読み取り専用で配置（DB・バックアップ・アーカイブ・ソケット・新規ファイルをまとめて隠す） |
| 設定ファイルと同ディレクトリの `.env` | 方針メッセージを読み取り専用で重ねる（存在時のみ） |

設定ファイル・MCP 設定ファイル（SecretRef 参照のみを置く前提）および他ツールの認証情報は隠さない。

| 仕組み | 挙動 |
|---|---|
| ファイルシステム / PID / ネットワーク | ホストのものを共有するため `systemctl` / `journalctl` / tmux 等が通常どおり使える |
| Capability | Docker 既定組から `CAP_MKNOD` を除いた最小組に絞り、`CAP_SYS_ADMIN` / `CAP_SYS_PTRACE` / `CAP_DAC_READ_SEARCH` を外す（マウント解除・`/proc/<pid>/root` 等・上位権限プロセスの環境変数読み取りを拒否） |
| 作業ディレクトリ | `--chdir` で明示し、途中で移動・削除されていれば別ディレクトリで実行せず失敗する |
| `bwrap` 探索先 | システムディレクトリ（`/usr/bin`, `/usr/local/bin`, `/bin`）のみ（`PATH` 上の偽バイナリを防止） |

**隔離できない場合**: 起動時に Linux 判定・`bwrap` 存在・実起動テストのいずれかを満たさない場合は隔離なしで実行し、起動時 `warn` ログ、`/api/status` の `bash_sandbox`（`enabled: false`, `reason`）、`egopulse gateway status` で通知する。

**残るリスク**: 検索中に保護領域への symlink へ差し替えられた場合の `grep` / `find` 読み取り（`runtime/` と `.env` 以外は隔離対象外）、隔離外プロセス起動による迂回、設定保存時の `.env` 置換後に既存プロセス（tmux 等）から新しい `.env` が見える点、平文設定値の露出、ネットワーク越しのローカルサービス接続、Capability が包含されるプロセスの環境変数読み取り。

---

## 8. Web Push 通知

WebUI を閉じたデバイスへの通知は標準の Web Push（VAPID 署名・payload 暗号化）で配送する。サーバーは Push サービスへ HTTPS で送信し、端末へ直接接続しない。

| 項目 | 扱い |
|---|---|
| 購読 API | すべて既存の Bearer 認証配下に置き、公開の中継口を作らない |
| 秘密情報 | VAPID 秘密鍵、`endpoint`、`p256dh`、`auth` は API 応答・エラー・ログに出さない。ログに出す場合は購読 ID と秘密情報を含まない失敗理由のみ |
| 登録 endpoint | 認証済み所有者の登録を前提に任意の https URL を許可し、内部アドレスの拒否は行わない |
| 送信制御 | 送信は 1 件あたり 10 秒で打ち切り、リダイレクトを追わない。同時送信は 8 件まで |
| スコープ境界 | 通知イベントはスコープを持ち、Normal 以外は本文を読む前に破棄する。対象は Web チャネルの会話に限る |
| プレビュー | 既定で無効。有効時もメッセージ先頭 200 字までの抜粋とし、失敗通知には公開メッセージのみを使い内部診断を含めない |
| 認証情報の変更 | 認証トークン変更では購読を失効させない。紛失時は全デバイス解除に加えてトークン変更が必要 |
| VAPID 鍵の再生成 | 生成処理が既存購読を全削除するため、旧鍵向けの購読は残らない |
| 通知クリック | Service Worker は同一オリジンの遷移先だけを許可し、外部 URL へ遷移させない |
| ロック画面 | 表示可否はデバイス設定に依存する。設定画面にその旨を表示し、プレビューは既定で無効にする |
