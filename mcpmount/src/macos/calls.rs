use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mcpfs_ioctl::lookup::{
    Arguments, BUFFER_LIMIT, Call, Command, OpenName, OutputBuffer, Packet, ParsedArguments,
    WAIT_HOLD,
};
use mcpfs_ioctl::{ByteBudget, ProtocolError};
use mcpfs_vfs::Vfs;
use nfs3_server::nfs3_types::nfs3::nfsstat3::{self, *};
use tokio::sync::{Notify, Semaphore, oneshot};

pub const DIRECTORY_ID: u64 = 1 << 62;
pub const ACK_ID: u64 = DIRECTORY_ID + 1;
const MAX_SESSIONS: usize = 128;
const MAX_RUNNING: usize = 8;
const UNAVAILABLE: &[u8] = br#"{"error":{"message":"tool call could not be completed"}}"#;

struct State {
    call: Call,
    cancel: Option<oneshot::Sender<()>>,
    closed: bool,
}

struct Session {
    name: OpenName,
    ino: u64,
    state: Mutex<State>,
    ready: Notify,
}

impl Session {
    fn close(&self, state: &mut State) {
        state.closed = true;
        if let Some(cancel) = state.cancel.take() {
            let _ = cancel.send(());
        }
        self.ready.notify_waiters();
    }
}

struct Table {
    sessions: HashMap<u64, Arc<Session>>,
    next_id: u64,
    closing: bool,
}

pub struct Calls {
    table: Mutex<Table>,
    budget: ByteBudget,
    slots: Arc<Semaphore>,
}

impl Calls {
    pub fn new() -> Self {
        Self {
            table: Mutex::new(Table {
                sessions: HashMap::new(),
                next_id: ACK_ID + 1,
                closing: false,
            }),
            budget: ByteBudget::with_byte_limit(BUFFER_LIMIT),
            slots: Arc::new(Semaphore::new(MAX_RUNNING)),
        }
    }

    pub fn open(&self, name: OpenName, ino: u64) -> Result<u64, nfsstat3> {
        let mut table = self.table.lock().unwrap();
        if table.closing {
            return Err(NFS3ERR_IO);
        }
        if let Some((&id, _)) = table
            .sessions
            .iter()
            .find(|(_, session)| session.name == name)
        {
            return Ok(id);
        }
        if table.sessions.len() >= MAX_SESSIONS {
            return Err(NFS3ERR_NOSPC);
        }
        let id = table.next_id;
        table.next_id = id.checked_add(2).ok_or(NFS3ERR_NOSPC)?;
        table.sessions.insert(
            id,
            Arc::new(Session {
                name,
                ino,
                state: Mutex::new(State {
                    call: Call::new(Instant::now()),
                    cancel: None,
                    closed: false,
                }),
                ready: Notify::new(),
            }),
        );
        Ok(id)
    }

    pub fn is_result(id: u64) -> bool {
        id > ACK_ID && id % 2 == 1
    }

    fn session(&self, id: u64) -> Result<Arc<Session>, nfsstat3> {
        self.table
            .lock()
            .unwrap()
            .sessions
            .get(&id)
            .cloned()
            .ok_or(NFS3ERR_STALE)
    }

    pub fn check_dir(&self, id: u64) -> Result<(), nfsstat3> {
        if id == ACK_ID || Self::is_result(id) {
            return Err(NFS3ERR_NOTDIR);
        }
        if id != DIRECTORY_ID {
            self.session(id)?;
        }
        Ok(())
    }

    pub fn close(&self, id: u64) -> Result<u64, nfsstat3> {
        let mut table = self.table.lock().unwrap();
        if id <= ACK_ID || id >= table.next_id || Self::is_result(id) {
            return Err(NFS3ERR_STALE);
        }
        if let Some(session) = table.sessions.remove(&id) {
            session.close(&mut session.state.lock().unwrap());
        }
        Ok(ACK_ID)
    }

    pub async fn command(
        &self,
        vfs: &Arc<Vfs>,
        id: u64,
        command: Command,
    ) -> Result<u64, nfsstat3> {
        let session = self.session(id)?;
        if matches!(command, Command::Wait(_)) {
            return self.wait(&session).await.map(|()| ACK_ID);
        }

        let mut state = session.state.lock().unwrap();
        if state.closed {
            return Err(NFS3ERR_STALE);
        }
        match command {
            Command::Input(index, bytes) => {
                state
                    .call
                    .append(index, &bytes, &self.budget, Instant::now())
                    .map_err(protocol_error)?;
                Ok(ACK_ID)
            }
            Command::Run(chunks) => {
                // Skip slot allocation for a retransmission of an already sealed call.
                if state.cancel.is_some() || state.call.packet().is_some() {
                    state
                        .call
                        .begin(chunks, Instant::now())
                        .map_err(protocol_error)?;
                    return Ok(ACK_ID);
                }
                let slot = self
                    .slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| NFS3ERR_NOSPC)?;
                let Some(input) = state
                    .call
                    .begin(chunks, Instant::now())
                    .map_err(protocol_error)?
                else {
                    return Ok(ACK_ID);
                };
                let (cancel, cancelled) = oneshot::channel();
                state.cancel = Some(cancel);
                let session = session.clone();
                let vfs = vfs.clone();
                let budget = self.budget.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    let packet = invoke(vfs, session.ino, input, budget, cancelled).await;
                    let mut state = session.state.lock().unwrap();
                    state.cancel.take();
                    if !state.closed {
                        state.call.finish(packet, Instant::now());
                        session.ready.notify_waiters();
                    }
                });
                Ok(ACK_ID)
            }
            Command::Result => state.call.packet().map(|_| id + 1).ok_or(NFS3ERR_NOENT),
            Command::Close | Command::Wait(_) => unreachable!(),
        }
    }

    async fn wait(&self, session: &Session) -> Result<(), nfsstat3> {
        let ready = session.ready.notified();
        {
            let mut state = session.state.lock().unwrap();
            if state.closed {
                return Err(NFS3ERR_STALE);
            }
            if !state.call.waiting(Instant::now()).map_err(protocol_error)? {
                return Ok(());
            }
        }
        let _ = tokio::time::timeout(WAIT_HOLD, ready).await;
        let mut state = session.state.lock().unwrap();
        if state.closed {
            return Err(NFS3ERR_STALE);
        }
        if state.call.packet().is_none() {
            return Err(NFS3ERR_NOENT);
        }
        state.call.waiting(Instant::now()).map_err(protocol_error)?;
        Ok(())
    }

    pub fn result<T>(
        &self,
        id: u64,
        reading: bool,
        project: impl FnOnce(&Packet) -> T,
    ) -> Result<T, nfsstat3> {
        let session = self.session(id - 1)?;
        let mut state = session.state.lock().unwrap();
        if state.closed {
            return Err(NFS3ERR_STALE);
        }
        let packet = if reading {
            state.call.read_packet(Instant::now())
        } else {
            state.call.packet()
        };
        packet.map(project).ok_or(NFS3ERR_STALE)
    }

    pub fn expire(&self) {
        self.expire_at(Instant::now());
    }

    fn expire_at(&self, now: Instant) {
        let mut table = self.table.lock().unwrap();
        table.sessions.retain(|_, session| {
            let mut state = session.state.lock().unwrap();
            if state.call.expired(now) {
                session.close(&mut state);
                return false;
            }
            true
        });
    }

    pub fn shutdown(&self) {
        let mut table = self.table.lock().unwrap();
        table.closing = true;
        for (_, session) in table.sessions.drain() {
            session.close(&mut session.state.lock().unwrap());
        }
    }
}

async fn invoke(
    vfs: Arc<Vfs>,
    ino: u64,
    input: Arguments,
    budget: ByteBudget,
    mut cancelled: oneshot::Receiver<()>,
) -> Packet {
    let parse_budget = budget.clone();
    let ParsedArguments {
        reservation,
        value: arguments,
    } = match tokio::task::spawn_blocking(move || input.parse(&parse_budget)).await {
        Ok(Ok(parsed)) => parsed,
        Ok(Err(packet)) => return packet,
        Err(_) => return Packet::error(UNAVAILABLE),
    };
    let Ok(opened) = (tokio::select! {
        biased;
        _ = &mut cancelled => return Packet::error(UNAVAILABLE),
        opened = vfs.open(ino) => opened,
    }) else {
        return Packet::error(UNAVAILABLE);
    };
    let fh = opened.fh;
    let result = vfs
        .invoke_cancellable_into(
            ino,
            fh,
            arguments,
            cancelled,
            reservation,
            OutputBuffer::new(budget),
        )
        .await;
    vfs.release(ino, fh);
    result.map_or_else(
        |_| Packet::error(UNAVAILABLE),
        |(writer, status)| writer.finish(status),
    )
}

fn protocol_error(error: ProtocolError) -> nfsstat3 {
    match error {
        ProtocolError::InputTooLarge => NFS3ERR_FBIG,
        ProtocolError::BudgetExceeded => NFS3ERR_NOSPC,
        _ => NFS3ERR_INVAL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcpfs_ioctl::lookup::IDLE_LEASE;

    #[test]
    fn close_acknowledges_only_issued_session_ids() {
        let calls = Calls::new();
        let first = ACK_ID + 1;
        assert!(matches!(calls.close(first), Err(NFS3ERR_STALE)));
        let id = calls.open(OpenName { tool: 2, nonce: 0 }, 3).unwrap();
        assert_eq!(id, first);
        assert!(matches!(calls.close(id + 1), Err(NFS3ERR_STALE)));
        assert!(matches!(calls.close(id + 2), Err(NFS3ERR_STALE)));
        assert_eq!(calls.close(id).ok(), Some(ACK_ID));
        assert_eq!(calls.close(id).ok(), Some(ACK_ID));
        assert!(matches!(calls.check_dir(id), Err(NFS3ERR_STALE)));

        let second = calls.open(OpenName { tool: 2, nonce: 1 }, 3).unwrap();
        calls.expire_at(Instant::now() + IDLE_LEASE);
        assert!(matches!(calls.check_dir(second), Err(NFS3ERR_STALE)));
        assert_eq!(calls.close(second).ok(), Some(ACK_ID));
    }
}
