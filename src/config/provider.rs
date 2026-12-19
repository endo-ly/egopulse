//! Provider identity and credential-policy predicates.

use url::Url;

/// OpenAI Codex プロバイダーの識別子。
const CODEX_PROVIDER: &str = "openai-codex";

/// `openai-codex` プロバイダーかどうかを判定する。
pub(crate) fn is_codex_provider(provider: &str) -> bool {
    provider.eq_ignore_ascii_case(CODEX_PROVIDER)
}

/// api_key 未設定を許容するプロバイダーかどうかを判定する。
///
/// ローカルホスト向けプロバイダーに加えて、`openai-codex` もトークンを
/// `~/.codex/auth.json` から読み取るため api_key 不要。
pub(crate) fn provider_allows_empty_api_key(provider: &str, base_url: &str) -> bool {
    if is_codex_provider(provider) {
        return true;
    }
    is_local_url(base_url)
}

fn is_local_url(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url) else {
        return false;
    };
    matches!(
        url.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("0.0.0.0") | Some("::1")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_codex_provider_detects_codex() {
        assert!(is_codex_provider("openai-codex"));
        assert!(is_codex_provider("OPENAI-CODEX"));
        assert!(is_codex_provider("OpenAI-Codex"));
        assert!(!is_codex_provider("openai"));
        assert!(!is_codex_provider("codex"));
    }

    #[test]
    fn provider_allows_empty_api_key_includes_codex() {
        assert!(provider_allows_empty_api_key(
            "openai-codex",
            "https://chatgpt.com/backend-api/codex"
        ));
        assert!(provider_allows_empty_api_key(
            "openai-codex",
            "https://remote.example.com/v1"
        ));
        assert!(provider_allows_empty_api_key(
            "anything",
            "http://127.0.0.1:1234/v1"
        ));
        assert!(!provider_allows_empty_api_key(
            "openai",
            "https://api.openai.com/v1"
        ));
    }
}
