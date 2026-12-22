//! Account login, ordered updates, and actions sharing one grammers sender pool.
//!
//! Open an account with [`Account::connect`]. Check [`Account::is_authorized`] before
//! requesting login. Once authorized, [`Account::start`] returns a cloneable action
//! handle and a single movable receiver. An event handler can await Telegram calls
//! while another task continues reading updates.
//!
//! [`EventReceiver::next`] preserves each ordered TL Update and its batch of Users
//! and Chats. Grammers expands Telegram's short update containers before delivery.
//! Raw RPCs and events use standard padded base64 at [`TL_LAYER`].
//!
//! Existing grammers SQLite files resume directly. [`import_legacy_sessions`]
//! imports production Pyrogram/Kurigram v1–7 and Telethon v1–8 SQLite sessions,
//! including peer access hashes and update cursors. A configured legacy SDK session
//! string stays in memory. Import supports production home datacenters 1 through 5.

mod account;
mod actions;
mod console;
mod error;
mod events;
mod legacy_session;
mod rich_messages;
mod session;
#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod tests;

pub use account::{Account, AccountConfig, AccountSession, LoginState};
pub use actions::AccountHandle;
pub use console::prompt_login_input;
pub use error::TransportError;
pub use events::EventReceiver;
pub use grammers_client::sender::RpcError;
pub use legacy_session::import_legacy_sessions;

pub const TL_LAYER: i32 = grammers_client::tl::LAYER;
pub type Result<T> = std::result::Result<T, TransportError>;
