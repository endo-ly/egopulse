# EgoPulse MCP

MCP（Model Context Protocol）サーバーの設定・接続・ツール公開・障害復旧の仕様。

## 目次

1. [設定（Config）](#1-設定config)
2. [Transport](#2-transport)
3. [Tool の公開と実行](#3-tool-の公開と実行)
   - [Agent 別の公開範囲](#agent-別の公開範囲)
4. [障害・再接続・制限](#4-障害再接続制限)

---

## 1. 設定（Config）

### 探索順とマージ規則

次の 4 箇所を順に読み込み、同名の server は後勝ちで上書きする（`.mcp.json` は採用しない）。ディレクトリ内は `*.json` をファイル名昇順で読み、壊れたファイルは警告を出してスキップする。

1. `~/.egopulse/mcp.json`（global）
2. `~/.egopulse/mcp.d/`（global）
3. `~/.egopulse/workspace/mcp.json`（workspace）
4. `~/.egopulse/workspace/mcp.d/`（workspace）

### スキーマ

`mcpServers` は `server_name -> server_config` のマップ。

| 項目 | 型 | 説明 |
|---|---|---|
| `transport` | `"stdio" \| "streamable_http"` | 接続方式 |
| `request_timeout_secs` | `number` | リクエストタイムアウト |
| `protocol_version` | `string` | MCP プロトコルバージョン（§4 制限参照） |

- `stdio`: `command`, `args`, `env`
- `streamable_http`: `endpoint`, `headers`

```json
{
  "mcpServers": {
    "filesystem": {
      "transport": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."],
      "request_timeout_secs": 120
    },
    "remote": {
      "transport": "streamable_http",
      "endpoint": "http://127.0.0.1:8080/mcp",
      "headers": {
        "Authorization": { "source": "env", "id": "REMOTE_MCP_AUTHORIZATION" }
      },
      "request_timeout_secs": 60
    }
  }
}
```

### 秘密の指定

`env` と `headers` の値は平文文字列または秘密参照（`source: "env"` / `source: "exec"`）で指定する。

- `source: "exec"` は `command` の標準出力を値として使う。
- `Bearer <token>` などの認証スキームは参照先の値に含める（例: `REMOTE_MCP_AUTHORIZATION=Bearer <token>`）。
- 解決は接続・再接続のたびに行われ、`.env` の更新が反映される。解決できない server は失敗扱いとし、リテラル値へフォールバックしない。
- 解決後の値はツール入出力の記録から `[REDACTED:mcp.<server>.<headers|env>.<key>]` として伏せられる。平文でも動作するが、`mcp.json` の閲覧で露出するため秘密参照を使う。

---

## 2. Transport

| 方式 | 挙動 |
|---|---|
| `stdio` | `cwd` を workspace ルートに固定し、専用プロセスグループで起動する。停止時は stdin を閉じて最大 3 秒待ち、残存する子孫プロセスを含めてグループごと強制終了する（ランチャーが先に終了した場合や接続失敗時も同様に回収） |
| `streamable_http` | HTTP で `endpoint` へ接続し `headers` を付与する（`Authorization` は専用処理）。サーバーセッションの期限切れ時は自動で再初期化する |

---

## 3. Tool の公開と実行

起動時に全 server へ接続して `tools/list` を 1 回取得し、built-in tool と区別なく LLM に公開する。

### Agent 別の公開範囲

接続は全 agent で共有し、`egopulse.config.yaml` の `agents.<id>.mcp_servers` で公開範囲を制御する（server 名は `mcpServers` のキーを指定）。

| 設定 | 意味 |
|---|---|
| 省略（`null`） | 全 server |
| `[]` | MCP tool なし |
| `["github", "filesystem"]` | 指定 server の tool のみ |

- 判定は Turn 開始時の設定スナップショットで揃え、未公開 server の tool は定義を渡さず、呼び出されても `not_found`（`unknown tool`）を返す。設定変更は次の Turn から反映される。
- 起動時に未登録の server 名があれば警告を出すが、Runtime はそのまま起動する。
- 本設定は LLM への公開範囲のみを絞る。接続済み server プロセスは全 server の資格情報を持つため、agent ごとに資格情報を分ける場合は server 定義自体を分離する。

### 命名・入力・出力

- **命名**: LLM へ公開する名前は `mcp_{server}_{tool}`。英数字と `_` 以外は `_` に置換し、64 文字超はハッシュで短縮する。サニタイズ後に衝突する場合はハッシュ接尾辞（例: `mcp_a_b_c_<hash>`）を付け、接続順に依存せず決定的に解決する。
- **入力**: 引数は JSON object が必須。それ以外は `mcp_tool_call_failed`。
- **出力整形**: `Text` はそのまま、`Image` / `Audio` は `[image|audio: <mime> (<bytes> bytes)]`、`Resource` は要約、`ResourceLink` は `[resource_link: <uri> (<name>)]`。空出力は `(no output)`。
- **出力上限**: 100KB（102,400 バイト）を超える場合は先頭側を切り捨てて `... (output truncated to 102400 bytes)` を付ける。

---

## 4. 障害・再接続・制限

### 障害時の方針

エラー種別: `mcp_config_read_failed` / `mcp_config_parse_failed` / `mcp_connection_failed` / `mcp_tool_list_failed` / `mcp_tool_call_failed`。

- 設定ファイル単位の失敗はスキップし、server 単位の接続失敗は警告を出して継続する（一部 server の失敗で Runtime 全体は停止しない）。
- ツール実行時の失敗は tool error として LLM に返す。

### 自動再接続

バックグラウンドタスクが失敗済み server への再接続を繰り返す。初回間隔は `5` 秒、失敗ごとに指数バックオフ（×2）で上限 `300` 秒（5 分）まで延長し、成功するとツールを再登録して間隔をリセットする（失敗 server がない間は `300` 秒ごとに再確認）。

### 未実装の機能

- **定期死活監視（health probe）**: 接続済み server の障害はツール呼び出し失敗時に初めて検知する。
- **ツール一覧の TTL キャッシュ**: 接続時に 1 回取得した結果を再利用するため、server 側のツール追加・削除は再起動まで反映されない。
- **`defaultProtocolVersion` / `protocol_version`**: パースはされるが接続時には使われず、常にライブラリの既定値が使われる。
