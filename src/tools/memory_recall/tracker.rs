use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

const RECALL_CACHE_CAPACITY: usize = 256;

struct RecallTurnRecord {
    turn_id: String,
    event_ids: HashSet<String>,
}

#[derive(Default)]
pub(super) struct RecallCache {
    turns: Mutex<VecDeque<RecallTurnRecord>>,
}

impl RecallCache {
    pub(super) fn claim(&self, turn_id: &str, event_ids: &[String]) -> Vec<String> {
        if event_ids.is_empty() {
            return Vec::new();
        }
        let mut turns = self.lock();
        let mut record = match turns.iter().position(|r| r.turn_id == turn_id) {
            Some(index) => turns.remove(index).expect("position is in bounds"),
            None => RecallTurnRecord {
                turn_id: turn_id.to_string(),
                event_ids: HashSet::new(),
            },
        };
        let mut claimed = Vec::new();
        for event_id in event_ids {
            if record.event_ids.insert(event_id.clone()) {
                claimed.push(event_id.clone());
            }
        }
        turns.push_back(record);
        while turns.len() > RECALL_CACHE_CAPACITY {
            turns.pop_front();
        }
        claimed
    }

    pub(super) fn release(&self, turn_id: &str, event_ids: &[String]) {
        if event_ids.is_empty() {
            return;
        }
        let mut turns = self.lock();
        let Some(index) = turns.iter().position(|r| r.turn_id == turn_id) else {
            return;
        };
        let becomes_empty = {
            let record = &mut turns[index];
            for event_id in event_ids {
                record.event_ids.remove(event_id);
            }
            record.event_ids.is_empty()
        };
        if becomes_empty {
            turns.remove(index);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<RecallTurnRecord>> {
        self.turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_cache_keeps_only_the_latest_256_turns() {
        // Arrange
        let cache = RecallCache::default();
        let ids = vec!["evt".to_string()];

        // Act
        for index in 0..256 {
            assert_eq!(cache.claim(&format!("turn-{index}"), &ids).len(), 1);
        }
        assert_eq!(cache.claim("turn-256", &ids).len(), 1);

        // Assert
        assert!(cache.claim("turn-256", &ids).is_empty());
        assert!(cache.claim("turn-1", &ids).is_empty());
        assert_eq!(cache.claim("turn-0", &ids), ids);
    }
}
