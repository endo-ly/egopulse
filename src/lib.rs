//! EgoPulse クレート。
//!
//! 永続セッションを共有する AI エージェントランタイムとして、TUI / Web / Discord / Telegram
//! の各チャネルと設定・ストレージ・エージェント実行基盤をまとめて提供する。

pub mod agent_loop;
pub(crate) mod assets;
pub(crate) mod attachment;
pub(crate) mod builtin_skills;
pub mod channels;
pub mod config;
pub(crate) mod conversation;
pub mod error;
pub(crate) mod llm;
pub(crate) mod memory;
pub mod observability;
pub(crate) mod ports;
pub(crate) mod pulse;
pub(crate) mod recall;
pub mod runtime;
pub mod setup;
pub(crate) mod skills;
pub(crate) mod slash_commands;
pub mod sleep;
pub mod storage;
pub(crate) mod tools;
pub(crate) mod util;
pub(crate) mod webhooks;

#[cfg(test)]
mod test_env;

#[cfg(test)]
pub mod test_util;
