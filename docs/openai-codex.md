# OpenAI Codex Provider

`openai-codex` provider は OpenAI 公式 `/v1/responses` ではなく、`https://chatgpt.com/backend-api/codex/responses` を OAuth token で呼び出す。Responses API と完全互換ではないため、以下の差異を吸収する。

## 注意点と対策

| 注意点 | 対策 |
|---|---|
| streaming 必須 | 常に `stream: true` を付ける |
| 保存前提ではない | 常に `store: false` を付ける |
| `max_output_tokens` 非対応 | 送信しない（送ると `Unsupported parameter: max_output_tokens`） |
| 終端イベント名の揺れ | `response.done` と `response.completed` の両方を終端として扱う |
| 最終 `output` が空の場合がある | 中間 SSE イベントから本文やツール呼び出し item を復元する |
| text-only を parts 配列にすると挙動差が出やすい | text-only は `content: "..."`、画像等の添付がある場合のみ parts 配列を使う |
| tools 指定時の選択が不安定になり得る | tools がある場合は `tool_choice: "auto"` を明示する |
| `function_call_output` と `function_call` の対応必須 | 孤立した tool output は履歴 context message として渡す。compaction では呼び出しと直後の結果を分断しない |
| 空応答の原因が見えにくい | `status`, `output_items`, `input_tokens`, `output_tokens`, `reasoning_tokens`, `incomplete_reason` をエラーに含める |

## Request Shape

```json
{
  "model": "gpt-5.3-codex",
  "instructions": "...",
  "input": [
    { "type": "message", "role": "user", "content": "hello" }
  ],
  "reasoning": { "effort": "high" },
  "stream": true,
  "store": false
}
```

- `reasoning_effort` を設定すると `reasoning.effort` として送信する（省略時は `reasoning` を送らず既定動作を使う）。
- tools がある場合は `tools` と `"tool_choice": "auto"` を追加する。
- 画像などの multimodal content がある場合のみ `content` を `[{"type": "input_text", ...}, {"type": "input_image", ...}]` の配列にする。

## 認証

- `codex login` によるトークンの更新は、次のリクエストから反映する。
- アクセストークンは有効期限の 60 秒前から更新する。

## SSE Parsing

SSE 全体を走査し、最終応答の `output` が空のときだけ中間イベントで拾った内容で補完する。

| Event | 扱い |
|---|---|
| `response.output_text.delta` | テキスト差分として連結しつつ逐次配信する |
| `response.output_text.done` | 完成テキストとして採用する |
| `response.output_item.done` | 出力 item として保持する |
| `response.completed` / `response.done` | 最終応答として保持する |

## 空応答の診断

```text
llm_invalid_response: assistant content was empty
(status=completed, output_items=0, input_tokens=5827, output_tokens=20, reasoning_tokens=0, incomplete_reason=none)
```

| フィールド | 意味 |
|---|---|
| `status=completed` | API 呼び出し自体は成功 |
| `output_items=0` | 最終応答に message / function_call がない |
| `output_tokens>0` | backend 側では何らかの出力処理が発生 |
| `reasoning_tokens=0` | 非表示 reasoning に消えたわけではない |
| `incomplete_reason=none` | token 上限や中断ではない |

`output_tokens>0` かつ `reasoning_tokens=0` かつ `output_items=0` の場合は、中間 SSE イベントの取り逃がしを最優先で疑う。

## 検証コマンド

Codex provider 周辺を変更したら以下を実行する。

```bash
cargo fmt --check
cargo test llm::
cargo check
cargo clippy --all-targets --all-features -- -D warnings
```
