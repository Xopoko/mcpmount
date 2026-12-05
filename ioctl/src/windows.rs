use std::future::Future;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use mcpfs_vfs::{FsError, ToolOutput, Vfs};
use serde_json::{Map, Value, json};
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, oneshot};

use crate::protocol::{BufferedInput, Call, PAYLOAD, frame, status_code};
use crate::{ByteBudget, FRAME, ProtocolError};

const fn control_code(function: u32) -> u32 {
    (0x8D4D << 16) | (1 << 14) | (function << 2)
}

pub const DESCRIBE: u32 = control_code(0x870);
pub const APPEND: u32 = control_code(0x871);
pub const RUN: u32 = control_code(0x872);
pub const WAIT: u32 = control_code(0x873);
pub const NEXT: u32 = control_code(0x874);

/// Maximum time a control callback may wait for a running MCP request.
pub const MAX_WAIT_MS: u32 = 250;

// Shared by every invalid call, including when all buffered bytes are reserved.
const INVALID_ARGUMENTS: &[u8] = br#"{"error":{"message":"expected a JSON object"}}"#;

/// Transport errors for the adapter to translate into filesystem status codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlError {
    Unsupported,
    InvalidBuffer,
    Closed,
    Protocol(ProtocolError),
}

impl From<ProtocolError> for ControlError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

struct State {
    call: Call,
    result: Option<Result<i32, ProtocolError>>,
    invalid_input: bool,
    cancel: Option<oneshot::Sender<()>>,
    closed: bool,
}

struct Exchange {
    state: Mutex<State>,
    complete: Condvar,
}

impl Exchange {
    fn new() -> Self {
        Self {
            state: Mutex::new(State {
                call: Call::Input(BufferedInput::default()),
                result: None,
                invalid_input: false,
                cancel: None,
                closed: false,
            }),
            complete: Condvar::new(),
        }
    }

    fn finish(&self, state: &mut State, result: Option<ToolOutput>, budget: &ByteBudget) {
        state.result = Some(if let Some(result) = result {
            state
                .call
                .finish(result.bytes, budget)
                .map(|()| status_code(result.status))
        } else {
            state.call = Call::Done;
            state.invalid_input = true;
            Ok(crate::RUN_FAILED)
        });
        state.cancel = None;
        self.complete.notify_all();
    }

    fn start<F: Future<Output = Result<ToolOutput, FsError>> + Send + 'static>(
        self: &Arc<Self>,
        runtime: &Handle,
        budget: &ByteBudget,
        parse_slots: Arc<Semaphore>,
        invoke: impl FnOnce(Map<String, Value>, oneshot::Receiver<()>) -> F + Send + 'static,
    ) -> Result<i32, ControlError> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err(ControlError::Closed);
        }
        let input = state.call.begin()?;
        let exchange = Arc::downgrade(self);
        let budget = budget.clone();
        let (cancel, mut cancelled) = oneshot::channel();
        state.cancel = Some(cancel);
        drop(state);
        runtime.spawn(async move {
            let parse = async {
                let slot = parse_slots
                    .acquire_owned()
                    .await
                    .expect("parse slots stay open");
                tokio::task::spawn_blocking(move || {
                    let _slot = slot;
                    serde_json::from_slice(input.as_slice())
                })
                .await
            };
            let parsed = tokio::select! {
                biased;
                _ = &mut cancelled => return,
                parsed = parse => parsed,
            };
            let result = match parsed {
                Ok(Ok(arguments)) => Some(
                    invoke(arguments, cancelled)
                        .await
                        .unwrap_or_else(|error| failure(format!("filesystem error: {error:?}"))),
                ),
                Ok(Err(_)) => None,
                Err(error) => Some(failure(format!("parsing tool arguments: {error}"))),
            };
            if let Some(exchange) = exchange.upgrade() {
                let mut state = exchange.state.lock().unwrap();
                if !state.closed {
                    exchange.finish(&mut state, result, &budget);
                }
            }
        });
        Ok(0)
    }

    fn wait(&self, requested: u32, slots: &Semaphore) -> Result<i32, ControlError> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err(ControlError::Closed);
        }
        if matches!(state.call, Call::Input(_)) {
            return Err(ProtocolError::NotReady.into());
        }
        if state.result.is_none()
            && matches!(state.call, Call::Running)
            && requested != 0
            && let Ok(_slot) = slots.try_acquire()
        {
            let timeout = Duration::from_millis(u64::from(requested.min(MAX_WAIT_MS)));
            (state, _) = self
                .complete
                .wait_timeout_while(state, timeout, |state| {
                    state.result.is_none() && !state.closed
                })
                .unwrap();
        }
        if state.closed {
            return Err(ControlError::Closed);
        }
        Ok(state.result.unwrap_or(Ok(0))?)
    }

    fn next(&self, output: &mut [u8]) -> Result<usize, ControlError> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err(ControlError::Closed);
        }
        if let Some(Err(error)) = state.result {
            return Err(error.into());
        }
        if std::mem::take(&mut state.invalid_input) {
            output.copy_from_slice(&frame(INVALID_ARGUMENTS));
        } else {
            output.copy_from_slice(&state.call.next()?);
        }
        Ok(FRAME)
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        if let Some(cancel) = state.cancel.take() {
            let _ = cancel.send(());
        }
        state.call = Call::Done;
        self.complete.notify_all();
    }
}

fn failure(message: String) -> ToolOutput {
    ToolOutput {
        bytes: serde_json::to_vec(&json!({"error": {"message": message}})).unwrap(),
        status: mcpfs_vfs::ToolStatus::Error,
    }
}

/// One tool or search open's Windows control state. Share the supplied budgets across opens
/// on a mount. Keep this value with the adapter's file context; close it before releasing
/// the VFS file handle. Ordinary reads use the VFS APIs directly.
pub struct OpenControl {
    vfs: Arc<Vfs>,
    ino: u64,
    fh: u64,
    runtime: Handle,
    descriptor: Arc<[u8]>,
    tool: bool,
    budget: ByteBudget,
    wait_slots: Arc<Semaphore>,
    parse_slots: Arc<Semaphore>,
    exchange: Arc<Exchange>,
}

impl OpenControl {
    /// Bind an already-open tool or search inode to its immutable descriptor and fresh state.
    ///
    /// The runtime must keep running while the filesystem serves opens. Share the byte budget
    /// and both semaphores among all controls on a mount.
    pub fn new(
        vfs: Arc<Vfs>,
        ino: u64,
        fh: u64,
        runtime: Handle,
        budget: ByteBudget,
        wait_slots: Arc<Semaphore>,
        parse_slots: Arc<Semaphore>,
    ) -> Result<Self, FsError> {
        let descriptor = vfs.open_descriptor(ino, fh)?;
        let tool = vfs.inode_kind(ino)? == mcpfs_vfs::InodeKind::Tool;
        Ok(Self {
            vfs,
            ino,
            fh,
            runtime,
            descriptor,
            tool,
            budget,
            wait_slots,
            parse_slots,
            exchange: Arc::new(Exchange::new()),
        })
    }

    /// Handle a synchronous WinFsp Control request and return the bytes written.
    /// RUN dispatches on the supplied runtime. Only WAIT may wait for an MCP response.
    /// Use the returned length as the callback's bytes transferred. Translate errors to NTSTATUS.
    pub fn control(
        &self,
        code: u32,
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, ControlError> {
        match code {
            DESCRIBE if input.len() == 4 && output.len() == FRAME => {
                let state = self.exchange.state.lock().unwrap();
                if state.closed {
                    return Err(ControlError::Closed);
                }
                let offset = u32::from_le_bytes(input.try_into().unwrap()) as usize;
                let start = offset.min(self.descriptor.len());
                let end = start.saturating_add(PAYLOAD).min(self.descriptor.len());
                output.copy_from_slice(&frame(&self.descriptor[start..end]));
                Ok(FRAME)
            }
            APPEND | RUN | WAIT | NEXT if !self.tool => Err(ControlError::Unsupported),
            APPEND if input.len() == FRAME && output.is_empty() => {
                let mut state = self.exchange.state.lock().unwrap();
                if state.closed {
                    return Err(ControlError::Closed);
                }
                state.call.append(input, &self.budget)?;
                Ok(0)
            }
            RUN if input.is_empty() && output.len() == 4 => {
                let (vfs, ino, fh) = (self.vfs.clone(), self.ino, self.fh);
                let result = self.exchange.start(
                    &self.runtime,
                    &self.budget,
                    self.parse_slots.clone(),
                    move |arguments, cancelled| async move {
                        vfs.invoke_cancellable(ino, fh, arguments, cancelled).await
                    },
                )?;
                output.copy_from_slice(&result.to_le_bytes());
                Ok(4)
            }
            WAIT if input.len() == 4 && output.len() == 4 => {
                let requested = u32::from_le_bytes(input.try_into().unwrap());
                let result = self.exchange.wait(requested, &self.wait_slots)?;
                output.copy_from_slice(&result.to_le_bytes());
                Ok(4)
            }
            NEXT if input.is_empty() && output.len() == FRAME => self.exchange.next(output),
            DESCRIBE | APPEND | RUN | WAIT | NEXT => Err(ControlError::InvalidBuffer),
            _ => Err(ControlError::Unsupported),
        }
    }

    /// Abort a running call, wake pending waits and release buffered data.
    /// Dropping the control state performs the same cleanup.
    pub fn close(&self) {
        self.exchange.close();
    }
}

impl Drop for OpenControl {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(windows)]
mod client;
#[cfg(windows)]
pub use client::Client;

#[cfg(test)]
mod tests;
