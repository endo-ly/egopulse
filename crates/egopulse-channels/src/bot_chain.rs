//! Bot-to-bot 連鎖ガード。
//!
//! Bot 同士が応答し合って止まらなくなることを防ぐため、会話単位で連鎖の深さを制限する。

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Bot-to-bot 連鎖の最大深さ（会話単位）。
const BOT_CHAIN_MAX_DEPTH: u32 = 5;

/// Bot-to-bot 連鎖状態の TTL（秒）。
const BOT_CHAIN_TTL_SECS: u64 = 300;

/// 連鎖の現在の深さと最終更新時刻。
struct ChainEntry {
    depth: u32,
    last_updated: Instant,
}

/// Bot-to-bot 連鎖の深さを会話単位で追跡し、制限を超えたメッセージを拒否する。
///
/// `K` は会話を識別するプラットフォーム固有の ID。同じチャネルの全 Bot で共有する。
pub struct BotChainState<K> {
    ttl: Duration,
    chains: Mutex<HashMap<K, ChainEntry>>,
}

impl<K: Eq + Hash> Default for BotChainState<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash> BotChainState<K> {
    /// 連鎖のない状態を生成する。
    pub fn new() -> Self {
        Self::with_ttl(Duration::from_secs(BOT_CHAIN_TTL_SECS))
    }

    fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            chains: Mutex::new(HashMap::new()),
        }
    }

    /// 連鎖深さをインクリメントし、制限内なら `true` を返す。
    /// TTL を超過したエントリは併せて削除する。
    pub(crate) fn check_and_increment(&self, key: K) -> bool {
        let mut chains = self.chains.lock().expect("bot chain state lock poisoned");
        let now = Instant::now();
        chains.retain(|_, entry| now.duration_since(entry.last_updated) < self.ttl);

        let entry = chains.entry(key).or_insert(ChainEntry {
            depth: 0,
            last_updated: now,
        });
        if entry.depth >= BOT_CHAIN_MAX_DEPTH {
            return false;
        }
        entry.depth += 1;
        entry.last_updated = now;
        true
    }

    /// 会話の連鎖状態をリセットする（人間のメッセージ受信時に呼ぶ）。
    pub(crate) fn reset(&self, key: K) {
        let mut chains = self.chains.lock().expect("bot chain state lock poisoned");
        chains.remove(&key);
    }

    /// 連鎖を上限まで進め、受理された回数を返す。
    #[cfg(test)]
    pub(crate) fn exhaust(&self, key: K) -> u32
    where
        K: Copy,
    {
        let mut accepted = 0;
        while self.check_and_increment(key) {
            accepted += 1;
        }
        accepted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_only_the_conversation_that_reached_the_depth_limit() {
        // Arrange
        let state = BotChainState::new();
        for _ in 0..BOT_CHAIN_MAX_DEPTH {
            assert!(state.check_and_increment(-100));
        }

        // Act
        let same_conversation = state.check_and_increment(-100);
        let other_conversation = state.check_and_increment(-200);

        // Assert
        assert!(!same_conversation);
        assert!(other_conversation);
    }

    #[test]
    fn reset_starts_a_new_chain() {
        // Arrange
        let state = BotChainState::new();
        state.exhaust(600);

        // Act
        state.reset(600);

        // Assert
        assert!(state.check_and_increment(600));
    }

    #[test]
    fn expired_chain_restarts() {
        // Arrange
        let ttl = Duration::from_millis(50);
        let state = BotChainState::with_ttl(ttl);
        state.exhaust(800);

        // Act
        std::thread::sleep(ttl * 2);

        // Assert
        assert!(state.check_and_increment(800));
    }
}
