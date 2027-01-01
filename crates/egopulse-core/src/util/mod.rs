//! 機能ドメインに依存しない純粋ユーティリティ。

pub mod fs;
pub mod http;
pub mod text;

pub(crate) use fs::{ATOMIC_TEMP_PREFIX, write_atomic_private};

use chrono::{DateTime, Duration, LocalResult, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

/// Resolves `date @ time` in `tz` to a UTC instant strictly after `local_now`.
///
/// Handles DST gaps by delegating to `resolve_gap`, and DST folds by picking
/// the earliest disambiguation that is still in the future. Shared between the
/// sleep and backup schedulers so both observe identical DST semantics.
pub fn try_date(
    tz: Tz,
    date: chrono::NaiveDate,
    time: NaiveTime,
    local_now: &DateTime<Tz>,
) -> Option<DateTime<Utc>> {
    let naive = date.and_time(time);
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => {
            if dt > *local_now {
                Some(dt.with_timezone(&Utc))
            } else {
                None
            }
        }
        LocalResult::Ambiguous(earliest, latest) => {
            if earliest > *local_now {
                Some(earliest.with_timezone(&Utc))
            } else if latest > *local_now {
                Some(latest.with_timezone(&Utc))
            } else {
                None
            }
        }
        LocalResult::None => resolve_gap(tz, naive, local_now),
    }
}

/// Advances minute-by-minute from `start` until the local datetime maps to a
/// single UTC instant strictly after `local_now`. Used to recover from DST gaps.
fn resolve_gap(
    tz: Tz,
    start: chrono::NaiveDateTime,
    local_now: &DateTime<Tz>,
) -> Option<DateTime<Utc>> {
    let mut candidate = start;
    for _ in 0..120 {
        candidate += Duration::minutes(1);
        if let LocalResult::Single(dt) = tz.from_local_datetime(&candidate) {
            if dt > *local_now {
                return Some(dt.with_timezone(&Utc));
            }
            return None;
        }
    }
    None
}
