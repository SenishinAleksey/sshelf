//! The file manager: local and server filesystems behind one `Fs` trait.

pub mod copy;
pub mod fs;
pub mod local;
pub mod manager;
pub mod pane;
pub mod path;
pub mod queue;
pub mod queue_login;
pub mod queue_view;
pub mod queue_window;
pub mod reading;
#[cfg(test)]
pub mod testing;
pub mod view;
pub mod worker;
