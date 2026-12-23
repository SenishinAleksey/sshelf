//! The file manager: local and server filesystems behind one `Fs` trait.
// Nothing here is reachable from `App` yet.
#![allow(dead_code)]

pub mod copy;
pub mod fs;
pub mod local;
pub mod pane;
pub mod path;
pub mod queue;
#[cfg(test)]
pub mod testing;
pub mod worker;
