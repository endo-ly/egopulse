//! Bounded in-memory table of speech plans awaiting per-chunk synthesis.

use std::time::Duration;

use egopulse_core::conversation::ConversationScope;
use egopulse_core::error::SpeechError;
use tokio::time::Instant;

use crate::lru::LruCache;

/// Maximum number of live speech plans retained at once.
const MAX_PLANS: usize = 256;
/// How long a speech plan stays resolvable after its last use.
const PLAN_TTL: Duration = Duration::from_secs(15 * 60);
/// Maximum total chunk text (in bytes) retained across all plans.
const MAX_PLAN_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// One chunk of a stored plan: its text and the cache key computed for it.
#[derive(Clone, Debug)]
pub(crate) struct PlanChunk {
    pub text: String,
    pub asset_key: String,
    /// Previous chunk's asset key when this chunk continues it.
    pub continuation_key: Option<String>,
}

/// The single chunk a client asked for, with the plan context needed to
/// synthesize it.
#[derive(Clone, Debug)]
pub(crate) struct PlanChunkRequest {
    pub agent_id: String,
    pub scope: ConversationScope,
    pub chunk: PlanChunk,
    /// Chunks before `chunk`, in plan order, for continuation chaining.
    pub prefix: Vec<PlanChunk>,
}

/// A stored speech plan together with the context needed to synthesize it.
#[derive(Clone, Debug)]
pub(crate) struct SpeechPlanRecord {
    agent_id: String,
    scope: ConversationScope,
    chunks: Vec<PlanChunk>,
    last_used_at: Instant,
}

impl SpeechPlanRecord {
    pub(crate) fn new(agent_id: String, scope: ConversationScope, chunks: Vec<PlanChunk>) -> Self {
        Self {
            agent_id,
            scope,
            chunks,
            last_used_at: Instant::now(),
        }
    }

    fn text_bytes(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.text.len()).sum()
    }

    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.last_used_at) >= PLAN_TTL
    }
}

/// Least-recently-used plan store with count, total-text, and TTL bounds.
pub(crate) struct PlanTable {
    plans: LruCache<String, SpeechPlanRecord>,
    total_text_bytes: usize,
}

impl Default for PlanTable {
    fn default() -> Self {
        Self {
            plans: LruCache::new(MAX_PLANS),
            total_text_bytes: 0,
        }
    }
}

impl PlanTable {
    /// Stores `record` under `plan_id`, evicting least recently used plans
    /// until both the count and total-text bounds hold.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::PayloadTooLarge`] when the plan alone exceeds
    /// the total-text bound, since evicting everything else could never make
    /// it fit.
    pub(crate) fn insert(
        &mut self,
        plan_id: String,
        record: SpeechPlanRecord,
    ) -> Result<(), SpeechError> {
        let text_bytes = record.text_bytes();
        if text_bytes > MAX_PLAN_TEXT_BYTES {
            return Err(SpeechError::PayloadTooLarge {
                max_bytes: MAX_PLAN_TEXT_BYTES,
            });
        }
        self.purge_expired();
        while self.plans.len() >= MAX_PLANS
            || self.total_text_bytes + text_bytes > MAX_PLAN_TEXT_BYTES
        {
            let Some((_, evicted)) = self.plans.evict_least_recently_used() else {
                break;
            };
            self.total_text_bytes -= evicted.text_bytes();
        }
        self.plans.insert(plan_id, record);
        self.total_text_bytes += text_bytes;
        Ok(())
    }

    /// Returns the requested chunk of a live plan, extending its TTL and
    /// recency.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::PlanNotFound`] when the plan is unknown or
    /// expired, and [`SpeechError::ChunkOutOfRange`] when `index` is outside
    /// the plan.
    pub(crate) fn get_chunk(
        &mut self,
        plan_id: &str,
        index: usize,
    ) -> Result<PlanChunkRequest, SpeechError> {
        self.purge_expired();
        let record = self
            .plans
            .get_mut(plan_id)
            .ok_or_else(|| SpeechError::PlanNotFound {
                plan_id: plan_id.to_string(),
            })?;
        let chunk = record
            .chunks
            .get(index)
            .ok_or(SpeechError::ChunkOutOfRange { index })?
            .clone();
        record.last_used_at = Instant::now();
        Ok(PlanChunkRequest {
            agent_id: record.agent_id.clone(),
            scope: record.scope,
            prefix: record.chunks[..index].to_vec(),
            chunk,
        })
    }

    /// Drops every plan whose TTL has elapsed since its last use.
    fn purge_expired(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .plans
            .iter()
            .filter(|(_, record)| record.expired(now))
            .map(|(plan_id, _)| plan_id.clone())
            .collect();
        for plan_id in expired {
            if let Some(record) = self.plans.remove(&plan_id) {
                self.total_text_bytes -= record.text_bytes();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(text: &str) -> SpeechPlanRecord {
        SpeechPlanRecord::new(
            "default".to_string(),
            ConversationScope::Normal,
            vec![PlanChunk {
                text: text.to_string(),
                asset_key: "a".repeat(64),
                continuation_key: None,
            }],
        )
    }

    #[test]
    fn insert_rejects_a_plan_larger_than_the_total_bound() {
        // Arrange
        let mut table = PlanTable::default();
        let oversized = "x".repeat(MAX_PLAN_TEXT_BYTES + 1);

        // Act
        let result = table.insert("sp_big".to_string(), record(&oversized));

        // Assert
        assert!(matches!(
            result,
            Err(SpeechError::PayloadTooLarge { max_bytes })
                if max_bytes == MAX_PLAN_TEXT_BYTES
        ));
        assert!(matches!(
            table.get_chunk("sp_big", 0),
            Err(SpeechError::PlanNotFound { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_plans_are_dropped_on_lookup_and_insert() {
        // Arrange
        let mut table = PlanTable::default();
        table
            .insert("sp_old".to_string(), record("old"))
            .expect("insert old");
        tokio::time::advance(PLAN_TTL).await;

        // Act & Assert
        assert!(
            matches!(
                table.get_chunk("sp_old", 0),
                Err(SpeechError::PlanNotFound { .. })
            ),
            "expired plan must not resolve"
        );

        table
            .insert("sp_new".to_string(), record("new"))
            .expect("insert new");
        let request = table.get_chunk("sp_new", 0).expect("live plan resolves");
        assert_eq!(request.chunk.text, "new");
    }

    #[test]
    fn oldest_plans_are_evicted_first_at_the_count_bound() {
        // Arrange
        let mut table = PlanTable::default();
        for index in 0..MAX_PLANS {
            table
                .insert(format!("sp_{index}"), record("x"))
                .expect("insert");
        }

        // Act
        table
            .insert("sp_overflow".to_string(), record("x"))
            .expect("insert overflow");

        // Assert
        assert!(matches!(
            table.get_chunk("sp_0", 0),
            Err(SpeechError::PlanNotFound { .. })
        ));
        assert!(table.get_chunk("sp_1", 0).is_ok());
        assert!(table.get_chunk("sp_overflow", 0).is_ok());
    }

    #[test]
    fn oldest_plans_are_evicted_when_total_text_would_exceed_the_bound() {
        // Arrange: two plans of 3 MiB and 2 MiB whose sum exceeds the 4 MiB bound.
        let mut table = PlanTable::default();
        let three_mib = "x".repeat(3 * 1024 * 1024);
        let two_mib = "y".repeat(2 * 1024 * 1024);
        table
            .insert("sp_three".to_string(), record(&three_mib))
            .expect("insert first");

        // Act
        table
            .insert("sp_two".to_string(), record(&two_mib))
            .expect("insert second");

        // Assert: the older plan was evicted to make room within 4 MiB.
        assert!(matches!(
            table.get_chunk("sp_three", 0),
            Err(SpeechError::PlanNotFound { .. })
        ));
        let request = table.get_chunk("sp_two", 0).expect("newer plan retained");
        assert_eq!(request.chunk.text.len(), 2 * 1024 * 1024);
    }

    #[tokio::test(start_paused = true)]
    async fn get_chunk_extends_the_ttl() {
        // Arrange
        let mut table = PlanTable::default();
        table
            .insert("sp_long".to_string(), record("long"))
            .expect("insert");
        tokio::time::advance(PLAN_TTL - Duration::from_secs(1)).await;

        // Act: read just before the original deadline, then wait past it.
        table.get_chunk("sp_long", 0).expect("live before renewal");
        tokio::time::advance(Duration::from_secs(2)).await;
        let renewed = table.get_chunk("sp_long", 0);

        // Assert
        assert_eq!(
            renewed
                .expect("renewed plan resolves past its creation TTL")
                .chunk
                .text,
            "long"
        );
        tokio::time::advance(PLAN_TTL).await;
        assert!(matches!(
            table.get_chunk("sp_long", 0),
            Err(SpeechError::PlanNotFound { .. })
        ));
    }

    #[test]
    fn get_chunk_refreshes_lru_position() {
        // Arrange
        let mut table = PlanTable::default();
        for index in 0..MAX_PLANS {
            table
                .insert(format!("sp_{index}"), record("x"))
                .expect("insert");
        }
        table.get_chunk("sp_0", 0).expect("touch first plan");

        // Act
        table
            .insert("sp_overflow".to_string(), record("x"))
            .expect("insert overflow");

        // Assert: the touched plan stays while the least recently used one goes.
        assert!(table.get_chunk("sp_0", 0).is_ok());
        assert!(matches!(
            table.get_chunk("sp_1", 0),
            Err(SpeechError::PlanNotFound { .. })
        ));
    }

    #[test]
    fn out_of_range_index_is_reported() {
        // Arrange
        let mut table = PlanTable::default();
        table
            .insert("sp_one".to_string(), record("only"))
            .expect("insert");

        // Act & Assert
        assert!(matches!(
            table.get_chunk("sp_one", 5),
            Err(SpeechError::ChunkOutOfRange { index: 5 })
        ));
    }
}
