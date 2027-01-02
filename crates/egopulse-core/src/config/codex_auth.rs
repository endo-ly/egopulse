//! OpenAI Codex OAuth トークン解決・管理。
//!
//! `codex login` が生成する `~/.codex/auth.json` から access_token を読み取り、
//! JWT の有効期限切れを検知して refresh_token による自動更新を行う。

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use base64::Engine;
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::error::ConfigError;
use crate::util::write_atomic_private;

/// OpenAI トークンリフレッシュエンドポイント。
const REFRESH_URL: &str = "https://auth.openai.com/oauth/token";

/// リフレッシュ 1 回の上限。Turn の前後で待つ処理なので、応答しない
/// エンドポイントに会話を長く塞がせない。
const TOKEN_REFRESH_TIMEOUT: Duration = Duration::from_secs(10);

/// 有効期限のこの秒数前から期限切れとして扱う。送信から検証までの遅延と
/// 時計のずれで、送った直後に失効するのを防ぐ。
const TOKEN_EXPIRY_MARGIN_SECS: i64 = 60;

/// Codex CLI の OAuth client ID。
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// `~/.codex/auth.json` のシリアライズ構造。
#[derive(Debug, Deserialize)]
struct CodexAuthFile {
    tokens: Option<CodexAuthTokens>,
    #[serde(rename = "OPENAI_API_KEY")]
    openai_api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexAuthTokens {
    access_token: Option<String>,
    account_id: Option<String>,
}

/// リフレッシュレスポンス。
#[derive(Debug, Deserialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: Option<String>,
}

/// 解決済みの Codex 認証情報。
#[derive(Debug, Clone)]
pub struct CodexAuth {
    pub bearer_token: String,
    pub account_id: Option<String>,
}

/// 認証ファイルの内容が変わったかを、読み直さずに判定するための指紋。
///
/// inode を含めるので、時刻もサイズも同じファイルへの原子的置換も検知する。
#[derive(Debug, PartialEq, Eq)]
struct AuthFileFingerprint {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl AuthFileFingerprint {
    fn new(path: PathBuf, metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            path,
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        }
    }
}

/// 認証ファイルから読み取った認証情報。
#[derive(Debug, Clone)]
struct FileAuth {
    auth: CodexAuth,
    /// JWT の `exp`。JWT でない資格情報は `None` で、期限切れとして扱わない。
    expires_at: Option<i64>,
}

impl FileAuth {
    fn new(bearer_token: &str, account_id: Option<&str>) -> Self {
        Self {
            auth: CodexAuth {
                bearer_token: bearer_token.to_string(),
                account_id: account_id.map(String::from),
            },
            expires_at: jwt_expiry(bearer_token),
        }
    }

    fn is_expired(&self) -> bool {
        self.expires_at
            .is_some_and(|expires_at| now_timestamp() >= expires_at - TOKEN_EXPIRY_MARGIN_SECS)
    }
}

/// `~/.codex/auth.json` のデフォルトパスを返す。
///
/// `CODEX_HOME` 環境変数が設定されていればそれを優先し、未設定なら `~/.codex/auth.json` を返す。
fn default_codex_auth_path() -> PathBuf {
    let base = std::env::var("CODEX_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(|| expand_tilde("~/.codex"));
    Path::new(&base).join("auth.json")
}

/// Codex 認証トークンを解決する。
///
/// 解決優先度:
/// 1. `OPENAI_CODEX_ACCESS_TOKEN` 環境変数
/// 2. `~/.codex/auth.json` の `tokens.access_token`
/// 3. `~/.codex/auth.json` の `OPENAI_API_KEY` フィールド
///
/// # Errors
///
/// いずれのソースからもトークンを取得できない場合、`ConfigError` を返す。
pub fn resolve_codex_auth() -> Result<CodexAuth, ConfigError> {
    if let Ok(token) = std::env::var("OPENAI_CODEX_ACCESS_TOKEN") {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Ok(CodexAuth {
                bearer_token: trimmed.to_string(),
                account_id: None,
            });
        }
    }

    Ok(load_file_auth()?.auth)
}

/// 認証ファイルの内容を返す。ファイルの指紋が同じで期限内の間はキャッシュを使う。
fn load_file_auth() -> Result<FileAuth, ConfigError> {
    let auth_path = default_codex_auth_path();
    let read_error = |source: std::io::Error| ConfigError::SecretRefUnresolved {
        reference: format!("failed to read {}: {source}", auth_path.display()),
    };
    // 指紋は読み取りより先に取る。間で置換されても、次回の比較で不一致になり読み直せる。
    let metadata = match std::fs::metadata(&auth_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(missing_credentials(&auth_path));
        }
        Err(error) => return Err(read_error(error)),
    };
    let fingerprint = AuthFileFingerprint::new(auth_path.clone(), &metadata);
    if let Some((cached_fingerprint, cached)) = lock_auth_cache().as_ref()
        && *cached_fingerprint == fingerprint
        && !cached.is_expired()
    {
        return Ok(cached.clone());
    }

    let content = std::fs::read_to_string(&auth_path).map_err(read_error)?;
    let file_auth = parse_file_auth(&content, &auth_path)?;
    *lock_auth_cache() = Some((fingerprint, file_auth.clone()));
    Ok(file_auth)
}

fn parse_file_auth(content: &str, auth_path: &Path) -> Result<FileAuth, ConfigError> {
    let parsed: CodexAuthFile =
        serde_json::from_str(content).map_err(|error| ConfigError::SecretRefUnresolved {
            reference: format!("failed to parse {}: {error}", auth_path.display()),
        })?;

    if let Some(tokens) = &parsed.tokens
        && let Some(token) = non_empty(tokens.access_token.as_deref())
    {
        return Ok(FileAuth::new(
            token,
            non_empty(tokens.account_id.as_deref()),
        ));
    }
    if let Some(api_key) = non_empty(parsed.openai_api_key.as_deref()) {
        return Ok(FileAuth::new(api_key, None));
    }
    Err(missing_credentials(auth_path))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn missing_credentials(auth_path: &Path) -> ConfigError {
    ConfigError::SecretRefUnresolved {
        reference: format!(
            "openai-codex requires ~/.codex/auth.json (access token or OPENAI_API_KEY), \
             or OPENAI_CODEX_ACCESS_TOKEN. Run `codex login` first. (expected: {})",
            auth_path.display(),
        ),
    }
}

/// JWT の `exp` クレームを返す。JWT として読めない場合は `None`。
fn jwt_expiry(token: &str) -> Option<i64> {
    extract_jwt_payload(token)?.get("exp")?.as_i64()
}

/// プロセス内で refresh を直列化するミューテックス。
static REFRESH_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

type AuthCache = Option<(AuthFileFingerprint, FileAuth)>;

static AUTH_CACHE: std::sync::Mutex<AuthCache> = std::sync::Mutex::new(None);

fn lock_auth_cache() -> std::sync::MutexGuard<'static, AuthCache> {
    AUTH_CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// access_token が期限切れか期限間近の場合、refresh_token を使って更新する。
///
/// プロセス内ミューテックスで直列化し、並列リクエストによる二重 refresh や
/// auth.json の競合書き込みを防ぐ。失敗した場合はサイレントに戻る
/// （起動をブロックしない）。
pub async fn refresh_if_needed(http: &reqwest::Client) {
    if !file_token_expired() {
        return;
    }
    let _guard = REFRESH_LOCK.lock().await;
    // ロック待ちの間に、別のリクエストが更新を終えている場合がある。
    if file_token_expired() {
        refresh_token_file(http, REFRESH_URL).await;
    }
}

fn file_token_expired() -> bool {
    load_file_auth().is_ok_and(|file_auth| file_auth.is_expired())
}

/// refresh_token を使って access_token を強制的に更新する。
///
/// `refresh_if_needed` と異なり JWT の有効期限チェックをバイパスする。
/// OpenAI 側でトークンが無効化された (401) 場合のフォールバックとして使用する。
pub async fn force_refresh_codex_token(http: &reqwest::Client) {
    let _guard = REFRESH_LOCK.lock().await;
    refresh_token_file(http, REFRESH_URL).await;
}

/// refresh_token で新しいトークンを取得し、auth.json を原子的に置き換える。
///
/// 呼び出し側が `REFRESH_LOCK` を保持していること。
async fn refresh_token_file(http: &reqwest::Client, refresh_url: &str) {
    let auth_path = default_codex_auth_path();
    let content = match std::fs::read_to_string(&auth_path) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut parsed: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return,
    };

    let tokens = match parsed.get("tokens").and_then(|t| t.as_object()) {
        Some(obj) => obj,
        None => return,
    };

    let refresh = match tokens
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
    {
        Some(r) if !r.is_empty() => r.to_string(),
        _ => return,
    };

    tracing::info!("codex: refreshing access token");

    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh,
        "client_id": CLIENT_ID,
    });

    let result = http
        .post(refresh_url)
        .header("content-type", "application/json")
        .body(body.to_string())
        .timeout(TOKEN_REFRESH_TIMEOUT)
        .send()
        .await;

    let resp = match result {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            tracing::warn!(status = %r.status(), "codex token refresh failed");
            return;
        }
        Err(error) => {
            tracing::warn!(%error, "codex token refresh request failed");
            return;
        }
    };

    let refresh_resp: RefreshResponse = match resp.json().await {
        Ok(r) => r,
        Err(error) => {
            tracing::warn!(%error, "codex token refresh response parse failed");
            return;
        }
    };

    if refresh_resp.access_token.trim().is_empty() {
        return;
    }

    if let Some(tokens_obj) = parsed.get_mut("tokens").and_then(|t| t.as_object_mut()) {
        tokens_obj.insert(
            "access_token".to_string(),
            serde_json::Value::String(refresh_resp.access_token),
        );
        if let Some(new_refresh) = refresh_resp.refresh_token
            && !new_refresh.trim().is_empty()
        {
            tokens_obj.insert(
                "refresh_token".to_string(),
                serde_json::Value::String(new_refresh),
            );
        }
    }

    let updated = match serde_json::to_string_pretty(&parsed) {
        Ok(s) => s,
        Err(error) => {
            tracing::warn!(%error, "failed to serialize refreshed codex auth");
            return;
        }
    };

    if let Err(error) = write_atomic_private(&auth_path, updated.as_bytes()) {
        tracing::warn!(path = %auth_path.display(), %error, "failed to write codex auth");
    }

    lock_auth_cache().take();
}

fn extract_jwt_payload(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let mut padded = payload.to_string();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::URL_SAFE
        .decode(padded.as_bytes())
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn now_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn expand_tilde(input: &str) -> String {
    if let Some(rest) = input.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    if input == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return home;
    }
    input.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::EnvVarGuard;

    fn jwt_expiring_at(expires_at: i64) -> String {
        let encode = |json: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        let header = encode(r#"{"alg":"RS256"}"#.to_string());
        let payload = encode(format!(r#"{{"exp":{expires_at},"sub":"test"}}"#));
        format!("{header}.{payload}.signature")
    }

    fn auth_json(access_token: &str) -> String {
        format!(r#"{{"tokens":{{"access_token":"{access_token}","refresh_token":"rt"}}}}"#)
    }

    /// `CODEX_HOME` を空の一時ディレクトリに向け、その中の auth.json のパスを返す。
    fn codex_home() -> (tempfile::TempDir, EnvVarGuard, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard =
            EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "").also_set("CODEX_HOME", dir.path());
        let auth_path = dir.path().join("auth.json");
        (dir, guard, auth_path)
    }

    fn resolved_token() -> String {
        resolve_codex_auth().expect("resolve").bearer_token
    }

    fn set_modified(path: &Path, modified: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open")
            .set_modified(modified)
            .expect("set modified");
    }

    #[test]
    fn resolve_auth_prefers_env_var() {
        let _guard = EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "env-token-xyz");
        let auth = resolve_codex_auth().expect("resolve");
        assert_eq!(auth.bearer_token, "env-token-xyz");
        assert!(auth.account_id.is_none());
    }

    #[test]
    fn resolve_auth_reads_access_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"tokens":{"access_token":"file-access-token","refresh_token":"rt","account_id":"u-123"}}"#,
        )
        .expect("write");
        let _guard =
            EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "").also_set("CODEX_HOME", dir.path());

        let auth = resolve_codex_auth().expect("resolve");
        assert_eq!(auth.bearer_token, "file-access-token");
        assert_eq!(auth.account_id.as_deref(), Some("u-123"));
    }

    #[test]
    fn resolve_auth_falls_back_to_openai_api_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-fallback-key"}"#,
        )
        .expect("write");
        let _guard =
            EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "").also_set("CODEX_HOME", dir.path());

        let auth = resolve_codex_auth().expect("resolve");
        assert_eq!(auth.bearer_token, "sk-fallback-key");
        assert!(auth.account_id.is_none());
    }

    #[test]
    fn resolve_auth_errors_when_no_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard =
            EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "").also_set("CODEX_HOME", dir.path());

        let result = resolve_codex_auth();
        assert!(result.is_err());
    }

    #[test]
    fn file_auth_expires_shortly_before_the_jwt_does() {
        // Arrange
        let now = now_timestamp();

        // Act
        let expired =
            |remaining: i64| FileAuth::new(&jwt_expiring_at(now + remaining), None).is_expired();

        // Assert
        assert!(expired(-1));
        assert!(expired(TOKEN_EXPIRY_MARGIN_SECS - 10));
        assert!(!expired(TOKEN_EXPIRY_MARGIN_SECS + 60));
    }

    #[test]
    fn file_auth_without_a_readable_expiry_never_expires() {
        for token in ["sk-api-key", "not.a.jwt", ""] {
            assert!(!FileAuth::new(token, None).is_expired(), "{token}");
        }
    }

    #[test]
    fn default_auth_path_uses_codex_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvVarGuard::set("CODEX_HOME", dir.path());

        let path = default_codex_auth_path();
        assert_eq!(path, dir.path().join("auth.json"));
    }

    #[test]
    fn default_auth_path_defaults_to_home_codex() {
        let _guard = EnvVarGuard::set("CODEX_HOME", "");
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());

        let path = default_codex_auth_path();
        assert_eq!(path, PathBuf::from(format!("{home}/.codex/auth.json")));
    }

    #[test]
    fn resolve_auth_picks_up_an_in_place_rewrite_of_the_same_size() {
        // Arrange
        let (_dir, _guard, auth_path) = codex_home();
        std::fs::write(&auth_path, auth_json("token-a")).expect("write");
        let modified = SystemTime::now() - Duration::from_secs(60);
        set_modified(&auth_path, modified);
        assert_eq!(resolved_token(), "token-a");

        // Act
        std::fs::write(&auth_path, auth_json("token-b")).expect("rewrite");

        // Assert
        assert_eq!(resolved_token(), "token-b");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_auth_picks_up_an_atomic_replacement_with_equal_size_and_time() {
        // Arrange
        let (dir, _guard, auth_path) = codex_home();
        let modified = SystemTime::now() - Duration::from_secs(60);
        std::fs::write(&auth_path, auth_json("token-a")).expect("write");
        set_modified(&auth_path, modified);
        assert_eq!(resolved_token(), "token-a");

        // Act
        let replacement = dir.path().join("auth.json.new");
        std::fs::write(&replacement, auth_json("token-b")).expect("write replacement");
        set_modified(&replacement, modified);
        std::fs::rename(&replacement, &auth_path).expect("replace");

        // Assert
        assert_eq!(resolved_token(), "token-b");
    }

    #[test]
    fn resolve_auth_fails_once_the_file_is_deleted() {
        // Arrange
        let (_dir, _guard, auth_path) = codex_home();
        std::fs::write(&auth_path, auth_json("token-a")).expect("write");
        assert_eq!(resolved_token(), "token-a");

        // Act
        std::fs::remove_file(&auth_path).expect("remove");

        // Assert
        assert!(resolve_codex_auth().is_err());
    }

    #[tokio::test]
    async fn refreshed_token_is_returned_after_the_file_is_rewritten() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Arrange: an expired token is cached and the endpoint issues a new one.
        let (_dir, _guard, auth_path) = codex_home();
        let expired = jwt_expiring_at(1);
        let renewed = jwt_expiring_at(now_timestamp() + 3600);
        std::fs::write(&auth_path, auth_json(&expired)).expect("write");
        assert_eq!(resolved_token(), expired);
        assert!(file_token_expired());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let refresh_url = format!("http://{}", listener.local_addr().expect("address"));
        let body = format!(r#"{{"access_token":"{renewed}","refresh_token":"rt-2"}}"#);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await.expect("read request");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        });

        // Act
        refresh_token_file(&reqwest::Client::new(), &refresh_url).await;

        // Assert
        server.await.expect("server");
        assert_eq!(resolved_token(), renewed);
        assert!(!file_token_expired());
        let stored = std::fs::read_to_string(&auth_path).expect("read");
        assert!(stored.contains("rt-2"), "rotated refresh token is kept");
    }

    #[test]
    fn cache_bypassed_for_env_var() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{"tokens":{"access_token":"file-token","refresh_token":"rt"}}"#,
        )
        .expect("write");
        {
            let _guard = EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "")
                .also_set("CODEX_HOME", dir.path());
            let file_auth = resolve_codex_auth().expect("file");
            assert_eq!(file_auth.bearer_token, "file-token");
        }

        let _env_guard = EnvVarGuard::set("OPENAI_CODEX_ACCESS_TOKEN", "env-override");
        let env_auth = resolve_codex_auth().expect("env");
        assert_eq!(env_auth.bearer_token, "env-override");
    }
}
