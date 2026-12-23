//! A client for the SFTP protocol spoken by `ssh -s host sftp`.

// What only the queue needs is not wired into the app yet.
#![allow(dead_code)]

pub mod client;
mod proto;
pub mod session;
