//! 対話型セットアップウィザードのエントリポイント。
//!
//! 実際のフロー実装は `wizard` モジュールを参照。本モジュールは
//! `main.rs` から呼ばれる後方互換エントリポイントのみを公開する。

mod channels;
pub(crate) mod inputs;
pub(crate) mod prompts;
mod provider;
mod summary;
pub(crate) mod wizard;

use egopulse_runtime::error::{EgoPulseError, SetupWizardError};

/// Runs the interactive setup wizard and writes the resulting configuration file.
///
/// Thin wrapper around `wizard::run` for backwards-compatible entrypoint.
/// A user-initiated abort is treated as a successful cancellation and returns
/// `Ok(())`; genuine setup failures are surfaced via [`EgoPulseError`].
///
/// # Errors
///
/// Returns `Err(EgoPulseError::SetupWizard(_))` when the wizard fails due to
/// prompt I/O, validation, config save, or config path resolution errors.
pub(crate) async fn run_setup_wizard() -> Result<(), EgoPulseError> {
    match wizard::run() {
        Ok(()) => Ok(()),
        Err(SetupWizardError::Aborted) => Ok(()),
        Err(error) => Err(EgoPulseError::from(error)),
    }
}

/// Agent label を agent id へ正規化する。
///
/// ASCII 英小文字化 → 非ASCII英数字をハイフンへ置換 → 連続ハイフンを圧縮 →
/// 前後のハイフンを削除し、結果が空文字列になった場合は `"default"` を返す。
pub(crate) fn slugify_agent_id(label: &str) -> String {
    let slug = compress_and_trim(
        label
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }),
    );
    if slug.is_empty() {
        "default".to_string()
    } else {
        slug
    }
}

fn compress_and_trim<I: Iterator<Item = char>>(chars: I) -> String {
    let mut result = String::new();
    let mut prev_hyphen = false;
    for c in chars {
        if c == '-' {
            if !prev_hyphen && !result.is_empty() {
                result.push('-');
            }
            prev_hyphen = true;
        } else {
            result.push(c);
            prev_hyphen = false;
        }
    }
    while result.ends_with('-') {
        result.pop();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::slugify_agent_id;

    #[test]
    fn slugify_covers_normalization_and_fallback_cases() {
        let cases = [
            ("Lyre", "lyre"),
            ("My Agent", "my-agent"),
            ("Vega 2", "vega-2"),
            ("  Multi   Space  ", "multi-space"),
            ("", "default"),
            ("!!!", "default"),
            ("   ", "default"),
            ("日本語Agent", "agent"),
        ];

        for (input, expected) in cases {
            assert_eq!(slugify_agent_id(input), expected, "input: {input:?}");
        }
    }
}
