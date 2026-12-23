//! Markdown-to-speech text normalization and TTS chunk splitting.

/// Maximum nesting depth honoured by the inline Markdown scanner.
const MAX_INLINE_DEPTH: usize = 32;

/// Sentence-closing characters kept with the sentence they close.
const CLOSING_CHARS: &[char] = &[
    '」', '』', '）', '】', '〉', '》', '"', '”', '’', '\'', ')', ']', '}',
];

/// Returns `markdown` converted to plain text suitable for speech synthesis.
///
/// Fenced code blocks and Markdown tables (a pipe block containing a
/// separator row) are dropped, images are dropped, links keep only their
/// label, bare URLs are dropped, and structural or emphasis markers are
/// removed while their text content is kept. Blank lines are collapsed so
/// at most one empty line separates paragraphs.
pub fn speakable_text(markdown: &str) -> String {
    let lines = remove_table_blocks(&remove_fenced_code_blocks(markdown));

    let mut out: Vec<String> = Vec::new();
    for line in lines {
        let Some(text) = speech_line(line) else {
            continue;
        };
        let text = text.trim().to_string();
        if text.is_empty() {
            if out.last().is_some_and(|last| !last.is_empty()) {
                out.push(String::new());
            }
            continue;
        }
        out.push(text);
    }
    out.join("\n").trim().to_string()
}

/// Splits `text` into TTS chunks of at most `max_chars` characters.
///
/// Paragraphs (separated by blank lines) are never merged. Within a
/// paragraph, sentences are greedily packed; overlong sentences fall back
/// to clause delimiters and finally to hard character boundaries. A
/// `max_chars` of zero yields no chunks, since no non-empty chunk can fit.
pub fn split_for_tts(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || text.trim().is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    for paragraph in split_paragraphs(text) {
        let mut units: Vec<String> = Vec::new();
        for sentence in split_sentences(&paragraph) {
            if char_count(&sentence) <= max_chars {
                units.push(sentence);
                continue;
            }
            for fragment in fallback_split(&sentence) {
                if char_count(&fragment) <= max_chars {
                    units.push(fragment);
                } else {
                    units.extend(hard_split(&fragment, max_chars));
                }
            }
        }
        chunks.extend(pack_units(&units, max_chars));
    }
    chunks
}

fn char_count(text: &str) -> usize {
    text.chars().count()
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// speakable_text: block-level passes
// ---------------------------------------------------------------------------

fn fence_marker(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    let mut chars = trimmed.chars();
    let marker = chars.next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let run = 1 + chars.take_while(|c| *c == marker).count();
    (run >= 3).then_some((marker, run))
}

fn is_fence_close(line: &str, marker: char, len: usize) -> bool {
    let trimmed = line.trim();
    trimmed.chars().count() >= len && trimmed.chars().all(|c| c == marker)
}

fn remove_fenced_code_blocks(markdown: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        match fence {
            Some((marker, len)) => {
                if is_fence_close(line, marker, len) {
                    fence = None;
                }
            }
            None => match fence_marker(line) {
                Some(open) => fence = Some(open),
                None => out.push(line),
            },
        }
    }
    out
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('-') {
        return false;
    }
    let body = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let body = body.strip_suffix('|').unwrap_or(body);
    !body.is_empty()
        && body.split('|').all(|cell| {
            let cell = cell.trim();
            let cell = cell.strip_prefix(':').unwrap_or(cell);
            let cell = cell.strip_suffix(':').unwrap_or(cell);
            !cell.is_empty() && cell.chars().all(|c| c == '-')
        })
}

fn remove_table_blocks<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim().is_empty() || !lines[index].contains('|') {
            out.push(lines[index]);
            index += 1;
            continue;
        }
        let mut end = index;
        while end < lines.len() && !lines[end].trim().is_empty() && lines[end].contains('|') {
            end += 1;
        }
        let block = &lines[index..end];
        let is_table = block.len() >= 2 && is_table_separator(block[1]);
        if !is_table {
            out.extend_from_slice(block);
        }
        index = end;
    }
    out
}

/// Applies line-level marker stripping, then inline conversion.
/// Returns `None` for horizontal rules, which vanish entirely.
fn speech_line(line: &str) -> Option<String> {
    if is_horizontal_rule(line) {
        return None;
    }
    let mut rest = line.trim_start();
    rest = strip_blockquote(rest);
    rest = strip_heading(rest);
    rest = strip_list_marker(rest);
    rest = strip_blockquote(rest);
    Some(collapse_horizontal_whitespace(&inline_to_speech(rest, 0)))
}

fn collapse_horizontal_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if c == ' ' || c == '\t' {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

fn is_horizontal_rule(line: &str) -> bool {
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for c in line.chars() {
        if c == ' ' || c == '\t' {
            continue;
        }
        match marker {
            None => {
                if !matches!(c, '-' | '*' | '_') {
                    return false;
                }
                marker = Some(c);
                count = 1;
            }
            Some(m) if c == m => count += 1,
            Some(_) => return false,
        }
    }
    count >= 3
}

fn strip_blockquote(line: &str) -> &str {
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start();
        let Some(after) = trimmed.strip_prefix('>') else {
            return rest;
        };
        rest = after.strip_prefix(' ').unwrap_or(after);
    }
}

fn strip_heading(line: &str) -> &str {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) {
        let after = &line[hashes..];
        if after.starts_with(|c: char| c.is_whitespace()) {
            return after.trim_start();
        }
    }
    line
}

fn strip_list_marker(line: &str) -> &str {
    let bytes = line.as_bytes();
    if bytes.len() >= 2
        && matches!(bytes[0], b'-' | b'*' | b'+')
        && (bytes[1] == b' ' || bytes[1] == b'\t')
    {
        return line[2..].trim_start();
    }
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let after = &line[digits..];
        if let Some(rest) = after.strip_prefix('.') {
            // Require whitespace (or end of line) after the dot so values
            // such as `3.14` at the start of a line survive.
            if rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace()) {
                return rest.trim_start();
            }
        }
    }
    line
}

// ---------------------------------------------------------------------------
// speakable_text: inline pass
// ---------------------------------------------------------------------------

fn is_url_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '-' | '.'
                | '_'
                | '~'
                | ':'
                | '/'
                | '?'
                | '#'
                | '['
                | ']'
                | '@'
                | '!'
                | '$'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | '+'
                | ','
                | ';'
                | '='
                | '%'
        )
}

fn is_closer(c: char) -> bool {
    CLOSING_CHARS.contains(&c)
}

fn run_len(chars: &[char], start: usize, needle: char) -> usize {
    let mut len = 0;
    while start + len < chars.len() && chars[start + len] == needle {
        len += 1;
    }
    len
}

fn find_bracket_close(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = open;
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Parses `[label](destination)` or `[label][reference]` at `open`.
/// Returns the label range and the index just past the construct.
fn parse_link(chars: &[char], open: usize) -> Option<(usize, usize, usize)> {
    let close = find_bracket_close(chars, open)?;
    let after = close + 1;
    if after < chars.len() && chars[after] == '(' {
        let end = parse_link_destination(chars, after)?;
        return Some((open + 1, close, end));
    }
    if after < chars.len() && chars[after] == '[' {
        let ref_close = find_bracket_close(chars, after)?;
        return Some((open + 1, close, ref_close + 1));
    }
    None
}

fn parse_link_destination(chars: &[char], open_paren: usize) -> Option<usize> {
    let mut index = open_paren + 1;
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    if index < chars.len() && chars[index] == '<' {
        let mut cursor = index + 1;
        while cursor < chars.len() && chars[cursor] != '>' {
            cursor += 1;
        }
        if cursor >= chars.len() {
            return None;
        }
        cursor += 1;
        while cursor < chars.len() && chars[cursor].is_whitespace() {
            cursor += 1;
        }
        return (cursor < chars.len() && chars[cursor] == ')').then_some(cursor + 1);
    }
    let mut depth = 1usize;
    let mut quoted = false;
    while index < chars.len() {
        let c = chars[index];
        match c {
            '\\' => index += 1,
            '"' if index == open_paren + 1 || chars[index - 1].is_whitespace() => {
                quoted = !quoted;
            }
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Trims trailing sentence punctuation and unbalanced closers off a bare
/// URL so only the URL itself is dropped.
fn trim_url_end(chars: &[char], start: usize, mut end: usize) -> usize {
    loop {
        if end <= start {
            return end;
        }
        let last = chars[end - 1];
        let drop_it = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' => true,
            ')' => {
                let slice = &chars[start..end];
                slice.iter().filter(|c| **c == ')').count()
                    > slice.iter().filter(|c| **c == '(').count()
            }
            ']' => {
                let slice = &chars[start..end];
                slice.iter().filter(|c| **c == ']').count()
                    > slice.iter().filter(|c| **c == '[').count()
            }
            _ => false,
        };
        if !drop_it {
            return end;
        }
        end -= 1;
    }
}

fn find_code_close(chars: &[char], from: usize, ticks: usize) -> Option<usize> {
    let mut index = from;
    while index < chars.len() {
        if chars[index] == '`' {
            let run = run_len(chars, index, '`');
            if run == ticks {
                return Some(index);
            }
            index += run;
        } else {
            index += 1;
        }
    }
    None
}

fn can_open_emphasis(chars: &[char], start: usize, delim: char, delim_len: usize) -> bool {
    let next = chars.get(start + delim_len);
    let next_ok = next.is_some_and(|c| !c.is_whitespace());
    if !next_ok {
        return false;
    }
    if delim == '_' {
        // Underscore emphasis cannot open inside a word, which keeps
        // identifiers such as `snake_case` intact.
        if start > 0 {
            let prev = chars[start - 1];
            if prev.is_alphanumeric() || prev == '_' {
                return false;
            }
        }
    }
    true
}

fn find_emphasis_close(
    chars: &[char],
    inner_start: usize,
    delim: char,
    delim_len: usize,
) -> Option<usize> {
    let mut index = inner_start;
    while index < chars.len() {
        if chars[index] != delim {
            index += 1;
            continue;
        }
        let run = run_len(chars, index, delim);
        if run < delim_len || (delim_len == 1 && run == 2) {
            index += run;
            continue;
        }
        let prev_ok = index > inner_start && !chars[index - 1].is_whitespace();
        let next_ok = if delim == '_' {
            chars.get(index + run).is_none_or(|c| !c.is_alphanumeric())
        } else {
            true
        };
        if prev_ok && next_ok {
            // The outer delimiter owns the end of a longer run, so markers
            // of a nested span stay inside the returned range.
            return Some(index + run - delim_len);
        }
        index += run;
    }
    None
}

fn inline_to_speech(text: &str, depth: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    inline_chars_to_speech(&chars, depth)
}

fn inline_chars_to_speech(chars: &[char], depth: usize) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    while index < chars.len() {
        let c = chars[index];

        if c == '\\' && index + 1 < chars.len() && chars[index + 1].is_ascii_punctuation() {
            out.push(chars[index + 1]);
            index += 2;
            continue;
        }

        if c == '`' {
            let ticks = run_len(chars, index, '`');
            match find_code_close(chars, index + ticks, ticks) {
                Some(close) => {
                    out.extend(&chars[index + ticks..close]);
                    index = close + ticks;
                }
                None => index += ticks,
            }
            continue;
        }

        if depth < MAX_INLINE_DEPTH {
            if c == '!'
                && index + 1 < chars.len()
                && chars[index + 1] == '['
                && let Some((_, _, end)) = parse_link(chars, index + 1)
            {
                index = end;
                continue;
            }
            if c == '['
                && let Some((label_start, label_end, end)) = parse_link(chars, index)
            {
                out.push_str(&inline_chars_to_speech(
                    &chars[label_start..label_end],
                    depth + 1,
                ));
                index = end;
                continue;
            }
        }

        if c == '<'
            && (text_starts_with(chars, index + 1, "http://")
                || text_starts_with(chars, index + 1, "https://"))
        {
            let mut end = index + 1;
            while end < chars.len() && is_url_char(chars[end]) {
                end += 1;
            }
            if end < chars.len() && chars[end] == '>' {
                index = end + 1;
                continue;
            }
        }

        if text_starts_with(chars, index, "http://") || text_starts_with(chars, index, "https://") {
            let mut end = index;
            while end < chars.len() && is_url_char(chars[end]) {
                end += 1;
            }
            index = trim_url_end(chars, index, end);
            continue;
        }

        if c == '~'
            && index + 1 < chars.len()
            && chars[index + 1] == '~'
            && let Some(close) = find_strikethrough_close(chars, index + 2)
        {
            if depth < MAX_INLINE_DEPTH {
                out.push_str(&inline_chars_to_speech(&chars[index + 2..close], depth + 1));
            } else {
                out.extend(&chars[index + 2..close]);
            }
            index = close + 2;
            continue;
        }

        if c == '*' || c == '_' {
            if depth < MAX_INLINE_DEPTH {
                let run = run_len(chars, index, c);
                let delim_len = if run >= 2 { 2 } else { 1 };
                let inner_start = index + delim_len;
                if can_open_emphasis(chars, index, c, delim_len)
                    && let Some(close) = find_emphasis_close(chars, inner_start, c, delim_len)
                {
                    out.push_str(&inline_chars_to_speech(
                        &chars[inner_start..close],
                        depth + 1,
                    ));
                    index = close + delim_len;
                    continue;
                }
            }
            out.push(c);
            index += 1;
            continue;
        }

        out.push(c);
        index += 1;
    }
    out
}

fn text_starts_with(chars: &[char], start: usize, prefix: &str) -> bool {
    let prefix: Vec<char> = prefix.chars().collect();
    chars.len() - start >= prefix.len() && chars[start..start + prefix.len()] == prefix[..]
}

fn find_strikethrough_close(chars: &[char], inner_start: usize) -> Option<usize> {
    let mut index = inner_start;
    while index + 1 < chars.len() {
        if chars[index] == '~' && chars[index + 1] == '~' {
            let inner = &chars[inner_start..index];
            if !inner.is_empty()
                && !inner[0].is_whitespace()
                && !inner[inner.len() - 1].is_whitespace()
            {
                return Some(index);
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// split_for_tts
// ---------------------------------------------------------------------------

fn split_paragraphs(text: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join("\n"));
    }
    paragraphs
}

fn is_japanese_terminator(c: char) -> bool {
    matches!(c, '。' | '！' | '？')
}

fn extend_over_closers(chars: &[char], mut end: usize) -> usize {
    while end < chars.len()
        && (is_closer(chars[end])
            || is_japanese_terminator(chars[end])
            || matches!(chars[end], '.' | '!' | '?'))
    {
        end += 1;
    }
    end
}

fn split_sentences(paragraph: &str) -> Vec<String> {
    let chars: Vec<char> = paragraph.chars().collect();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let c = chars[index];
        if c == '\n' {
            push_sentence(&mut sentences, &chars[start..index]);
            start = index + 1;
            index += 1;
            continue;
        }
        if is_japanese_terminator(c) {
            let end = extend_over_closers(&chars, index + 1);
            push_sentence(&mut sentences, &chars[start..end]);
            start = end;
            index = end;
            continue;
        }
        if matches!(c, '.' | '!' | '?') {
            // The terminator only ends a sentence when whitespace or the
            // end of the paragraph follows the terminator (and any closing
            // characters). This keeps `3.14` and `example.com` intact.
            let mut lookahead = index + 1;
            while lookahead < chars.len() && is_closer(chars[lookahead]) {
                lookahead += 1;
            }
            if lookahead >= chars.len() || chars[lookahead].is_whitespace() {
                let end = extend_over_closers(&chars, index + 1);
                push_sentence(&mut sentences, &chars[start..end]);
                start = end;
                index = end;
                continue;
            }
        }
        index += 1;
    }
    push_sentence(&mut sentences, &chars[start..]);
    sentences
}

fn push_sentence(sentences: &mut Vec<String>, slice: &[char]) {
    let raw: String = slice.iter().collect();
    let normalized = normalize_whitespace(&raw);
    if !normalized.is_empty() {
        sentences.push(normalized);
    }
}

fn is_fallback_delimiter(chars: &[char], index: usize) -> bool {
    match chars[index] {
        '、' | '，' | '；' | '：' => true,
        ',' | ';' | ':' => {
            let digit_pair = (index > 0 && chars[index - 1].is_ascii_digit())
                && chars.get(index + 1).is_some_and(|c| c.is_ascii_digit());
            !digit_pair
        }
        _ => false,
    }
}

fn fallback_split(sentence: &str) -> Vec<String> {
    let chars: Vec<char> = sentence.chars().collect();
    let mut fragments = Vec::new();
    let mut start = 0usize;
    for index in 0..chars.len() {
        if is_fallback_delimiter(&chars, index) {
            push_sentence(&mut fragments, &chars[start..=index]);
            start = index + 1;
        }
    }
    push_sentence(&mut fragments, &chars[start..]);
    fragments
}

fn hard_split(text: &str, max_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut pieces = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        while start < chars.len() && chars[start].is_whitespace() {
            start += 1;
        }
        if start >= chars.len() {
            break;
        }
        let remaining = chars.len() - start;
        if remaining <= max_chars {
            push_sentence(&mut pieces, &chars[start..]);
            break;
        }
        let window_end = start + max_chars;
        // Prefer breaking at the last whitespace in the window when it is
        // not too early, so words, decimals, and domains stay intact.
        let word_break = (start + max_chars / 2..window_end)
            .rev()
            .find(|&index| chars[index].is_whitespace());
        let end = word_break.unwrap_or(window_end);
        push_sentence(&mut pieces, &chars[start..end]);
        start = if end == window_end { end } else { end + 1 };
    }
    pieces
}

/// Whether joining two packed units needs a separating space. A space is
/// inserted when the join could glue words together: across a line break
/// between word characters, or after ASCII sentence/clause punctuation.
fn needs_space(left: char, right: char) -> bool {
    (left.is_ascii_alphanumeric() && right.is_alphanumeric())
        || (right.is_ascii_alphanumeric() && left.is_alphanumeric())
        || (matches!(left, '.' | '!' | '?' | ',' | ';' | ':') && right.is_ascii_alphanumeric())
}

fn pack_units(units: &[String], max_chars: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;
    for unit in units {
        if current.is_empty() {
            current = unit.clone();
            current_chars = char_count(unit);
            continue;
        }
        let separator = needs_space(
            current.chars().last().unwrap_or_default(),
            unit.chars().next().unwrap_or_default(),
        );
        let added = unit.chars().count() + usize::from(separator);
        if current_chars + added <= max_chars {
            if separator {
                current.push(' ');
            }
            current.push_str(unit);
            current_chars += added;
        } else {
            chunks.push(std::mem::take(&mut current));
            current = unit.clone();
            current_chars = char_count(unit);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stripped_whitespace(text: &str) -> String {
        text.chars().filter(|c| !c.is_whitespace()).collect()
    }

    fn assert_chunks_preserve(test_text: &str, max_chars: usize) -> Vec<String> {
        // Arrange / Act
        let chunks = split_for_tts(test_text, max_chars);

        // Assert
        assert!(
            chunks.iter().all(|c| char_count(c) <= max_chars),
            "chunk exceeds max_chars: {chunks:?}"
        );
        assert!(
            chunks.iter().all(|c| !c.trim().is_empty()),
            "blank chunk produced: {chunks:?}"
        );
        assert_eq!(
            stripped_whitespace(&chunks.concat()),
            stripped_whitespace(test_text),
            "non-whitespace characters were lost or invented: {chunks:?}"
        );
        chunks
    }

    #[test]
    fn speakable_text_removes_fenced_code_blocks() {
        // Arrange
        let markdown = "Before.\n```rust\nlet x = 1;\n```\nAfter.\n~~~\nplain code\n~~~~\nEnd.";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(result, "Before.\nAfter.\nEnd.");
    }

    #[test]
    fn speakable_text_keeps_fence_open_until_same_or_longer_close() {
        // Arrange
        let markdown = "Start.\n````\n```\nstill code\n````\nDone.";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(result, "Start.\nDone.");
    }

    #[test]
    fn speakable_text_drops_unclosed_fence_to_end() {
        // Arrange
        let markdown = "Keep this.\n```\ncode forever\nmore code";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(result, "Keep this.");
    }

    #[test]
    fn speakable_text_removes_tables_with_separator_only() {
        // Arrange
        let markdown =
            "Intro.\n| Name | Value |\n| --- | --- |\n| a | 1 |\n\n| not | a table |\njust pipes.";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert!(!result.contains("Name"), "table header leaked: {result}");
        assert!(result.contains("not | a table"), "pipe text lost: {result}");
    }

    #[test]
    fn speakable_text_removes_tables_without_trailing_pipes() {
        // Arrange
        let markdown = "Intro.\n| Name | Value\n|---|---\n| a | 1\n\nOutro.";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(result, "Intro.\n\nOutro.");
    }

    #[test]
    fn speakable_text_removes_nested_emphasis_markers() {
        // Arrange
        let markdown = "***both*** **bold *inner*** *italic **inner*** ___under___";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(result, "both bold inner italic inner under");
    }

    #[test]
    fn speakable_text_keeps_link_labels_and_drops_images() {
        // Arrange
        let markdown = "See [the docs](https://example.com/a_(b)) and ![chart](img.png) linked [![alt](img.png)](https://example.com) end.";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert!(result.contains("the docs"), "link label lost: {result}");
        assert!(!result.contains("example.com"), "url leaked: {result}");
        assert!(!result.contains("chart"), "image alt leaked: {result}");
        assert!(
            result.contains("and linked end."),
            "linked image should vanish: {result}"
        );
    }

    #[test]
    fn speakable_text_removes_bare_urls_without_swallowing_japanese() {
        // Arrange
        let markdown = "詳細は https://example.com。次の文です。\n（https://example.com）も参照。\n参照 (https://example.com) 終わり。";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert!(!result.contains("example.com"), "url leaked: {result}");
        assert!(
            result.contains("次の文です"),
            "following sentence lost: {result}"
        );
        assert!(result.contains("も参照"), "text after url lost: {result}");
        assert!(result.contains("）"), "closing paren lost: {result}");
        assert!(result.contains("()"), "ascii parens lost: {result}");
        assert!(result.contains("終わり"), "{result}");
    }

    #[test]
    fn speakable_text_removes_angle_autolinks() {
        // Arrange
        let markdown = "Open <https://example.com/path> now.";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(result, "Open now.");
    }

    #[test]
    fn speakable_text_strips_structure_but_preserves_decimal() {
        // Arrange
        let markdown = "# Title\n> quoted words\n---\n- first item\n1. second item\n3.14 is pi\n***\nbody text";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert!(result.contains("Title"), "{result}");
        assert!(result.contains("quoted words"), "{result}");
        assert!(result.contains("first item"), "{result}");
        assert!(result.contains("second item"), "{result}");
        assert!(result.contains("3.14 is pi"), "decimal broken: {result}");
        assert!(!result.contains('#'), "{result}");
        assert!(!result.contains("---"), "{result}");
    }

    #[test]
    fn speakable_text_removes_emphasis_markers_but_keeps_symbols_in_words() {
        // Arrange
        let markdown =
            "**bold** *italic* __strong__ _em_ `code()` ~~struck~~ snake_case_name a_b and 2 * 3";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(
            result,
            "bold italic strong em code() struck snake_case_name a_b and 2 * 3"
        );
    }

    #[test]
    fn speakable_text_collapses_blank_lines_and_trims() {
        // Arrange
        let markdown = "\n\nFirst.\n\n\n\nSecond.\n\n";

        // Act
        let result = speakable_text(markdown);

        // Assert
        assert_eq!(result, "First.\n\nSecond.");
    }

    #[test]
    fn speakable_text_returns_empty_for_code_only() {
        // Arrange
        let markdown = "```\nonly code\n```";

        // Act & Assert
        assert_eq!(speakable_text(markdown), "");
        assert_eq!(speakable_text(""), "");
    }

    #[test]
    fn split_for_tts_returns_no_chunks_for_empty_text() {
        // Arrange / Act & Assert
        assert!(split_for_tts("", 20).is_empty());
        assert!(split_for_tts("   \n\n ", 20).is_empty());
        assert!(split_for_tts("text", 0).is_empty());
    }

    #[test]
    fn split_for_tts_packs_short_sentences_within_limit() {
        // Arrange
        let text = "短い文です。次の文です！最後の文？";

        // Act
        let chunks = split_for_tts(text, 20);

        // Assert
        assert_eq!(chunks, vec!["短い文です。次の文です！最後の文？"]);
    }

    #[test]
    fn split_for_tts_does_not_break_decimal_or_domain() {
        // Arrange
        let text = "Pi is 3.14 and example.com is a domain. Done here.";

        // Act
        let one = split_for_tts(text, 200);
        let many = assert_chunks_preserve(text, 20);

        // Assert
        assert_eq!(one, vec![text]);
        assert!(many.iter().any(|c| c.contains("3.14")), "{many:?}");
        assert!(many.iter().any(|c| c.contains("example.com")), "{many:?}");
    }

    #[test]
    fn split_for_tts_keeps_closing_characters_with_their_sentence() {
        // Arrange
        let text = "彼は「行く。」と言った。次に行く。";

        // Act
        let chunks = assert_chunks_preserve(text, 10);

        // Assert
        assert!(
            chunks.iter().all(|c| !c.starts_with('」')),
            "closer starts a chunk: {chunks:?}"
        );
        assert!(chunks.iter().any(|c| c.contains('」')), "{chunks:?}");
    }

    #[test]
    fn split_for_tts_hard_splits_long_text_without_losing_characters() {
        // Arrange
        let text = "あ".repeat(500);

        // Act
        let chunks = assert_chunks_preserve(&text, 60);

        // Assert
        assert!(chunks.len() > 1);
    }

    #[test]
    fn split_for_tts_falls_back_to_clause_delimiters_for_long_sentences() {
        // Arrange
        let text = "これは長い文で、途中に読点があり、さらに続きがあり、最後まで続きます。短い文。";

        // Act
        let chunks = assert_chunks_preserve(text, 15);

        // Assert
        assert!(chunks.len() > 2, "{chunks:?}");
    }

    #[test]
    fn split_for_tts_never_merges_paragraphs() {
        // Arrange
        let text = "First paragraph here.\n\nSecond paragraph here.";

        // Act
        let chunks = split_for_tts(text, 200);

        // Assert
        assert_eq!(
            chunks,
            vec!["First paragraph here.", "Second paragraph here."]
        );
    }

    #[test]
    fn split_for_tts_separates_words_across_wrapped_lines_when_packing() {
        // Arrange
        let text = "hello\nworld is fine. okay now";

        // Act
        let chunks = assert_chunks_preserve(text, 30);

        // Assert
        assert_eq!(chunks, vec!["hello world is fine. okay now"]);
    }

    #[test]
    fn split_for_tts_handles_ascii_sentence_after_quote() {
        // Arrange
        let text = "\"Hello there.\" She replied at once. Then silence.";

        // Act
        let chunks = assert_chunks_preserve(text, 20);

        // Assert
        assert!(chunks[0].ends_with("\""), "{chunks:?}");
    }

    #[test]
    fn split_for_tts_preserves_mixed_long_text() {
        // Arrange
        let text = "これはテストです。example.com と 3.14 を含む、少し長い文です！英語の文章も入っています。まだ続きますか？\n改行で続く文です。";

        // Act & Assert
        assert_chunks_preserve(text, 25);
    }

    #[test]
    fn split_for_tts_respects_limit_for_single_long_word() {
        // Arrange
        let text = "a".repeat(100);

        // Act
        let chunks = assert_chunks_preserve(&text, 10);

        // Assert
        assert_eq!(chunks.len(), 10);
        assert!(chunks.iter().all(|c| c == "aaaaaaaaaa"));
    }
}
