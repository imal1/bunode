//! Local control of the single Supervisor owned by Bunode.app.
mod commands;
mod socket;
mod tail;

pub use commands::{Action, Request, failure};
pub use socket::{Server, connect_or_launch, default_directory, open_host, send};
