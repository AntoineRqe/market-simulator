pub mod auth;
pub mod clients;
pub mod dto;
pub mod fix_session;
pub mod gateway;
pub mod login;
pub mod market_view;
pub mod metrics;
/// Shim: `src/` names `backend::order_book::OrderBookState`.
pub mod order_book {
    pub use crate::market_view::order_book::*;
}
pub mod server;
pub mod state;
pub mod trading;
pub mod ws;

// Re-export the main entry points for convenience
pub use auth::MarketInfo;
pub use clients::player::{AuthenticationResult, PlayerClient};
pub use gateway::run_login_gateway;
pub use server::run_web_server;
pub use state::EventBus;
