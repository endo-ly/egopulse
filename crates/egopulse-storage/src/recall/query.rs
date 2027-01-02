use chrono::{DateTime, Days, LocalResult, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

use crate::storage::SearchTokens;

use super::{RecallError, RecallSort};

const MAX_QUERY_CHARS: usize = 512;
const MAX_QUERY_TOKENS: usize = 16;
/// The FTS index uses the trigram tokenizer, which cannot match shorter tokens.
const TRIGRAM_MIN_CHARS: usize = 3;
/// Number of search hits returned when the request sets no limit.
pub const DEFAULT_LIMIT: usize = 10;
/// Largest accepted number of search hits.
pub const MAX_LIMIT: usize = 30;
/// Weakest ripple strength of an episode event.
pub const MIN_RIPPLE: i64 = 1;
/// Strongest ripple strength of an episode event.
pub const MAX_RIPPLE: i64 = 5;
const GAP_SCAN_LIMIT_MINUTES: i64 = 7 * 24 * 60;

type ResolvedRange = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

/// Search parameters after token splitting, range resolution and defaults.
pub(super) struct ValidatedSearch {
    pub tokens: SearchTokens,
    /// Inclusive lower bound.
    pub from: Option<DateTime<Utc>>,
    /// Exclusive upper bound.
    pub to: Option<DateTime<Utc>>,
    pub sort: RecallSort,
    pub limit: usize,
}

pub(super) fn validate(
    query: Option<&str>,
    timezone: &str,
    from: Option<&str>,
    to: Option<&str>,
    min_ripple: Option<i64>,
    sort: Option<RecallSort>,
    limit: Option<usize>,
) -> Result<ValidatedSearch, RecallError> {
    let tokens = parse_tokens(query)?;
    if let Some(min_ripple) = min_ripple
        && !(MIN_RIPPLE..=MAX_RIPPLE).contains(&min_ripple)
    {
        return Err(RecallError::InvalidInput(format!(
            "min_ripple must be between {MIN_RIPPLE} and {MAX_RIPPLE}"
        )));
    }
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(RecallError::InvalidInput(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    let (from, to) = resolve_range(from, to, timezone)?;
    let sort = sort.unwrap_or(if tokens.is_empty() {
        RecallSort::Recent
    } else {
        RecallSort::Relevance
    });
    Ok(ValidatedSearch {
        tokens,
        from,
        to,
        sort,
        limit,
    })
}

fn parse_tokens(query: Option<&str>) -> Result<SearchTokens, RecallError> {
    let Some(query) = query else {
        return Ok(SearchTokens::default());
    };
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(RecallError::InvalidInput(format!(
            "query must be at most {MAX_QUERY_CHARS} characters"
        )));
    }
    let raw_tokens: Vec<&str> = query.split_whitespace().collect();
    if raw_tokens.len() > MAX_QUERY_TOKENS {
        return Err(RecallError::InvalidInput(format!(
            "query must contain at most {MAX_QUERY_TOKENS} tokens"
        )));
    }
    Ok(split_by_search_strategy(raw_tokens))
}

/// Assigns each token to trigram FTS, or to LIKE when it is too short for it.
fn split_by_search_strategy(raw_tokens: Vec<&str>) -> SearchTokens {
    let (fts, like) = raw_tokens
        .into_iter()
        .map(str::to_string)
        .partition(|token| token.chars().count() >= TRIGRAM_MIN_CHARS);
    SearchTokens { fts, like }
}

enum Endpoint {
    Date(NaiveDate),
    Instant(DateTime<Utc>),
}

fn parse_endpoint(value: &str, field: &str) -> Result<Endpoint, RecallError> {
    if value.len() == 10
        && let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d")
    {
        return Ok(Endpoint::Date(date));
    }
    if let Ok(instant) = DateTime::parse_from_rfc3339(value) {
        return Ok(Endpoint::Instant(instant.with_timezone(&Utc)));
    }
    Err(RecallError::InvalidInput(format!(
        "{field} must be YYYY-MM-DD or an RFC3339 timestamp"
    )))
}

fn resolve_range(
    from: Option<&str>,
    to: Option<&str>,
    timezone: &str,
) -> Result<ResolvedRange, RecallError> {
    let tz: Tz = timezone.parse().unwrap_or(Tz::UTC);
    let from = from
        .map(|value| resolve_endpoint(value, "from", false, tz))
        .transpose()?;
    let to = to
        .map(|value| resolve_endpoint(value, "to", true, tz))
        .transpose()?;
    if let (Some(from), Some(to)) = (from, to)
        && from >= to
    {
        return Err(RecallError::InvalidInput(
            "from must be earlier than to".to_string(),
        ));
    }
    Ok((from, to))
}

fn resolve_endpoint(
    value: &str,
    field: &str,
    exclusive_end: bool,
    tz: Tz,
) -> Result<DateTime<Utc>, RecallError> {
    match parse_endpoint(value, field)? {
        Endpoint::Instant(instant) => Ok(instant),
        Endpoint::Date(date) => {
            let date = if exclusive_end {
                date.checked_add_days(Days::new(1)).ok_or_else(|| {
                    RecallError::InvalidInput(format!("{field} date is out of range"))
                })?
            } else {
                date
            };
            local_day_start(date, tz)
        }
    }
}

fn local_day_start(date: NaiveDate, tz: Tz) -> Result<DateTime<Utc>, RecallError> {
    let mut candidate = date.and_time(NaiveTime::MIN);
    for _ in 0..=GAP_SCAN_LIMIT_MINUTES {
        match tz.from_local_datetime(&candidate) {
            LocalResult::Single(dt) => return Ok(dt.with_timezone(&Utc)),
            LocalResult::Ambiguous(earliest, _) => return Ok(earliest.with_timezone(&Utc)),
            LocalResult::None => candidate += chrono::Duration::minutes(1),
        }
    }
    Err(RecallError::InvalidInput(format!(
        "{date} has no valid local start time in {tz}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_splits_tokens_by_character_count_and_defaults_sort() {
        // Arrange
        let timezone = "UTC";

        // Act
        let with_query = validate(
            Some("天気予報 晴 a"),
            timezone,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("query");
        let without_query =
            validate(Some("   "), timezone, None, None, None, None, None).expect("blank");

        // Assert
        assert_eq!(with_query.tokens.fts, vec!["天気予報".to_string()]);
        assert_eq!(
            with_query.tokens.like,
            vec!["晴".to_string(), "a".to_string()]
        );
        assert_eq!(with_query.sort, RecallSort::Relevance);
        assert!(without_query.tokens.fts.is_empty());
        assert!(without_query.tokens.like.is_empty());
        assert_eq!(without_query.sort, RecallSort::Recent);
        assert_eq!(with_query.limit, DEFAULT_LIMIT);
    }

    #[test]
    fn validate_rejects_oversized_queries_and_bad_limits_or_ranges() {
        // Arrange
        let too_long = "あ".repeat(MAX_QUERY_CHARS + 1);
        let too_many = vec!["term"; MAX_QUERY_TOKENS + 1].join(" ");

        // Act
        let long_error = validate(Some(&too_long), "UTC", None, None, None, None, None);
        let many_error = validate(Some(&too_many), "UTC", None, None, None, None, None);
        let limit_error = validate(None, "UTC", None, None, None, None, Some(0));
        let ripple_error = validate(None, "UTC", None, None, Some(6), None, None);
        let range_error = validate(
            None,
            "UTC",
            Some("2026-01-02T00:00:00Z"),
            Some("2026-01-02T00:00:00Z"),
            None,
            None,
            None,
        );

        // Assert
        assert!(matches!(long_error, Err(RecallError::InvalidInput(_))));
        assert!(matches!(many_error, Err(RecallError::InvalidInput(_))));
        assert!(matches!(limit_error, Err(RecallError::InvalidInput(_))));
        assert!(matches!(ripple_error, Err(RecallError::InvalidInput(_))));
        assert!(matches!(range_error, Err(RecallError::InvalidInput(_))));
    }

    #[test]
    fn resolve_range_uses_runtime_timezone_and_rfc3339_offsets_for_dst_days() {
        // Arrange: Los Angeles springs forward on 2026-03-08 (08:00Z is local
        // midnight) and falls back on 2026-11-01.
        let la = "America/Los_Angeles";
        let utc = "UTC";
        let invalid_zone = "Invalid/Zone";

        // Act
        let spring =
            resolve_range(Some("2026-03-08"), Some("2026-03-08"), la).expect("spring range");
        let fall = resolve_range(Some("2026-11-01"), Some("2026-11-01"), la).expect("fall range");
        let rfc = resolve_range(
            Some("2026-01-01T09:00:00+09:00"),
            Some("2026-01-02T00:00:00Z"),
            utc,
        )
        .expect("rfc range");
        let invalid_tz =
            resolve_range(Some("2026-01-01"), Some("2026-01-02"), invalid_zone).expect("tz");

        // Assert
        assert_eq!(
            spring.0.expect("from").to_rfc3339(),
            "2026-03-08T08:00:00+00:00"
        );
        assert_eq!(
            spring.1.expect("to").to_rfc3339(),
            "2026-03-09T07:00:00+00:00"
        );
        assert_eq!(
            fall.0.expect("from").to_rfc3339(),
            "2026-11-01T07:00:00+00:00"
        );
        assert_eq!(
            fall.1.expect("to").to_rfc3339(),
            "2026-11-02T08:00:00+00:00"
        );
        assert_eq!(
            rfc.0.expect("from").to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
        assert_eq!(
            invalid_tz.0.expect("from").to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
        assert_eq!(
            invalid_tz.1.expect("to").to_rfc3339(),
            "2026-01-03T00:00:00+00:00"
        );
    }

    #[test]
    fn resolve_range_uses_earliest_instant_for_midnight_fold() {
        // Arrange: America/Havana falls back at midnight on 2026-11-01, so local
        // midnight occurs twice and the range must start at the earlier instant.

        // Act
        let range = resolve_range(Some("2026-11-01"), Some("2026-11-01"), "America/Havana")
            .expect("fold range");

        // Assert
        assert_eq!(
            range.0.expect("from").to_rfc3339(),
            "2026-11-01T04:00:00+00:00"
        );
        assert_eq!(
            range.1.expect("to").to_rfc3339(),
            "2026-11-02T05:00:00+00:00"
        );
    }

    #[test]
    fn local_day_start_handles_whole_day_and_midnight_gaps() {
        // Arrange
        let apia: Tz = "Pacific/Apia".parse().expect("apia");
        let sao_paulo: Tz = "America/Sao_Paulo".parse().expect("sao paulo");

        // Act
        let skipped_day =
            local_day_start(NaiveDate::from_ymd_opt(2011, 12, 30).expect("date"), apia)
                .expect("apia start");
        let midnight_gap = local_day_start(
            NaiveDate::from_ymd_opt(2018, 11, 4).expect("date"),
            sao_paulo,
        )
        .expect("sao paulo start");

        // Assert
        let expected_apia = apia
            .with_ymd_and_hms(2011, 12, 31, 0, 0, 0)
            .single()
            .expect("apia next day")
            .with_timezone(&Utc);
        assert_eq!(skipped_day, expected_apia);
        let expected_sao_paulo = sao_paulo
            .with_ymd_and_hms(2018, 11, 4, 1, 0, 0)
            .single()
            .expect("sao paulo first hour")
            .with_timezone(&Utc);
        assert_eq!(midnight_gap, expected_sao_paulo);
    }
}
