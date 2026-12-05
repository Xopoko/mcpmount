#![cfg(target_os = "macos")]

mod macos;

pub use macos::{report_at_exit, run};
