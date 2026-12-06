//! Portable name encoding and per-call state for the filesystem lookup channel.

use std::io::{self, Write};
use std::slice::Iter;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use mcpfs_vfs::ToolStatus;
use serde_json::{Map, Value};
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

pub struct ParsedArguments {
    pub value: Map<String, Value>,
    pub reservation: Option<OwnedSemaphorePermit>,
}

impl Arguments {
    fn bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    pub fn parse(self, budget: &ByteBudget) -> Result<ParsedArguments, Packet> {
        let estimate = parse_allocation(self.bytes()).ok_or_else(Packet::invalid_arguments)?;
        let exceeds_budget = || {
            Packet::error(
                br#"{"error":{"message":"tool arguments exceed the mount buffer limit"}}"#,
            )
        };
        let permit = budget.reserve(estimate).map_err(|_| exceeds_budget())?;
        let value =
            serde_json::from_slice(self.bytes()).map_err(|_| Packet::invalid_arguments())?;
        drop(self);
        let reservation = match permit {
            Some(mut permit) => {
                let retained = retained_object(&value);
                if retained == 0 {
                    None
                } else {
                    Some(permit.split(retained).ok_or_else(exceeds_budget)?)
                }
            }
            None => None,
        };
        Ok(ParsedArguments { value, reservation })
    }
}

#[derive(Clone, Copy)]
struct Container {
    opening: u8,
    separators: usize,
}

// The raw input has its own reservation. Account for the final allocations and
// the largest old Vec allocation that might coexist with its replacement.
fn parse_allocation(bytes: &[u8]) -> Option<usize> {
    let mut containers = [Container {
        opening: 0,
        separators: 0,
    }; 128];
    let mut depth = 0;
    let mut estimate = 0;
    let mut escaped_string = 0;
    let mut growth = 0;
    let mut previous = 0;
    let mut bytes = bytes.iter();
    while let Some(&byte) = bytes.next() {
        match byte {
            b'"' => {
                let (len, escaped) = string_allocation(&mut bytes)?;
                estimate += len;
                if escaped {
                    escaped_string = escaped_string.max(len);
                }
            }
            b'{' | b'[' => {
                *containers.get_mut(depth)? = Container {
                    opening: byte,
                    separators: 0,
                };
                depth += 1;
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                let container = containers[depth];
                match (container.opening, byte) {
                    (b'{', b'}') => estimate += object_allocation(container.separators),
                    (b'[', b']') if previous == b'[' => {}
                    (b'[', b']') => {
                        let capacity = (container.separators + 1).next_power_of_two().max(4);
                        let allocation = capacity * size_of::<Value>();
                        estimate += allocation;
                        if capacity > 4 {
                            growth = growth.max(allocation / 2);
                        }
                    }
                    _ => return None,
                }
            }
            b':' if depth > 0 && containers[depth - 1].opening == b'{' => {
                containers[depth - 1].separators += 1;
            }
            b',' if depth > 0 && containers[depth - 1].opening == b'[' => {
                containers[depth - 1].separators += 1;
            }
            b' ' | b'\t' | b'\n' | b'\r' => continue,
            _ => {}
        }
        previous = byte;
    }
    // from_slice borrows unescaped strings and reuses one scratch Vec for escapes.
    if escaped_string > 0 {
        estimate += (2 * escaped_string).max(8);
        if escaped_string > 8 {
            growth = growth.max(escaped_string);
        }
    }
    (depth == 0).then_some(estimate + growth)
}

fn object_allocation(members: usize) -> usize {
    // serde_json uses BTreeMap without preserve_order. A node has 11 key/value
    // slots and two words of header including padding. Internal nodes add 12 links.
    const WORD: usize = size_of::<usize>();
    const LEAF: usize = 2 * WORD + 11 * (size_of::<String>() + size_of::<Value>());
    const INTERNAL: usize = LEAF + 12 * WORD;
    match members {
        0 => 0,
        1..=11 => LEAF,
        _ => {
            // Each leaf holds at least five keys, with one separator between
            // leaves. Internal nodes have at least six children, or two at the root.
            let leaves = (members + 1) / 6;
            let internal = (leaves + 3) / 5;
            leaves * LEAF + internal * INTERNAL
        }
    }
}

fn retained_object(value: &Map<String, Value>) -> usize {
    object_allocation(value.len())
        + value
            .iter()
            .map(|(key, value)| key.capacity() + retained_value(value))
            .sum::<usize>()
}

fn retained_value(value: &Value) -> usize {
    match value {
        Value::Array(values) => {
            values.capacity() * size_of::<Value>()
                + values.iter().map(retained_value).sum::<usize>()
        }
        Value::String(value) => value.capacity(),
        Value::Object(value) => retained_object(value),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

fn string_allocation(bytes: &mut Iter<'_, u8>) -> Option<(usize, bool)> {
    let mut len = 0;
    let mut escaped = false;
    while let Some(&byte) = bytes.next() {
        match byte {
            b'"' => return Some((len, escaped)),
            b'\\' => {
                escaped = true;
                len += if *bytes.next()? == b'u' {
                    unicode_escape_len(bytes)?
                } else {
                    1
                };
            }
            _ => len += 1,
        }
    }
    None
}

fn unicode_escape_len(bytes: &mut Iter<'_, u8>) -> Option<usize> {
    fn code_unit(bytes: &mut Iter<'_, u8>) -> Option<u32> {
        (0..4).try_fold(0, |value, _| {
            Some(16 * value + char::from(*bytes.next()?).to_digit(16)?)
        })
    }
    let first = code_unit(bytes)?;
    if (0xd800..=0xdbff).contains(&first) {
        if (*bytes.next()?, *bytes.next()?) != (b'\\', b'u')
            || !(0xdc00..=0xdfff).contains(&code_unit(bytes)?)
        {
            return None;
        }
        Some(4)
    } else {
        Some(char::from_u32(first)?.len_utf8())
    }
}

pub struct Packet {
    status: [u8; 4],
    bytes: OutputBytes,
}

enum OutputBytes {
    Buffered(OutputBuffer),
    Error(&'static [u8]),
}

const OUTPUT_CHUNK: usize = 16 * 1024;
const OUTPUT_LIMIT: &[u8] =
    br#"{"error":{"message":"tool result exceeds the mount buffer limit"}}"#;

pub struct OutputBuffer {
    budget: ByteBudget,
    blocks: Vec<(Box<[u8]>, Option<OwnedSemaphorePermit>)>,
    len: usize,
    exhausted: bool,
}

impl OutputBuffer {
    pub fn new(budget: ByteBudget) -> Self {
        Self {
            budget,
            blocks: Vec::new(),
            len: 0,
            exhausted: false,
        }
    }

    pub fn finish(self, result: Result<ToolStatus, serde_json::Error>) -> Packet {
        match result {
            Ok(status) => Packet {
                status: status_code(status).to_le_bytes(),
                bytes: OutputBytes::Buffered(self),
            },
            Err(_) if self.exhausted => Packet::error(OUTPUT_LIMIT),
            Err(_) => Packet::error(br#"{"error":{"message":"could not serialize tool result"}}"#),
        }
    }

    fn copy_to(&self, target: &mut Vec<u8>, mut offset: usize, end: usize) {
        while offset < end {
            let block = offset / OUTPUT_CHUNK;
            let start = offset % OUTPUT_CHUNK;
            let count = (end - offset).min(OUTPUT_CHUNK - start);
            target.extend_from_slice(&self.blocks[block].0[start..start + count]);
            offset += count;
        }
    }
}

impl Write for OutputBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let offset = self.len % OUTPUT_CHUNK;
        if offset == 0 {
            let permit = self.budget.reserve(OUTPUT_CHUNK).map_err(|_| {
                self.exhausted = true;
                io::ErrorKind::OutOfMemory
            })?;
            self.blocks
                .push((vec![0; OUTPUT_CHUNK].into_boxed_slice(), permit));
        }
        let count = data.len().min(OUTPUT_CHUNK - offset);
        self.blocks.last_mut().unwrap().0[offset..offset + count].copy_from_slice(&data[..count]);
        self.len += count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Packet {
    pub fn error(bytes: &'static [u8]) -> Self {
        Self {
            status: RUN_FAILED.to_le_bytes(),
            bytes: OutputBytes::Error(bytes),
        }
    }

    pub fn invalid_arguments() -> Self {
        Self::error(INVALID_ARGUMENTS)
    }

    pub fn size(&self) -> u64 {
        let body = match &self.bytes {
            OutputBytes::Buffered(buffer) => buffer.len,
            OutputBytes::Error(bytes) => bytes.len(),
        };
        (self.status.len() + body) as u64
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
        match &self.bytes {
            OutputBytes::Buffered(buffer) => buffer.copy_to(&mut data, body_start, body_end),
            OutputBytes::Error(bytes) => data.extend_from_slice(&bytes[body_start..body_end]),
        }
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
        if matches!(self.phase, Phase::Input(_)) {
            return Err(ProtocolError::NotReady);
        }
        self.last_activity = now;
        Ok(matches!(self.phase, Phase::Running))
    }

    pub fn finish(&mut self, packet: Packet, now: Instant) {
        if matches!(self.phase, Phase::Running) {
            self.phase = Phase::Done(packet);
            self.last_activity = now;
        }
    }

    pub fn read_packet(&mut self, now: Instant) -> Option<&Packet> {
        let Phase::Done(packet) = &self.phase else {
            return None;
        };
        self.last_activity = now;
        Some(packet)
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
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    #[derive(Clone, Copy, Default)]
    struct Allocation {
        live: usize,
        peak: usize,
    }

    thread_local! {
        static ALLOCATION: Cell<Option<Allocation>> = const { Cell::new(None) };
    }

    fn track_allocation(removed: usize, added: usize) {
        let _ = ALLOCATION.try_with(|tracked| {
            if let Some(mut stats) = tracked.get() {
                stats.peak = stats.peak.max(stats.live + added);
                stats.live += added;
                stats.live -= removed;
                tracked.set(Some(stats));
            }
        });
    }

    struct CountingAllocator;

    // SAFETY: all allocation operations forward the original pointer and layout
    // to System. The counters only track allocations on the parsing thread.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                track_allocation(0, layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            track_allocation(layout.size(), 0);
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let ptr = unsafe { System.realloc(ptr, layout, size) };
            if !ptr.is_null() {
                // Allow the old and new allocations to overlap during realloc.
                track_allocation(layout.size(), size);
            }
            ptr
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    #[test]
    fn argument_estimate_bounds_peak_parse_heap() {
        use std::fmt::Write as _;

        let mut members = String::from("{");
        for i in 0..80_000 {
            write!(members, "\"k{i:05}\":0,").unwrap();
        }
        members.pop();
        members.push('}');
        let nested = format!(
            "{{\"items\":[{}{{}}]}}",
            r#"{"a":{"b":{"c":[true,null]}}},"#.repeat(2048)
        );
        let numbers = format!("{{\"items\":[{}0]}}", "1,2,-3,4,".repeat(16_384));
        let strings = format!("{{\"{}\":\"{}\"}}", "k".repeat(32_768), "x".repeat(524_288));
        let escapes = format!(
            "{{\"\\u00e9\":\"{}{}\"}}",
            "x".repeat(16_384),
            r#"\n\\\u0041\u20ac\uD83D\uDE80"#.repeat(10_000)
        );
        for (shape, input) in [
            ("small members", members),
            ("nested objects", nested),
            ("short numbers", numbers),
            ("long strings", strings),
            ("escapes", escapes),
        ] {
            let estimate = parse_allocation(input.as_bytes()).unwrap();
            ALLOCATION.set(Some(Allocation::default()));
            let result = serde_json::from_slice::<Map<String, Value>>(input.as_bytes());
            let stats = ALLOCATION.take().unwrap();
            let retained = retained_object(&result.unwrap());
            println!(
                "{shape}: input {}, live {}, peak {}, estimate {estimate}",
                input.len(),
                stats.live,
                stats.peak
            );
            assert!((stats.peak..=2 * stats.peak).contains(&estimate), "{shape}");
            assert!((stats.live..=estimate).contains(&retained), "{shape}");
        }
    }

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
        call.finish(Packet::invalid_arguments(), renewed);
        let waited = renewed + IDLE_LEASE - Duration::from_secs(1);
        assert_eq!(call.waiting(waited), Ok(false));
        assert!(!call.expired(renewed + IDLE_LEASE));
        let read = waited + IDLE_LEASE - Duration::from_secs(1);
        let packet = call.read_packet(read).unwrap();
        assert_eq!(packet.read(0, 4), RUN_FAILED.to_le_bytes());
        assert_eq!(packet.read(3, 5), b"\0{\"er");
        assert_eq!(packet.read(0, u32::MAX).len() as u64, packet.size());
        assert!(packet.read(u64::MAX, 1).is_empty());
        assert!(!call.expired(waited + IDLE_LEASE));
        assert!(call.expired(read + IDLE_LEASE));
    }

    #[test]
    fn dense_arrays_must_fit_the_budget_before_parsing() {
        let input = br#"{"array":[0,1,2,3,4,5,6,7],"text":"[0,1],: \"test\""}"#;
        let arguments = |budget| {
            let mut raw = BufferedInput::default();
            raw.append(input, budget).unwrap();
            Arguments(raw)
        };
        let estimate = parse_allocation(input).unwrap();
        let low = ByteBudget::with_byte_limit(estimate + input.len() - 1);
        let Err(packet) = arguments(&low).parse(&low) else {
            panic!("parse accepted more than the remaining budget");
        };
        assert!(String::from_utf8_lossy(&packet.read(4, u32::MAX)).contains("mount buffer limit"));
        assert!(low.reserve(estimate + input.len() - 1).is_ok());

        let budget = ByteBudget::with_byte_limit(estimate + input.len());
        let parsed = arguments(&budget).parse(&budget).ok().unwrap();
        assert_eq!(parsed.value["array"].as_array().unwrap().len(), 8);
        let retained = parsed.reservation.as_ref().unwrap().num_permits();
        assert_eq!(retained, retained_object(&parsed.value));
        assert!(retained < estimate);
        let available = estimate + input.len() - retained;
        assert!(budget.reserve(available).is_ok());
        assert!(budget.reserve(available + 1).is_err());
        drop(parsed);
        assert!(budget.reserve(estimate + input.len()).is_ok());
    }

    #[test]
    fn serialization_reserves_each_block_and_the_packet_keeps_them() {
        let value = "x".repeat(OUTPUT_CHUNK);
        let budget = ByteBudget::with_byte_limit(2 * OUTPUT_CHUNK);
        let held = budget.reserve(1).unwrap();
        let mut writer = OutputBuffer::new(budget.clone());
        let result = serde_json::to_writer(&mut writer, &value).map(|()| ToolStatus::Text);
        let packet = writer.finish(result);
        assert_eq!(packet.read(0, 4), RUN_FAILED.to_le_bytes());
        assert_eq!(packet.read(4, u32::MAX), OUTPUT_LIMIT);
        drop(held);
        assert!(budget.reserve(2 * OUTPUT_CHUNK).is_ok());

        let mut writer = OutputBuffer::new(budget.clone());
        let result = serde_json::to_writer(&mut writer, &value).map(|()| ToolStatus::Text);
        let packet = writer.finish(result);
        assert_eq!(packet.read(0, 4), crate::RUN_TEXT.to_le_bytes());
        assert_eq!(packet.read(4 + OUTPUT_CHUNK as u64 - 2, 4), b"xxx\"");
        assert!(budget.reserve(1).is_err());
        drop(packet);
        assert!(budget.reserve(2 * OUTPUT_CHUNK).is_ok());
    }
}
