//! The desktop half of the voice agent.
//!
//! The phone thinks: it proposes tool calls. The computer acts, and it alone decides what
//! needs the user's approval (`policy`). The agent shares the terminal's TLS port, token and
//! "terminal access" switch, but never its shell session: `system::terminal` hands an
//! authenticated connection with `"channel":"agent"` to [`serve`].
//!
//! ```text
//! protocol  the messages, one JSON object per line
//! policy    allow, ask or refuse, as pure code
//! server    ids, approvals, cancelling, progress
//! tools/    what can be done
//! ui_tree/  the elements of the window in front (Linux)
//! ```

mod policy;
mod protocol;
mod server;
#[cfg(test)]
pub mod testing;
pub mod tools;
mod ui_tree;

pub use protocol::Button;
pub use server::serve;
pub use tools::functions::bridge;
pub use tools::ToolBox;
pub use ui_tree::recover;
