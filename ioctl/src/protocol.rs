// Modified in mcpmount, a project based on openai/mcpfs.
use std::io::Write;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use mcpfs_vfs::{MAX_TOOL_INPUT, ToolStatus};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// An error in the portable argument and result exchange.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    InvalidFrame,
    BudgetExceeded,
    InputTooLarge,
    AlreadyRun,
    NotReady,
}

pub(crate) fn status_code(status: ToolStatus) -> i32 {
    match status {
        ToolStatus::Json => RUN_SUCCEEDED,
        ToolStatus::Error => RUN_FAILED,
        ToolStatus::Text => RUN_TEXT,
    }
}

pub const FRAME: usize = 4096;
const HEADER: usize = 4;
pub(crate) const PAYLOAD: usize = FRAME - HEADER;
// A zero RUN result comes from a daemon that does not report tool status.
pub const RUN_SUCCEEDED: i32 = 1;
pub const RUN_FAILED: i32 = 2;
// NEXT still returns compact JSON. Decode the string before printing it.
pub const RUN_TEXT: i32 = 3;
// Available even when all buffered bytes are reserved.
pub(crate) const INVALID_ARGUMENTS: &[u8] = br#"{"error":{"message":"expected a JSON object"}}"#;

fn fill_frame(frame: &mut [u8], data: &[u8]) {
    frame[..HEADER].copy_from_slice(&(data.len() as u32).to_le_bytes());
    frame[HEADER..HEADER + data.len()].copy_from_slice(data);
}

pub(crate) fn frame(data: &[u8]) -> [u8; FRAME] {
    let mut frame = [0; FRAME];
    fill_frame(&mut frame, data);
    frame
}

pub(crate) fn payload(frame: &[u8]) -> Result<&[u8], ProtocolError> {
    let header = frame.get(..HEADER).ok_or(ProtocolError::InvalidFrame)?;
    let len = u32::from_le_bytes(header.try_into().unwrap()) as usize;
    if len > PAYLOAD {
        return Err(ProtocolError::InvalidFrame);
    }
    frame[HEADER..]
        .get(..len)
        .ok_or(ProtocolError::InvalidFrame)
}

#[derive(Clone, Debug, Default)]
pub struct ByteBudget(Option<Arc<Semaphore>>);

impl ByteBudget {
    /// Share a byte limit across buffered arguments and results on multiple opens.
    pub fn with_byte_limit(limit: usize) -> Self {
        Self(Some(Arc::new(Semaphore::new(limit))))
    }

    pub(crate) fn reserve(
        &self,
        bytes: usize,
    ) -> Result<Option<OwnedSemaphorePermit>, ProtocolError> {
        self.0
            .as_ref()
            .map(|budget| {
                budget
                    .clone()
                    .try_acquire_many_owned(
                        bytes
                            .try_into()
                            .map_err(|_| ProtocolError::BudgetExceeded)?,
                    )
                    .map_err(|_| ProtocolError::BudgetExceeded)
            })
            .transpose()
    }
}

#[derive(Debug, Default)]
pub(crate) struct BufferedInput {
    bytes: Box<[u8]>,
    len: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl BufferedInput {
    pub(crate) fn append(
        &mut self,
        bytes: &[u8],
        budget: &ByteBudget,
    ) -> Result<(), ProtocolError> {
        let end = self.len + bytes.len();
        if end > MAX_TOOL_INPUT {
            return Err(ProtocolError::InputTooLarge);
        }
        if end > self.bytes.len() {
            let capacity = end.max(self.bytes.len() * 2).min(MAX_TOOL_INPUT);
            // Account for both buffers while copying into the larger allocation.
            let permit = budget.reserve(capacity)?;
            let mut buffer = vec![0; capacity].into_boxed_slice();
            buffer[..self.len].copy_from_slice(self.as_slice());
            self.bytes = buffer;
            self.permit = permit;
        }
        self.bytes[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// State belongs to a single open file description. Only RUN may dispatch a remote call.
#[derive(Debug)]
pub(crate) enum Call {
    Input(BufferedInput),
    Running,
    Output {
        bytes: Vec<u8>,
        offset: usize,
        _permit: Option<OwnedSemaphorePermit>,
    },
    Done,
}

impl Call {
    pub(crate) fn append(&mut self, data: &[u8], budget: &ByteBudget) -> Result<(), ProtocolError> {
        let Self::Input(input) = self else {
            return Err(ProtocolError::AlreadyRun);
        };
        input.append(payload(data)?, budget)
    }

    pub(crate) fn begin(&mut self) -> Result<BufferedInput, ProtocolError> {
        let Self::Input(input) = self else {
            return Err(ProtocolError::AlreadyRun);
        };
        let bytes = std::mem::take(input);
        *self = Self::Running;
        Ok(bytes)
    }

    pub(crate) fn finish(
        &mut self,
        bytes: Vec<u8>,
        budget: &ByteBudget,
    ) -> Result<(), ProtocolError> {
        // The remote call has already run, even if there is no room for its output.
        *self = Self::Done;
        let permit = budget.reserve(bytes.capacity())?;
        *self = Self::Output {
            bytes,
            offset: 0,
            _permit: permit,
        };
        Ok(())
    }

    pub(crate) fn next(&mut self) -> Result<Vec<u8>, ProtocolError> {
        let (bytes, offset) = match self {
            Self::Output { bytes, offset, .. } => (bytes, offset),
            Self::Done => return Ok(vec![0; FRAME]),
            _ => return Err(ProtocolError::NotReady),
        };
        let end = (*offset + PAYLOAD).min(bytes.len());
        let mut result = vec![0; FRAME];
        fill_frame(&mut result, &bytes[*offset..end]);
        if end == bytes.len() {
            *self = Self::Done;
        } else {
            *offset = end;
        }
        Ok(result)
    }
}

/// Write a result using the common CLI format and return its success status.
/// A failed call writes its result to `err`, so `out` stays empty and a pipeline
/// cannot mistake the error for data.
pub fn write_result(
    bytes: &[u8],
    pretty: bool,
    status: i32,
    mut out: impl Write,
    mut err: impl Write,
) -> Result<bool> {
    if status == RUN_TEXT {
        let text: String = serde_json::from_slice(bytes).context("invalid text tool result")?;
        out.write_all(text.as_bytes())?;
        out.flush()?;
        return Ok(true);
    }
    let success = match status {
        RUN_SUCCEEDED => Some(true),
        RUN_FAILED => Some(false),
        _ => None,
    };
    if let (false, Some(success)) = (pretty, success) {
        // A daemon that reports status has already serialized compact JSON.
        let target: &mut dyn Write = if success { &mut out } else { &mut err };
        target.write_all(bytes)?;
        target.write_all(b"\n")?;
        target.flush()?;
        return Ok(success);
    }
    let result: Value = serde_json::from_slice(bytes).context("invalid tool result")?;
    if success.is_none() {
        ensure!(result.is_object(), "expected a result object");
    }
    let success =
        success.unwrap_or_else(|| result["isError"] != true && result.get("error").is_none());
    let target: &mut dyn Write = if success { &mut out } else { &mut err };
    if pretty {
        serde_json::to_writer_pretty(&mut *target, &result)?;
    } else {
        serde_json::to_writer(&mut *target, &result)?;
    }
    target.write_all(b"\n")?;
    target.flush()?;
    Ok(success)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_output_reports_a_broken_pipe() {
        use std::io;

        struct BrokenPipe;

        impl Write for BrokenPipe {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for (input, pretty, status) in [
            (br#""short text""#.as_slice(), false, RUN_TEXT),
            (b"{}", false, RUN_SUCCEEDED),
            (b"{}", true, RUN_SUCCEEDED),
        ] {
            let output = io::BufWriter::new(BrokenPipe);
            let result = write_result(input, pretty, status, output, io::sink()).unwrap_err();
            assert_eq!(
                result.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::BrokenPipe
            );
        }
    }

    #[test]
    fn compact_and_pretty_json_preserve_newlines_inside_strings() {
        let input = br#"["one\ntwo\r\n","literal\\n"]"#;
        let cases: &[(bool, &[u8])] = &[
            (false, b"[\"one\\ntwo\\r\\n\",\"literal\\\\n\"]\n"),
            (true, b"[\n  \"one\\ntwo\\r\\n\",\n  \"literal\\\\n\"\n]\n"),
        ];
        for &(pretty, expected) in cases {
            let mut output = Vec::new();
            assert!(
                write_result(input, pretty, RUN_SUCCEEDED, &mut output, std::io::sink()).unwrap()
            );
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn failed_results_go_to_err_and_leave_out_empty() {
        let input = br#"{"resultType":"complete","content":[],"isError":true}"#;
        let rpc_error = br#"{"error":{"message":"boom"}}"#;
        let cases: &[(&[u8], bool, i32)] = &[
            // Compact daemon output keeps its bytes.
            (input, false, RUN_FAILED),
            (input, true, RUN_FAILED),
            // A daemon without status reports failure through the result itself.
            (input, false, 0),
            (rpc_error, false, 0),
        ];
        for &(bytes, pretty, status) in cases {
            let (mut output, mut errors) = (Vec::new(), Vec::new());
            assert!(!write_result(bytes, pretty, status, &mut output, &mut errors).unwrap());
            assert!(output.is_empty());
            let printed: Value = serde_json::from_slice(&errors).unwrap();
            assert_eq!(printed, serde_json::from_slice::<Value>(bytes).unwrap());
            if !pretty && status == RUN_FAILED {
                assert_eq!(errors.strip_suffix(b"\n"), Some(bytes));
            }
        }
    }

    #[test]
    fn frame_state_machine() {
        let budget = ByteBudget::default();
        let mut call = Call::Input(BufferedInput::default());
        assert!(matches!(call.next(), Err(ProtocolError::NotReady)));
        assert!(call.append(&[0xff; FRAME], &budget).is_err());
        call.append(&frame(b"{"), &budget).unwrap();
        call.append(&frame(b"}"), &budget).unwrap();
        assert_eq!(call.begin().unwrap().as_slice(), b"{}");
        assert!(matches!(call.begin(), Err(ProtocolError::AlreadyRun)));
        assert_eq!(
            call.append(&frame(b"x"), &budget),
            Err(ProtocolError::AlreadyRun)
        );
        let expected = vec![0xab; FRAME * 3];
        call.finish(expected.clone(), &budget).unwrap();
        let mut bytes = Vec::new();
        loop {
            let buf = call.next().unwrap();
            let chunk = payload(&buf).unwrap();
            if chunk.is_empty() {
                break;
            }
            bytes.extend_from_slice(chunk);
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn buffered_inputs_share_the_budget_across_handles_and_running_calls() {
        let budget = ByteBudget::with_byte_limit(12);
        let mut first = Call::Input(BufferedInput::default());
        let mut second = Call::Input(BufferedInput::default());
        first.append(&frame(b"one "), &budget).unwrap();
        second.append(&frame(b"other"), &budget).unwrap();
        assert_eq!(
            first.append(&frame(b"two"), &budget),
            Err(ProtocolError::BudgetExceeded)
        );

        let running_input = second.begin().unwrap();
        drop(second);
        assert_eq!(
            first.append(&frame(b"two"), &budget),
            Err(ProtocolError::BudgetExceeded)
        );
        drop(running_input);
        first.append(&frame(b"two"), &budget).unwrap();
        assert_eq!(first.begin().unwrap().as_slice(), b"one two");
    }

    #[test]
    fn last_output_frame_releases_the_budget_before_close() {
        let budget = ByteBudget::with_byte_limit(PAYLOAD + 1);
        let mut first = Call::Running;
        first.finish(vec![1; PAYLOAD + 1], &budget).unwrap();
        let mut second = Call::Input(BufferedInput::default());
        assert_eq!(
            second.append(&frame(b"x"), &budget),
            Err(ProtocolError::BudgetExceeded)
        );
        assert_eq!(payload(&first.next().unwrap()).unwrap().len(), PAYLOAD);
        let mut completed_call = Call::Running;
        assert_eq!(
            completed_call.finish(vec![1], &budget),
            Err(ProtocolError::BudgetExceeded)
        );
        assert!(matches!(
            completed_call.begin(),
            Err(ProtocolError::AlreadyRun)
        ));

        assert_eq!(payload(&first.next().unwrap()).unwrap(), &[1]);
        second.append(&frame(b"x"), &budget).unwrap();
        assert!(payload(&first.next().unwrap()).unwrap().is_empty());
        assert!(matches!(first.begin(), Err(ProtocolError::AlreadyRun)));
    }
}
