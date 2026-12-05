// Modified in mcpmount, a project based on openai/mcpfs.
mod protocol;

#[cfg(any(target_os = "macos", test))]
pub mod lookup;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::invoke_cli;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{APPEND, Ioctls, NEXT, Prepared, RUN, Run, errno, invoke_cli, listxattr};

pub mod windows;

pub use protocol::{
    ByteBudget, FRAME, ProtocolError, RUN_FAILED, RUN_SUCCEEDED, RUN_TEXT, write_result,
};
