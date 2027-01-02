//! チャットプラットフォーム API への HTTP 送信。
//!
//! 429 レート制限のリトライと、秘密情報を含まないエラー文言の生成を担う。

use std::time::Duration;

use egopulse_core::util::http::read_response_text_lossy_prefix;
use egopulse_core::util::text::truncate_by_chars;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};

/// 429 レート制限時の最大リトライ回数。
const MAX_RATE_LIMIT_RETRIES: u32 = 3;

/// API が待機時間を示さない場合の待機時間（秒）。
const RETRY_AFTER_FALLBACK_SECS: u64 = 2;

/// 待機してリトライする `Retry-After` の上限（秒）。
///
/// 早すぎる再送はレート制限を悪化させるため、上限を超える場合は待機を短縮せず
/// リトライを打ち切る。
const MAX_RETRY_AFTER_SECS: u64 = 300;

/// エラー文言に含めるレスポンス本文の最大文字数。
const ERROR_BODY_PREVIEW_CHARS: usize = 300;

/// エラーレスポンス本文の最大読み取りバイト数。
///
/// 429 本文の JSON から待機時間を取り出せるよう、表示用の文字数より大きく取る。
const ERROR_BODY_READ_LIMIT_BYTES: usize = 8 * 1024;

/// リクエストを送信し、429 を自動リトライして成功時のレスポンスを返す。
///
/// `build_request` は試行ごとに呼ばれるため、複製できない multipart 本文も送信できる。
///
/// # Errors
///
/// 送信に失敗した場合、または成功以外のステータスが確定した場合にエラー文言を返す。
/// 429 の待機時間が [`MAX_RETRY_AFTER_SECS`] を超える場合は、待機せずに失敗を返す。
/// URL に認証情報を含む API があるため、送信失敗の文言から URL を取り除く。
pub(crate) async fn send_with_rate_limit_retry<F>(
    api_name: &'static str,
    client: &reqwest::Client,
    mut build_request: F,
) -> Result<reqwest::Response, String>
where
    F: FnMut(&reqwest::Client) -> reqwest::RequestBuilder,
{
    let mut retries = 0;
    loop {
        let response = build_request(client).send().await.map_err(|error| {
            format!(
                "{api_name} API request failed: {}",
                error_chain(&error.without_url())
            )
        })?;

        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }

        let header_retry_after_secs = retry_after_from_headers(response.headers());
        let body = read_response_text_lossy_prefix(response, ERROR_BODY_READ_LIMIT_BYTES).await;

        if status == StatusCode::TOO_MANY_REQUESTS && retries < MAX_RATE_LIMIT_RETRIES {
            let retry_after_secs = resolve_retry_after_secs(header_retry_after_secs, &body);
            if retry_after_secs <= MAX_RETRY_AFTER_SECS {
                retries += 1;
                tracing::debug!(
                    api_name,
                    attempt = retries,
                    retry_after_secs,
                    "API rate limited, retrying"
                );
                tokio::time::sleep(Duration::from_secs(retry_after_secs)).await;
                continue;
            }
            tracing::warn!(
                api_name,
                retry_after_secs,
                "API rate limit wait exceeds the retry limit"
            );
        }

        return Err(format!(
            "{api_name} API error: HTTP {status} {}",
            truncate_by_chars(&body, ERROR_BODY_PREVIEW_CHARS)
        ));
    }
}

/// エラーとその原因を連結する。reqwest は接続失敗の原因（DNS・TCP・TLS・timeout）を
/// source にだけ保持する。
fn error_chain(error: &dyn std::error::Error) -> String {
    std::iter::successors(Some(error), |error| error.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// 429 の待機秒数を決める。`Retry-After` ヘッダ、本文の順に参照する。
fn resolve_retry_after_secs(header_secs: Option<u64>, body: &str) -> u64 {
    header_secs
        .or_else(|| retry_after_from_body(body))
        .unwrap_or(RETRY_AFTER_FALLBACK_SECS)
}

/// `Retry-After` ヘッダの秒数を返す。小数秒は切り上げ、負値は 0 とする。
fn retry_after_from_headers(headers: &HeaderMap) -> Option<u64> {
    let secs: f64 = headers.get(RETRY_AFTER)?.to_str().ok()?.parse().ok()?;
    secs.is_finite().then(|| secs.max(0.0).ceil() as u64)
}

/// Telegram Bot API のエラー本文が持つ `parameters.retry_after` を返す。
fn retry_after_from_body(body: &str) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .pointer("/parameters/retry_after")?
        .as_u64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn server_responding(template: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&server)
            .await;
        server
    }

    fn telegram_rate_limit_body(retry_after: u64) -> serde_json::Value {
        serde_json::json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests",
            "parameters": { "retry_after": retry_after },
        })
    }

    #[test]
    fn retry_after_header_rounds_up_fractions_and_floors_negatives() {
        for (header, expected) in [
            ("7", Some(7)),
            ("0.5", Some(1)),
            ("1.25", Some(2)),
            ("0", Some(0)),
            ("-3", Some(0)),
            ("NaN", None),
            ("soon", None),
        ] {
            // Arrange
            let headers = HeaderMap::from_iter([(RETRY_AFTER, header.parse().expect("header"))]);

            // Act
            let secs = retry_after_from_headers(&headers);

            // Assert
            assert_eq!(secs, expected, "Retry-After: {header}");
        }
    }

    #[test]
    fn wait_prefers_header_then_body_then_fallback() {
        // Arrange
        let body = telegram_rate_limit_body(90).to_string();

        // Act
        let from_header = resolve_retry_after_secs(Some(3), &body);
        let from_body = resolve_retry_after_secs(None, &body);
        let without_hint = resolve_retry_after_secs(None, "slow down");

        // Assert
        assert_eq!(from_header, 3);
        assert_eq!(from_body, 90);
        assert_eq!(without_hint, RETRY_AFTER_FALLBACK_SECS);
    }

    #[tokio::test]
    async fn excessive_retry_after_fails_without_retrying() {
        for template in [
            ResponseTemplate::new(429)
                .insert_header("Retry-After", (MAX_RETRY_AFTER_SECS + 1).to_string())
                .set_body_string("slow down"),
            ResponseTemplate::new(429).set_body_json(telegram_rate_limit_body(86_400)),
        ] {
            // Arrange
            let server = server_responding(template).await;
            let client = reqwest::Client::new();

            // Act
            let error = tokio::time::timeout(
                Duration::from_secs(10),
                send_with_rate_limit_retry("Test", &client, |client| client.post(server.uri())),
            )
            .await
            .expect("must not wait")
            .expect_err("wait is over the limit");

            // Assert
            assert!(error.starts_with("Test API error: HTTP 429"), "{error}");
            let requests = server.received_requests().await.expect("requests");
            assert_eq!(requests.len(), 1);
        }
    }

    #[tokio::test]
    async fn legitimate_long_retry_after_is_waited_out() {
        // Arrange
        let server = server_responding(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", MAX_RETRY_AFTER_SECS.to_string()),
        )
        .await;
        let client = reqwest::Client::new();

        // Act
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            send_with_rate_limit_retry("Test", &client, |client| client.post(server.uri())),
        )
        .await;

        // Assert: still waiting after the first attempt.
        assert!(result.is_err(), "{result:?}");
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn rate_limited_multipart_is_rebuilt_and_resent() {
        // Arrange: the first attempt is limited, the second one succeeds.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        // Act
        let response = send_with_rate_limit_retry("Test", &reqwest::Client::new(), |client| {
            let form = reqwest::multipart::Form::new().text("caption", "hello");
            client.post(server.uri()).multipart(form)
        })
        .await
        .expect("retry succeeds");

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert!(String::from_utf8_lossy(&request.body).contains("hello"));
        }
    }

    #[tokio::test]
    async fn persistent_rate_limit_fails_after_bounded_retries() {
        // Arrange
        let server = server_responding(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "0")
                .set_body_string("slow down"),
        )
        .await;

        // Act
        let error = send_with_rate_limit_retry("Test", &reqwest::Client::new(), |client| {
            client.post(server.uri())
        })
        .await
        .expect_err("rate limit persists");

        // Assert
        assert_eq!(
            error,
            "Test API error: HTTP 429 Too Many Requests slow down"
        );
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), MAX_RATE_LIMIT_RETRIES as usize + 1);
    }

    #[tokio::test]
    async fn error_body_preview_is_truncated_without_retrying() {
        // Arrange: multi-byte characters exceed the byte limit as well.
        let server =
            server_responding(ResponseTemplate::new(400).set_body_string("あ".repeat(5_000))).await;

        // Act
        let error = send_with_rate_limit_retry("Test", &reqwest::Client::new(), |client| {
            client.post(server.uri())
        })
        .await
        .expect_err("bad request");

        // Assert
        let preview = error
            .strip_prefix("Test API error: HTTP 400 Bad Request ")
            .expect("status prefix");
        assert_eq!(preview.chars().count(), ERROR_BODY_PREVIEW_CHARS);
        assert!(preview.ends_with("あ..."), "{preview}");
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn transport_error_keeps_the_cause_without_the_url() {
        // Arrange: nothing listens on the port once the listener is dropped.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        // Act
        let error = send_with_rate_limit_retry("Test", &reqwest::Client::new(), |client| {
            client.post(format!("http://{addr}/botsecret-token/sendPhoto"))
        })
        .await
        .expect_err("connection refused");

        // Assert
        assert!(!error.contains("secret-token"), "{error}");
        assert!(error.starts_with("Test API request failed: "), "{error}");
        assert!(
            error.to_ascii_lowercase().contains("connection refused"),
            "{error}"
        );
    }
}
