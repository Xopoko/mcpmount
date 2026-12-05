//! Portable name encoding and per-call state for the filesystem lookup channel.

use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use mcpfs_vfs::ToolOutput;
use tokio::sync::OwnedSemaphorePermit;

use crate::protocol::{BufferedInput, INVALID_ARGUMENTS, status_code};
use crate::{ByteBudget, ProtocolError, RUN_FAILED};

pub const DIRECTORY: &str = ".~call";
pub const CHUNK_BYTES: usize = 180;
pub const BUFFER_LIMIT: usize = 64 * 1024 * 1024;
pub const WAIT_HOLD: Duration = Duration::from_millis(500);
pub const WAIT_LEASE: Duration = Duration::from_secs(2);
pub const IDLE_LEASE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct OpenName {
    pub tool: u64,
    pub nonce: u128,
}

fn decimal<T: std::str::FromStr>(input: &str) -> Option<T> {
    if input.is_empty()
        || input.starts_with('0') && input.len() > 1
        || !input.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    input.parse().ok()
}

impl OpenName {
    pub fn encode(self) -> String {
        format!("{}.{:032x}", self.tool, self.nonce)
    }

    pub fn parse(name: &str) -> Option<Self> {
        let (tool, nonce) = name.split_once('.')?;
        if nonce.len() != 32
            || !nonce
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        Some(Self {
            tool: decimal(tool)?,
            nonce: u128::from_str_radix(nonce, 16).ok()?,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Command {
    Input(u32, Vec<u8>),
    Run(u32),
    Wait(u64),
    Result,
    Close,
}

impl Command {
    pub fn encode(&self) -> String {
        match self {
            Self::Input(index, bytes) => format!("{index}.{}", URL_SAFE_NO_PAD.encode(bytes)),
            Self::Run(chunks) => format!("run.{chunks}"),
            Self::Wait(index) => format!("wait.{index}"),
            Self::Result => "result".into(),
            Self::Close => "close".into(),
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "result" => Some(Self::Result),
            "close" => Some(Self::Close),
            name => match name.split_once('.')? {
                ("run", chunks) => Some(Self::Run(decimal(chunks)?)),
                ("wait", index) => Some(Self::Wait(decimal(index)?)),
                (index, chunk) if !chunk.is_empty() && chunk.len() <= CHUNK_BYTES * 4 / 3 => {
                    let bytes = URL_SAFE_NO_PAD.decode(chunk).ok()?;
                    Some(Self::Input(decimal(index)?, bytes))
                }
                _ => None,
            },
        }
    }
}

pub struct Arguments(BufferedInput);

impl Arguments {
    pub fn bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

pub struct Packet {
    status: [u8; 4],
    bytes: OutputBytes,
}

enum OutputBytes {
    Buffered(Vec<u8>, Option<OwnedSemaphorePermit>),
    Error(&'static [u8]),
}

impl Packet {
    fn new(result: ToolOutput, budget: &ByteBudget) -> Self {
        let Ok(permit) = budget.reserve(result.bytes.capacity()) else {
            return Self::error(
                br#"{"error":{"message":"tool result exceeds the mount buffer limit"}}"#,
            );
        };
        Self {
            status: status_code(result.status).to_le_bytes(),
            bytes: OutputBytes::Buffered(result.bytes, permit),
        }
    }

    pub fn error(bytes: &'static [u8]) -> Self {
        Self {
            status: RUN_FAILED.to_le_bytes(),
            bytes: OutputBytes::Error(bytes),
        }
    }

    pub fn invalid_arguments() -> Self {
        Self::error(INVALID_ARGUMENTS)
    }

    fn body(&self) -> &[u8] {
        match &self.bytes {
            OutputBytes::Buffered(bytes, _permit) => bytes,
            OutputBytes::Error(bytes) => bytes,
        }
    }

    pub fn size(&self) -> u64 {
        (self.status.len() + self.body().len()) as u64
    }

    pub fn read(&self, offset: u64, count: u32) -> Vec<u8> {
        let start = offset.min(self.size()) as usize;
        let end = offset.saturating_add(u64::from(count)).min(self.size()) as usize;
        let body_start = start.saturating_sub(self.status.len());
        let body_end = end.saturating_sub(self.status.len());
        let mut data = Vec::with_capacity(end - start);
        data.extend_from_slice(
            &self.status[start.min(self.status.len())..end.min(self.status.len())],
        );
        data.extend_from_slice(&self.body()[body_start..body_end]);
        data
    }
}

enum Phase {
    Input(BufferedInput),
    Running,
    Done(Packet),
}

pub struct Call {
    chunks: u32,
    phase: Phase,
    last_activity: Instant,
}

impl Call {
    pub fn new(now: Instant) -> Self {
        Self {
            chunks: 0,
            phase: Phase::Input(BufferedInput::default()),
            last_activity: now,
        }
    }

    pub fn append(
        &mut self,
        index: u32,
        bytes: &[u8],
        budget: &ByteBudget,
        now: Instant,
    ) -> Result<(), ProtocolError> {
        if index < self.chunks {
            return Ok(());
        }
        if index != self.chunks || bytes.is_empty() || bytes.len() > CHUNK_BYTES {
            return Err(ProtocolError::InvalidFrame);
        }
        let Phase::Input(input) = &mut self.phase else {
            return Err(ProtocolError::AlreadyRun);
        };
        input.append(bytes, budget)?;
        self.chunks += 1;
        self.last_activity = now;
        Ok(())
    }

    pub fn begin(&mut self, chunks: u32, now: Instant) -> Result<Option<Arguments>, ProtocolError> {
        if chunks != self.chunks {
            return Err(ProtocolError::InvalidFrame);
        }
        let Phase::Input(input) = &mut self.phase else {
            return Ok(None);
        };
        let arguments = Arguments(std::mem::take(input));
        self.phase = Phase::Running;
        self.last_activity = now;
        Ok(Some(arguments))
    }

    pub fn waiting(&mut self, now: Instant) -> Result<bool, ProtocolError> {
        match self.phase {
            Phase::Input(_) => Err(ProtocolError::NotReady),
            Phase::Running => {
                self.last_activity = now;
                Ok(true)
            }
            Phase::Done(_) => Ok(false),
        }
    }

    pub fn finish(
        &mut self,
        result: Result<ToolOutput, Packet>,
        budget: &ByteBudget,
        now: Instant,
    ) {
        if matches!(self.phase, Phase::Running) {
            self.phase = Phase::Done(match result {
                Ok(result) => Packet::new(result, budget),
                Err(packet) => packet,
            });
            self.last_activity = now;
        }
    }

    pub fn packet(&self) -> Option<&Packet> {
        match &self.phase {
            Phase::Done(packet) => Some(packet),
            _ => None,
        }
    }

    pub fn expired(&self, now: Instant) -> bool {
        let limit = if matches!(self.phase, Phase::Running) {
            WAIT_LEASE
        } else {
            IDLE_LEASE
        };
        now.duration_since(self.last_activity) >= limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_darwin_components_and_reject_noncanonical_inputs() {
        let open = OpenName {
            tool: u64::MAX,
            nonce: u128::MAX,
        };
        assert_eq!(OpenName::parse(&open.encode()), Some(open));
        let chunk = Command::Input(u32::MAX, (0..CHUNK_BYTES as u8).collect());
        assert!(chunk.encode().len() <= 255);
        assert_eq!(Command::parse(&chunk.encode()), Some(chunk));
        for invalid in [
            ".", "..", "00.YQ", "0.", "0.YQ=", "0.YR", "run.-1", "wait.+1", "close.0",
        ] {
            assert_eq!(Command::parse(invalid), None);
        }
        assert_eq!(OpenName::parse("1.A0000000000000000000000000000000"), None);
    }

    #[test]
    fn input_is_bounded_and_retries_do_not_repeat_a_call() {
        let now = Instant::now();
        let mut call = Call::new(now);
        let budget = ByteBudget::with_byte_limit(6);
        assert_eq!(call.waiting(now), Err(ProtocolError::NotReady));
        assert_eq!(
            call.append(1, b"x", &budget, now),
            Err(ProtocolError::InvalidFrame)
        );
        call.append(0, b"{}", &budget, now).unwrap();
        call.append(0, b"different duplicate", &budget, now)
            .unwrap();
        assert_eq!(
            call.append(1, b"too much", &budget, now),
            Err(ProtocolError::BudgetExceeded)
        );
        assert!(matches!(
            call.begin(2, now),
            Err(ProtocolError::InvalidFrame)
        ));
        assert_eq!(call.begin(1, now).unwrap().unwrap().bytes(), b"{}");
        assert!(call.begin(1, now).unwrap().is_none());
        assert_eq!(
            call.append(1, b"x", &budget, now),
            Err(ProtocolError::AlreadyRun)
        );
    }

    #[test]
    fn waiting_renews_a_running_call_and_result_has_exact_length() {
        let now = Instant::now();
        let mut call = Call::new(now);
        assert!(!call.expired(now + IDLE_LEASE - WAIT_LEASE));
        call.begin(0, now).unwrap();
        assert!(call.expired(now + WAIT_LEASE));
        let renewed = now + WAIT_LEASE / 2;
        assert_eq!(call.waiting(renewed), Ok(true));
        assert!(!call.expired(now + WAIT_LEASE));
        call.finish(
            Err(Packet::invalid_arguments()),
            &ByteBudget::default(),
            renewed,
        );
        assert_eq!(call.waiting(renewed), Ok(false));
        assert!(call.expired(renewed + IDLE_LEASE));
        let packet = call.packet().unwrap();
        assert_eq!(packet.read(0, 4), RUN_FAILED.to_le_bytes());
        assert_eq!(packet.read(3, 5), b"\0{\"er");
        assert_eq!(packet.read(0, u32::MAX).len() as u64, packet.size());
        assert!(packet.read(u64::MAX, 1).is_empty());
    }
}
