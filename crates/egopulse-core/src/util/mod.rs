//! 機能ドメインに依存しない純粋ユーティリティ。

pub mod fs;
pub mod http;
pub mod text;

pub(crate) use fs::{ATOMIC_TEMP_PREFIX, write_atomic_private};

use chrono::{DateTime, Duration, LocalResult, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

/// Maximum forward shift used when a local time falls inside a DST gap.
const MAX_GAP_SHIFT_MINUTES: i64 = 48 * 60;

/// Resolves a local datetime in `tz` to a concrete instant.
///
/// Ambiguous local times (DST folds) resolve to the earlier instant. A local
/// time that does not exist because of a DST gap advances minute by minute,
/// up to 48 hours, to the first valid local time. Returns `None` when no valid
/// local time exists within that bound.
pub fn resolve_local_or_next_valid(tz: Tz, naive: NaiveDateTime) -> Option<DateTime<Tz>> {
    if let Some(dt) = tz.from_local_datetime(&naive).earliest() {
        return Some(dt);
    }
    let mut candidate = naive;
    for _ in 0..MAX_GAP_SHIFT_MINUTES {
        candidate += Duration::minutes(1);
        if let Some(dt) = tz.from_local_datetime(&candidate).earliest() {
            return Some(dt);
        }
    }
    None
}

/// Resolves `date @ time` in `tz` to a UTC instant strictly after `local_now`.
///
/// DST gaps are resolved through [`resolve_local_or_next_valid`], and DST folds
/// pick the earliest disambiguation that is still in the future. Shared between
/// the sleep and backup schedulers so both observe identical DST semantics.
pub fn try_date(
    tz: Tz,
    date: chrono::NaiveDate,
    time: NaiveTime,
    local_now: &DateTime<Tz>,
) -> Option<DateTime<Utc>> {
    let naive = date.and_time(time);
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => (dt > *local_now).then(|| dt.with_timezone(&Utc)),
        LocalResult::Ambiguous(earliest, latest) => {
            if earliest > *local_now {
                Some(earliest.with_timezone(&Utc))
            } else if latest > *local_now {
                Some(latest.with_timezone(&Utc))
            } else {
                None
            }
        }
        LocalResult::None => resolve_local_or_next_valid(tz, naive)
            .filter(|dt| *dt > *local_now)
            .map(|dt| dt.with_timezone(&Utc)),
    }
}
