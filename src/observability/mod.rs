//! ロギング・メトリクス・ランタイム状態などの可観測性基盤。

mod logging;
pub(crate) mod metrics;
pub(crate) mod status;

pub use logging::init_logging;
