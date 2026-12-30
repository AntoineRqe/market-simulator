//! The HTTP and WebSocket surface: the server, the browser socket loop,
//! the login/trades handlers and the login gateway.
pub mod gateway;
pub mod login;
pub mod server;
pub mod ws;
