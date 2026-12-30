pub mod auth;
pub mod clients;
pub mod dto;
pub mod http;
pub mod market_view;
pub mod metrics;
pub mod session;
pub mod state;
pub mod trading;

/// Shim: `src/` names `backend::order_book::OrderBookState`.
pub mod order_book {
    pub use crate::market_view::order_book::*;
}

/// Shim: `src/` names `backend::server::Metrics`.
pub mod server {
    pub use crate::http::server::*;
}

// Re-export the main entry points for convenience
pub use auth::MarketInfo;
pub use clients::player::{AuthenticationResult, PlayerClient};
pub use http::gateway::run_login_gateway;
pub use http::server::run_web_server;
pub use state::EventBus;
