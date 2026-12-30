pub mod auth;
pub mod clients;
pub mod dto;
pub mod fix_session;
pub mod gateway;
pub mod login;
pub mod metrics;
pub mod order_book;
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
