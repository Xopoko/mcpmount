use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mcpfs_ioctl::lookup::{Arguments, BUFFER_LIMIT, Call, Command, OpenName, Packet, WAIT_HOLD};
use mcpfs_ioctl::{ByteBudget, ProtocolError};
use mcpfs_vfs::{ToolOutput, Vfs};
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
    fn close(&self) {
        let mut state = self.state.lock().unwrap();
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

    pub async fn command(
        &self,
        vfs: &Arc<Vfs>,
        id: u64,
        command: Command,
    ) -> Result<u64, nfsstat3> {
        if command == Command::Close {
            if let Some(session) = self.table.lock().unwrap().sessions.remove(&id) {
                session.close();
            }
            return Ok(ACK_ID);
        }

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
                    let result = invoke(vfs, session.ino, input, cancelled).await;
                    let mut state = session.state.lock().unwrap();
                    state.cancel.take();
                    if !state.closed {
                        state.call.finish(result, &budget, Instant::now());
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
        let state = session.state.lock().unwrap();
        if state.closed {
            return Err(NFS3ERR_STALE);
        }
        state.call.packet().map(|_| ()).ok_or(NFS3ERR_NOENT)
    }

    pub fn result<T>(&self, id: u64, read: impl FnOnce(&Packet) -> T) -> Result<T, nfsstat3> {
        let session = self.session(id - 1)?;
        let state = session.state.lock().unwrap();
        if state.closed {
            return Err(NFS3ERR_STALE);
        }
        state.call.packet().map(read).ok_or(NFS3ERR_STALE)
    }

    pub fn expire(&self) {
        let mut table = self.table.lock().unwrap();
        let now = Instant::now();
        table.sessions.retain(|_, session| {
            let expired = session.state.lock().unwrap().call.expired(now);
            if expired {
                session.close();
            }
            !expired
        });
    }

    pub fn shutdown(&self) {
        let mut table = self.table.lock().unwrap();
        table.closing = true;
        for (_, session) in table.sessions.drain() {
            session.close();
        }
    }
}

async fn invoke(
    vfs: Arc<Vfs>,
    ino: u64,
    input: Arguments,
    mut cancelled: oneshot::Receiver<()>,
) -> Result<ToolOutput, Packet> {
    let parsed = tokio::task::spawn_blocking(move || {
        serde_json::from_slice(input.bytes()).map(|arguments| (input, arguments))
    });
    let (_input, arguments) = tokio::select! {
        _ = &mut cancelled => return Err(Packet::error(UNAVAILABLE)),
        parsed = parsed => parsed
            .map_err(|_| Packet::error(UNAVAILABLE))?
            .map_err(|_| Packet::invalid_arguments())?,
    };
    let fh = vfs
        .open(ino)
        .await
        .map_err(|_| Packet::error(UNAVAILABLE))?
        .fh;
    let result = vfs.invoke_cancellable(ino, fh, arguments, cancelled).await;
    vfs.release(ino, fh);
    result.map_err(|_| Packet::error(UNAVAILABLE))
}

fn protocol_error(error: ProtocolError) -> nfsstat3 {
    match error {
        ProtocolError::InputTooLarge => NFS3ERR_FBIG,
        ProtocolError::BudgetExceeded => NFS3ERR_NOSPC,
        _ => NFS3ERR_INVAL,
    }
}
