// Modified in OxMCP.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nfs3_server::nfs3_types::nfs3::nfsstat3::{self, *};
use oxmcp_ioctl::lookup::{
    Arguments, BUFFER_LIMIT, Call, Command, OpenName, OutputBuffer, Packet, ParsedArguments,
    WAIT_HOLD,
};
use oxmcp_ioctl::{ByteBudget, ProtocolError};
use oxmcp_vfs::{ShareUsers, Vfs, View};
use tokio::sync::{Notify, Semaphore, oneshot};

pub const DIRECTORY_ID: u64 = 1 << 62;
pub const ACK_ID: u64 = DIRECTORY_ID + 1;
const MAX_SESSIONS: usize = 128;
pub(super) const MAX_RUNNING: usize = 8;
const UNAVAILABLE: &[u8] = br#"{"error":{"message":"tool call could not be completed"}}"#;

struct State {
    call: Call,
    cancel: Option<oneshot::Sender<()>>,
    closed: bool,
}

struct Session {
    uid: Option<u32>,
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
    share_users: Option<ShareUsers>,
    owner_uid: u32,
}

impl Calls {
    pub fn new(share_users: Option<ShareUsers>, owner_uid: u32) -> Self {
        Self {
            table: Mutex::new(Table {
                sessions: HashMap::new(),
                next_id: ACK_ID + 1,
                closing: false,
            }),
            budget: ByteBudget::with_byte_limit(BUFFER_LIMIT),
            slots: Arc::new(Semaphore::new(MAX_RUNNING)),
            share_users,
            owner_uid,
        }
    }

    pub fn authorize(&self, auth: &nfs3_server::nfs3_types::rpc::auth_unix) -> bool {
        auth.uid == self.owner_uid
            || auth.uid == 0
            || self
                .share_users
                .as_ref()
                .is_some_and(|share| share.authorize(auth.uid, auth.gid, &auth.gids))
    }

    pub fn sharing(&self) -> bool {
        self.share_users.is_some()
    }

    pub fn open(&self, name: OpenName, ino: u64) -> Result<u64, nfsstat3> {
        let mut table = self.table.lock().unwrap();
        if table.closing {
            return Err(NFS3ERR_IO);
        }
        let uid = super::nfs::request_uid();
        if let Some((&id, _)) = table
            .sessions
            .iter()
            .find(|(_, session)| session.uid == uid && session.name == name)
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
                uid,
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
            .and_then(|session| {
                if session.uid == super::nfs::request_uid() {
                    Ok(session)
                } else {
                    Err(NFS3ERR_ACCES)
                }
            })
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
        if let Some(session) = table.sessions.get(&id)
            && session.uid != super::nfs::request_uid()
        {
            return Err(NFS3ERR_ACCES);
        }
        if let Some(session) = table.sessions.remove(&id) {
            session.close(&mut session.state.lock().unwrap());
        }
        Ok(ACK_ID)
    }

    pub async fn command(
        &self,
        vfs: &Arc<Vfs>,
        view: &Arc<View>,
        id: u64,
        command: Command,
    ) -> Result<u64, nfsstat3> {
        let session = self.session(id)?;
        if matches!(command, Command::Wait(_)) {
            return self.wait(&session).await.map(|()| ACK_ID);
        }

        let extended = matches!(command, Command::RunExt(_));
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
            Command::Run(chunks) | Command::RunExt(chunks) => {
                let now = Instant::now();
                let Some(input) = state.call.begin(chunks, now).map_err(protocol_error)? else {
                    return Ok(ACK_ID);
                };
                let Ok(slot) = self.slots.clone().try_acquire_owned() else {
                    let packet =
                        Packet::error(br#"{"error":{"message":"mount busy; call not started"}}"#);
                    state.call.finish(packet, now);
                    return Ok(ACK_ID);
                };
                let (cancel, cancelled) = oneshot::channel();
                state.cancel = Some(cancel);
                let session = session.clone();
                let vfs = vfs.clone();
                let view = view.clone();
                let budget = self.budget.clone();
                let origin = Origin {
                    caller: super::nfs::request_caller(),
                    extended,
                };
                tokio::spawn(async move {
                    let _slot = slot;
                    let packet =
                        invoke(vfs, view, session.ino, input, budget, cancelled, origin).await;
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

pub(super) struct Origin {
    pub(super) caller: Option<oxmcp_vfs::Caller>,
    pub(super) extended: bool,
}

pub(super) async fn invoke(
    vfs: Arc<Vfs>,
    view: Arc<View>,
    ino: u64,
    input: Arguments,
    budget: ByteBudget,
    mut cancelled: oneshot::Receiver<()>,
    origin: Origin,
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
        opened = vfs.open(&view, ino) => opened,
    }) else {
        return Packet::error(UNAVAILABLE);
    };
    let fh = opened.fh;
    let result = vfs
        .invoke_cancellable_into(
            &view,
            ino,
            fh,
            arguments,
            cancelled,
            reservation,
            OutputBuffer::new(budget),
            origin.caller,
        )
        .await;
    vfs.release(ino, fh);
    result.map_or_else(
        |_| Packet::error(UNAVAILABLE),
        |(writer, status)| writer.finish(status, origin.extended),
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
    use oxmcp_ioctl::lookup::IDLE_LEASE;

    #[test]
    fn close_acknowledges_only_issued_session_ids() {
        let calls = Calls::new(None, 501);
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

    #[tokio::test]
    async fn saturated_call_returns_a_terminal_busy_result() {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let args = ["stdio://", "/mount", "--", "python3"]
            .map(std::ffi::OsString::from)
            .into_iter()
            .chain([fixture.into_os_string()])
            .collect::<Vec<_>>();
        let (_, servers, _, _) = oxmcp_vfs::parse_mount(&args).unwrap();
        let options = oxmcp_vfs::MountOptions::posix("oxmcp-tool");
        let (vfs, sessions) = Vfs::connect(servers, options, None).await.unwrap();
        let view = vfs.view();

        let mut calls = Calls::new(None, 501);
        calls.budget = ByteBudget::with_byte_limit(2);
        let call = calls.open(OpenName { tool: 2, nonce: 0 }, 2).unwrap();
        let next = calls.open(OpenName { tool: 2, nonce: 1 }, 2).unwrap();
        let input = || Command::Input(0, b"{}".to_vec());
        assert_eq!(calls.command(&vfs, &view, call, input()).await, Ok(ACK_ID));
        assert_eq!(
            calls.command(&vfs, &view, next, input()).await,
            Err(NFS3ERR_NOSPC)
        );
        let slots = calls.slots.try_acquire_many(MAX_RUNNING as u32).unwrap();
        assert_eq!(
            calls.command(&vfs, &view, call, Command::RunExt(1)).await,
            Ok(ACK_ID)
        );
        drop(slots);
        assert_eq!(
            calls.command(&vfs, &view, call, Command::Run(1)).await,
            Ok(ACK_ID)
        );
        assert_eq!(
            calls.command(&vfs, &view, call, Command::Wait(0)).await,
            Ok(ACK_ID)
        );
        let result = calls
            .command(&vfs, &view, call, Command::Result)
            .await
            .unwrap();
        assert_eq!(
            calls
                .result(result, true, |packet| packet.read(0, 8192))
                .unwrap(),
            b"\x02\x00\x00\x00{\"error\":{\"message\":\"mount busy; call not started\"}}"
        );
        assert_eq!(calls.command(&vfs, &view, next, input()).await, Ok(ACK_ID));
        assert_eq!(calls.close(call), Ok(ACK_ID));
        assert_eq!(calls.result(result, true, Packet::size), Err(NFS3ERR_STALE));
        calls.shutdown();
        assert_eq!(calls.check_dir(next), Err(NFS3ERR_STALE));
        sessions.shutdown().await.unwrap();
    }
}
