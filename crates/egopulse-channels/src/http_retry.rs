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

/// API が示す待機時間の上限（秒）。異常に長い値で送信が止まり続けることを防ぐ。
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// エラー文言に含めるレスポンス本文の最大文字数。
const ERROR_BODY_PREVIEW_CHARS: usize = 300;

/// エラーレスポンス本文の最大読み取りバイト数。
const ERROR_BODY_READ_LIMIT_BYTES: usize = 4 * 1024;

/// リクエストを送信し、429 を自動リトライして成功時のレスポンスを返す。
///
/// `build_request` は試行ごとに呼ばれるため、複製できない multipart 本文も送信できる。
///
/// # Errors
///
/// 送信に失敗した場合、または成功以外のステータスが確定した場合にエラー文言を返す。
/// URL に認証情報を含む API があるため、送信失敗の文言に `reqwest::Error` は含めない。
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
        let response = build_request(client)
            .send()
            .await
            .map_err(|_| format!("{api_name} API request failed"))?;

        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }

        if status == StatusCode::TOO_MANY_REQUESTS && retries < MAX_RATE_LIMIT_RETRIES {
            retries += 1;
            let retry_after_secs = resolve_retry_after_secs(response).await;
            tracing::debug!(
                api_name,
                attempt = retries,
                retry_after_secs,
                "API rate limited, retrying"
            );
            tokio::time::sleep(Duration::from_secs(retry_after_secs)).await;
            continue;
        }

        let body = read_response_text_lossy_prefix(response, ERROR_BODY_READ_LIMIT_BYTES).await;
        return Err(format!(
            "{api_name} API error: HTTP {status} {}",
            truncate_by_chars(&body, ERROR_BODY_PREVIEW_CHARS)
        ));
    }
}

/// 429 レスポンスから待機秒数を決める。`Retry-After` ヘッダ、本文の順に参照する。
async fn resolve_retry_after_secs(response: reqwest::Response) -> u64 {
    let secs = match retry_after_from_headers(response.headers()) {
        Some(secs) => Some(secs),
        None => {
            let body = read_response_text_lossy_prefix(response, ERROR_BODY_READ_LIMIT_BYTES).await;
            retry_after_from_body(&body)
        }
    };
    secs.unwrap_or(RETRY_AFTER_FALLBACK_SECS)
        .min(MAX_RETRY_AFTER_SECS)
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

    async fn resolved_wait(template: ResponseTemplate) -> u64 {
        let server = server_responding(template).await;
        let response = reqwest::Client::new()
            .post(server.uri())
            .send()
            .await
            .expect("response");
        resolve_retry_after_secs(response).await
    }

    fn telegram_rate_limit_body(retry_after: u64) -> serde_json::Value {
        serde_json::json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests",
            "parameters": { "retry_after": retry_after },
        })
    }

    #[tokio::test]
    async fn retry_after_header_accepts_fractions_and_clamps_abnormal_values() {
        for (header, expected) in [
            ("7", 7),
            ("0.5", 1),
            ("1.25", 2),
            ("0", 0),
            ("-3", 0),
            ("86400", MAX_RETRY_AFTER_SECS),
        ] {
            // Arrange
            let template = ResponseTemplate::new(429).insert_header("Retry-After", header);

            // Act
            let wait = resolved_wait(template).await;

            // Assert
            assert_eq!(wait, expected, "Retry-After: {header}");
        }
    }

    #[tokio::test]
    async fn retry_after_header_takes_precedence_over_body() {
        // Arrange
        let template = ResponseTemplate::new(429)
            .insert_header("Retry-After", "3")
            .set_body_json(telegram_rate_limit_body(9));

        // Act
        let wait = resolved_wait(template).await;

        // Assert
        assert_eq!(wait, 3);
    }

    #[tokio::test]
    async fn retry_after_uses_telegram_body_without_usable_header() {
        // Arrange
        let missing = ResponseTemplate::new(429).set_body_json(telegram_rate_limit_body(9));
        let unusable = ResponseTemplate::new(429)
            .insert_header("Retry-After", "NaN")
            .set_body_json(telegram_rate_limit_body(9));
        let abnormal = ResponseTemplate::new(429).set_body_json(telegram_rate_limit_body(86_400));

        // Act
        let missing = resolved_wait(missing).await;
        let unusable = resolved_wait(unusable).await;
        let abnormal = resolved_wait(abnormal).await;

        // Assert
        assert_eq!(missing, 9);
        assert_eq!(unusable, 9);
        assert_eq!(abnormal, MAX_RETRY_AFTER_SECS);
    }

    #[tokio::test]
    async fn retry_after_falls_back_when_response_has_no_hint() {
        // Arrange
        let template = ResponseTemplate::new(429).set_body_string("slow down");

        // Act
        let wait = resolved_wait(template).await;

        // Assert
        assert_eq!(wait, RETRY_AFTER_FALLBACK_SECS);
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
    async fn transport_error_does_not_expose_token_in_url() {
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
        assert_eq!(error, "Test API request failed");
    }
}
