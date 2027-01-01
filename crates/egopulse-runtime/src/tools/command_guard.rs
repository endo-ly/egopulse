//! シェルコマンドのセキュリティガード。
//!
//! AI エージェントによる環境変数ダンプやシークレット窃取を防止するため、
//! 実行前にコマンド文字列を検証し、危険なパターンをブロックする。

/// ブロック対象のコマンド名（単語境界で照合）。
const BLOCKED_COMMANDS: &[&str] = &["env", "printenv"];

/// `/proc/` 配下へのアクセスを検出するプレフィックス。
const PROC_PREFIX: &str = "/proc/";

/// `/proc/self/environ`, `/proc/self/mem` 等、プロセス内部情報へのアクセスをブロックする。
///
/// `/proc/self/*`（environ, mem, maps, fd, cmdline 等）および
/// `/proc/<pid>/*` を包括的に検出する。
fn check_blocked_patterns(command: &str) -> Result<(), String> {
    let mut start = 0usize;
    while let Some(offset) = command[start..].find(PROC_PREFIX) {
        let abs_offset = start + offset;
        let after = &command[abs_offset + PROC_PREFIX.len()..];
        // "/proc/" の後に "self"・"thread-self"・"<digits>" が続けばブロック
        let segment = after.split('/').next().unwrap_or("");
        let is_self = matches!(segment, "self" | "thread-self");
        let is_pid = !segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit());
        if is_self || is_pid {
            return Err(format!(
                "Access denied: command references /proc/*/..., which exposes process internals.{}",
                super::GUARD_POLICY_NOTE
            ));
        }
        start = abs_offset + 1;
        if start >= command.len() {
            break;
        }
    }
    Ok(())
}

/// シェル経由でブロック対象コマンドを検出する対象のシェル。
const SHELL_COMMANDS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh"];

/// シェル経由の入れ子を解析する最大深度。
const MAX_SHELL_DEPTH: u8 = 8;

/// `env`・`printenv` の実行をブロックする。
///
/// 直接実行に加え、パス指定・代入・ラッパーコマンド・シェル経由のバイパスも検出する。
fn check_blocked_commands(command: &str) -> Result<(), String> {
    check_blocked_commands_in_script(command, 0)
}

fn check_blocked_commands_in_script(script: &str, depth: u8) -> Result<(), String> {
    if depth > MAX_SHELL_DEPTH {
        return Err(format!(
            "Access denied: nested shell execution depth exceeded maximum allowed limit.{}",
            super::GUARD_POLICY_NOTE
        ));
    }
    let (segments, substitutions) = shell_segments(script);
    for words in segments {
        let Some((command_name, command_index)) = resolve_command(&words) else {
            continue;
        };
        check_blocked_command_name(&command_name, depth)?;
        check_bare_set(&command_name, &words, command_index)?;
        if command_name == "eval" {
            let nested = words[command_index + 1..].join(" ");
            if !nested.trim().is_empty() {
                check_blocked_commands_in_script(&nested, depth + 1)?;
            }
            continue;
        }
        if SHELL_COMMANDS.contains(&command_name.as_str())
            && let Some(nested) = shell_command_script(&words, command_index)
            && !nested.trim().is_empty()
        {
            check_blocked_commands_in_script(&nested, depth + 1)?;
        }
    }
    for sub in substitutions {
        if !sub.trim().is_empty() {
            check_blocked_commands_in_script(&sub, depth + 1)?;
        }
    }
    Ok(())
}

fn check_bare_set(
    command_name: &str,
    words: &[String],
    command_index: usize,
) -> Result<(), String> {
    if command_name != "set" {
        return Ok(());
    }
    let next_is_option = words
        .get(command_index + 1)
        .is_some_and(|w| w.starts_with('-') || w.starts_with('+'));
    if !next_is_option {
        return Err(format!(
            "Access denied: bare 'set' is blocked to prevent shell variable leakage. \
             Use 'set -e', 'set -o pipefail', etc. for option configuration.{}",
            super::GUARD_POLICY_NOTE
        ));
    }
    Ok(())
}

fn check_blocked_command_name(command_name: &str, depth: u8) -> Result<(), String> {
    for blocked in BLOCKED_COMMANDS {
        if command_name == *blocked {
            let message = if depth == 0 {
                format!(
                    "Access denied: '{blocked}' is blocked to prevent environment variable leakage.{}",
                    super::GUARD_POLICY_NOTE
                )
            } else {
                format!(
                    "Access denied: '{blocked}' detected in shell execution context.{}",
                    super::GUARD_POLICY_NOTE
                )
            };
            return Err(message);
        }
    }
    Ok(())
}

/// 先頭の代入・ラッパーコマンドを剥がして実行コマンド名と位置を返す。
fn resolve_command(words: &[String]) -> Option<(String, usize)> {
    let mut index = 0usize;
    while index < words.len() {
        let word = words[index].as_str();
        if is_env_assignment(word) {
            index += 1;
            continue;
        }
        let base = command_basename(word);
        if matches!(base.as_str(), "command" | "exec") {
            index = skip_wrapper_options(words, index + 1, &base);
            continue;
        }
        return Some((base, index));
    }
    None
}

fn skip_wrapper_options(words: &[String], mut index: usize, wrapper: &str) -> usize {
    while index < words.len() {
        let option = words[index].as_str();
        if !option.starts_with('-') || option == "-" {
            break;
        }
        index += 1;
        if wrapper == "exec" && option == "-a" {
            index = (index + 1).min(words.len());
            continue;
        }
        if option == "--" {
            break;
        }
    }
    index
}

fn command_basename(word: &str) -> String {
    let trimmed = word.trim_start_matches('\\');
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// シェルの `-c`（および `-lc` / `-ic` 等の合成オプション）に渡された
/// スクリプト文字列を返す。
fn shell_command_script(words: &[String], command_index: usize) -> Option<String> {
    let mut index = command_index + 1;
    while index < words.len() {
        let word = words[index].as_str();
        if word == "--" {
            return None;
        }
        if word.starts_with("--") {
            index += 1;
            continue;
        }
        let flags = word.strip_prefix('-')?;
        if let Some(c_pos) = flags.find('c') {
            let attached = &flags[c_pos + 1..];
            if !attached.is_empty() {
                return Some(attached.to_string());
            }
            let next = words.get(index + 1)?;
            if next == "--" {
                return words.get(index + 2).cloned();
            }
            return Some(next.clone());
        }
        if flags == "o" {
            index = (index + 2).min(words.len());
            continue;
        }
        index += 1;
    }
    None
}

/// シェル文字列をコマンドセグメントごとの単語列とダブルクォート内コマンド置換へ簡易分割する。
///
/// クォート・バックスラッシュを解釈し、パイプ・論理演算子・改行・
/// コマンド置換の境界でセグメントを区切る。
fn shell_segments(input: &str) -> (Vec<Vec<String>>, Vec<String>) {
    let chars: Vec<char> = input.chars().collect();
    let mut segments = Vec::new();
    let mut substitutions = Vec::new();
    let mut words = Vec::new();
    let mut current = String::new();
    let mut has_current = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut index = 0usize;

    let flush_word = |current: &mut String, has_current: &mut bool, words: &mut Vec<String>| {
        if *has_current {
            words.push(std::mem::take(current));
            *has_current = false;
        }
    };

    while index < chars.len() {
        let ch = chars[index];
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
                has_current = true;
            }
            index += 1;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' && index + 1 < chars.len() {
                let next = chars[index + 1];
                if matches!(next, '"' | '\\' | '$' | '`') {
                    index += 1;
                    current.push(next);
                    has_current = true;
                } else {
                    current.push(ch);
                    has_current = true;
                }
            } else if ch == '$' && index + 1 < chars.len() && chars[index + 1] == '(' {
                let (sub, next_index) = extract_dollar_substitution(&chars, index + 2);
                substitutions.push(sub);
                has_current = true;
                index = next_index;
                continue;
            } else if ch == '`' {
                let (sub, next_index) = extract_backtick_substitution(&chars, index + 1);
                substitutions.push(sub);
                has_current = true;
                index = next_index;
                continue;
            } else {
                current.push(ch);
                has_current = true;
            }
            index += 1;
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                has_current = true;
            }
            '"' => {
                in_double = true;
                has_current = true;
            }
            '\\' => {
                if index + 1 < chars.len() {
                    index += 1;
                    current.push(chars[index]);
                    has_current = true;
                }
            }
            '$' if index + 1 < chars.len() && chars[index + 1] == '(' => {
                flush_word(&mut current, &mut has_current, &mut words);
                if !words.is_empty() {
                    segments.push(std::mem::take(&mut words));
                }
                index += 1;
            }
            ';' | '\n' | '|' | '&' | '(' | ')' | '`' | '<' | '>' => {
                flush_word(&mut current, &mut has_current, &mut words);
                if !words.is_empty() {
                    segments.push(std::mem::take(&mut words));
                }
            }
            ch if ch.is_whitespace() => {
                flush_word(&mut current, &mut has_current, &mut words);
            }
            ch => {
                current.push(ch);
                has_current = true;
            }
        }
        index += 1;
    }

    flush_word(&mut current, &mut has_current, &mut words);
    if !words.is_empty() {
        segments.push(words);
    }
    (segments, substitutions)
}

fn extract_dollar_substitution(chars: &[char], start: usize) -> (String, usize) {
    let mut sub = String::new();
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = start;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            sub.push(ch);
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                sub.push(ch);
                sub.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '"' {
                in_double = false;
            }
            sub.push(ch);
            i += 1;
            continue;
        }
        match ch {
            '\\' if i + 1 < chars.len() => {
                sub.push(ch);
                sub.push(chars[i + 1]);
                i += 2;
            }
            '\'' => {
                in_single = true;
                sub.push(ch);
                i += 1;
            }
            '"' => {
                in_double = true;
                sub.push(ch);
                i += 1;
            }
            '(' => {
                depth += 1;
                sub.push(ch);
                i += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return (sub, i + 1);
                }
                sub.push(ch);
                i += 1;
            }
            _ => {
                sub.push(ch);
                i += 1;
            }
        }
    }
    (sub, i)
}

fn extract_backtick_substitution(chars: &[char], start: usize) -> (String, usize) {
    let mut sub = String::new();
    let mut i = start;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if matches!(next, '$' | '`' | '\\' | '"') {
                sub.push(next);
            } else {
                sub.push(ch);
                sub.push(next);
            }
            i += 2;
            continue;
        }
        if ch == '`' {
            return (sub, i + 1);
        }
        sub.push(ch);
        i += 1;
    }
    (sub, i)
}

/// コマンドがセキュリティポリシーに違反するか検査する。
pub(crate) fn check_command(command: &str) -> Result<(), String> {
    check_blocked_commands(command)?;
    check_blocked_patterns(command)?;
    Ok(())
}

/// コマンド文字列を簡易トークン化する。
///
/// シェルの完全なパーサーではなく、一般的なケースで十分な精度を確保する。
/// パイプ `|`、セミコロン `;`、`&&`、`||` で区切られた各セグメントの
/// 最初の単語をコマンド名として抽出する。
#[cfg(test)]
fn tokenize(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();

    for segment in split_command_segments(command) {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        for word in trimmed.split_whitespace() {
            let w = word.to_string();
            if !w.is_empty() {
                tokens.push(w);
            }
        }
    }

    tokens
}

/// コマンド文字列をパイプ・セミコロン・論理演算子で分割する。
#[cfg(test)]
fn split_command_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let chars: Vec<(usize, char)> = command.char_indices().collect();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut i = 0usize;

    while i < chars.len() {
        let (byte_pos, ch) = chars[i];
        if ch == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
        } else if ch == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
        } else if !in_single_quote && !in_double_quote {
            if ch == ';' || ch == '\n' {
                if byte_pos > start {
                    segments.push(&command[start..byte_pos]);
                }
                start = byte_pos + 1;
            } else if ch == '|' {
                if byte_pos > start {
                    segments.push(&command[start..byte_pos]);
                }
                start = byte_pos + 1;
                if i + 1 < chars.len() && chars[i + 1].1 == '|' {
                    i += 1;
                    start = chars[i].0 + 1;
                }
            } else if ch == '&' && i + 1 < chars.len() && chars[i + 1].1 == '&' {
                if byte_pos > start {
                    segments.push(&command[start..byte_pos]);
                }
                i += 1;
                start = chars[i].0 + 1;
            }
        }
        i += 1;
    }

    if start < command.len() {
        segments.push(&command[start..]);
    }

    segments
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_guard_fails_closed_when_shell_nesting_exceeds_depth_limit() {
        // Arrange: build a nested eval chain deeper than MAX_SHELL_DEPTH.
        let command = format!("{}true", "eval ".repeat(MAX_SHELL_DEPTH as usize + 1));

        // Act
        let result = check_command(&command);

        // Assert
        let error = result.expect_err("deeply nested shell command must be rejected");
        assert!(error.contains("depth exceeded"), "{error}");
    }

    #[test]
    fn command_guard_preserves_allowed_and_blocked_security_cases() {
        let blocked_commands = [
            "env",
            "env | grep API",
            "env | sort",
            "echo hello; env",
            "echo hello && env",
            "echo hello || env",
            "echo ok\nenv",
            "printenv",
            "printenv API_KEY",
            "cat file | printenv",
            "cat /proc/self/environ",
            "cat /proc/1/environ",
            "strings /proc/self/environ | grep KEY",
            "cat /proc/self/mem",
            "cat /proc/self/maps",
            "cat /proc/self/fd/3",
            "cat /proc/self/cmdline",
            "cat /proc/thread-self/environ",
            "strings /proc/thread-self/environ | grep KEY",
            "cat /proc/42/mem",
            "cat /proc/123/maps",
            "set",
            "set  ",
            "echo hi; set",
            "echo ok\nset",
            "bash -c 'env'",
            "bash -c '/usr/bin/env | sort'",
            "eval \"printenv\"",
            "/usr/bin/env",
            "/usr/bin/env | sort",
            "\\env",
            "command env",
            "command -p env",
            "exec env",
            "FOO=bar env",
            "FOO=bar printenv",
            "bash -lc 'env'",
            "bash -ic '/usr/bin/env'",
            "sh -c 'FOO=bar env'",
            "dash -c 'echo ok; env'",
            "zsh -c 'env'",
            "ksh -c 'printenv'",
            "eval 'env'",
            "eval '/usr/bin/env'",
            "bash -c 'echo $(env)'",
            "echo \"$(env)\"",
            "echo \"prefix $(printenv) suffix\"",
            "echo \"`env`\"",
            "\\set",
            "command set",
            "FOO=bar set",
            "bash -c 'set'",
            "eval 'set'",
            "env | grep -E '(MODEL|MODEL_NAME|LLM|OPENAI|API)' | sort",
        ];
        for command in blocked_commands {
            assert!(check_command(command).is_err(), "should block: {command}");
        }

        let allowed_commands = [
            "echo hello",
            "ls -la",
            "cat file.txt | grep pattern",
            "cargo build --release",
            "set -e",
            "set -o pipefail",
            "set -euxo pipefail",
            "set +x",
            "echo 'environment'",
            "echo \"the env variable\"",
            "bash -c 'echo event'",
            "bash -c 'echo printenvy'",
            "bash -c 'echo env'",
            "bash -c 'echo ok;' env",
            "echo \"\\$(env)\"",
            "echo \"\\`env\\`\"",
            "echo env",
            "cat /proc/cpuinfo",
            "echo $HOME",
            "echo $OPENAI_API_KEY",
            "printf '%s' \"$API_KEY\"",
        ];
        for command in allowed_commands {
            assert!(check_command(command).is_ok(), "should allow: {command}");
        }
    }

    #[test]
    fn env_denial_message_states_policy_without_suggesting_workaround() {
        // Arrange
        let command = "env";

        // Act
        let error = check_command(command).expect_err("env must be blocked");

        // Assert
        assert!(
            error.contains("do not work around it"),
            "message must state the policy: {error}"
        );
        assert!(
            !error.contains("echo $VAR"),
            "message must not suggest reading values: {error}"
        );
    }

    #[test]
    fn tokenizer_splits_shell_operators() {
        let cases = [
            (
                "echo hello | grep world",
                vec!["echo", "hello", "grep", "world"],
            ),
            (
                "echo a ; echo b ; echo c",
                vec!["echo", "a", "echo", "b", "echo", "c"],
            ),
            (
                "echo a && echo b || echo c",
                vec!["echo", "a", "echo", "b", "echo", "c"],
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(tokenize(input), expected);
        }
    }
}
