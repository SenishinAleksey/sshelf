//! A client for the SFTP protocol spoken by `ssh -s host sftp`.

// Nothing is wired into the app yet.
#![allow(dead_code)]

pub mod client;
mod proto;
pub mod session;
