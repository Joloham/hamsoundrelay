//! Single-instance lock and activation routing over a Linux abstract Unix socket.
//!
//! The socket lives at `\0ham-sound-relay-<euid>`. Abstract sockets are scoped to the
//! network namespace, so native and Flatpak builds (which share the host network
//! namespace) see the same lock. The kernel releases it automatically if the process
//! crashes or is killed.

use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc;

const MAX_SOCKET_NAME_BYTES: usize = 100;
const MAX_REQUEST_BYTES: usize = 4096;
const MAX_RESPONSE_BYTES: usize = 4096;

const SOL_SOCKET: i32 = 1;
const SO_PEERCRED: i32 = 17;

#[repr(C)]
struct Ucred {
    pid: i32,
    uid: u32,
    gid: u32,
}

unsafe extern "C" {
    fn geteuid() -> u32;
    fn getsockopt(
        fd: i32,
        level: i32,
        optname: i32,
        optval: *mut core::ffi::c_void,
        optlen: *mut u32,
    ) -> i32;
}

fn current_euid() -> u32 {
    unsafe { geteuid() }
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = Ucred { pid: 0, uid: u32::MAX, gid: 0 };
    let mut len = std::mem::size_of::<Ucred>() as u32;
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            SOL_SOCKET,
            SO_PEERCRED,
            (&mut cred as *mut Ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) < std::mem::size_of::<Ucred>() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated peer credentials"));
    }
    Ok(cred.uid)
}

fn uid_allowed(peer_uid: u32, our_uid: u32) -> bool {
    peer_uid == our_uid
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstanceState {
    Starting,
    GuiReady,
    HeadlessReady,
    ShuttingDown,
}

impl InstanceState {
    pub fn as_str(self) -> &'static str {
        match self {
            InstanceState::Starting => "starting",
            InstanceState::GuiReady => "gui:ready",
            InstanceState::HeadlessReady => "headless:ready",
            InstanceState::ShuttingDown => "shutting-down",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "starting" => Some(InstanceState::Starting),
            "gui:ready" => Some(InstanceState::GuiReady),
            "headless:ready" => Some(InstanceState::HeadlessReady),
            "shutting-down" => Some(InstanceState::ShuttingDown),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Activation {
    #[allow(dead_code)]
    pub token: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Request {
    cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Response {
    ok: bool,
    state: String,
    #[serde(default)]
    accepted: bool,
}

#[derive(Clone, Debug)]
pub struct PresentReply {
    pub state: InstanceState,
    pub accepted: bool,
}

struct Inner {
    state: Mutex<InstanceState>,
    stop: AtomicBool,
    activation_tx: mpsc::UnboundedSender<Activation>,
}

impl Inner {
    fn state(&self) -> InstanceState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_state(&self, state: InstanceState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
}

/// Cloneable control handle used by the core/UI to publish lifecycle state.
#[derive(Clone)]
pub struct InstanceControl {
    inner: Arc<Inner>,
}

impl InstanceControl {
    #[allow(dead_code)]
    pub fn mark_gui_ready(&self) {
        self.inner.set_state(InstanceState::GuiReady);
    }

    pub fn mark_headless_ready(&self) {
        self.inner.set_state(InstanceState::HeadlessReady);
    }

    pub fn mark_shutting_down(&self) {
        self.inner.set_state(InstanceState::ShuttingDown);
    }
}

/// Held for the lifetime of the primary instance; dropping it releases the lock.
pub struct InstanceLock {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
    activation_rx: Option<mpsc::UnboundedReceiver<Activation>>,
}

impl InstanceLock {
    pub fn control(&self) -> InstanceControl {
        InstanceControl { inner: self.inner.clone() }
    }

    pub fn take_activation_rx(&mut self) -> mpsc::UnboundedReceiver<Activation> {
        self.activation_rx.take().expect("activation receiver already taken")
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        self.inner.set_state(InstanceState::ShuttingDown);
        self.inner.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub enum AcquireOutcome {
    Acquired(InstanceLock),
    InUse(InstanceState),
}

/// Linux abstract socket name shared by native and Flatpak builds.
pub fn socket_name() -> String {
    if let Ok(name) = std::env::var("HAM_SOUND_RELAY_SOCKET") {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    format!("ham-sound-relay-{}", current_euid())
}

pub fn activation_token_from_env() -> Option<String> {
    for key in ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > MAX_SOCKET_NAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid instance socket name"));
    }
    Ok(())
}

pub fn acquire_with_name(name: &str) -> io::Result<AcquireOutcome> {
    validate_name(name)?;
    let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
    for attempt in 0..10 {
        match UnixListener::bind_addr(&addr) {
            Ok(listener) => {
                listener.set_nonblocking(true)?;
                let (activation_tx, activation_rx) = mpsc::unbounded_channel();
                let inner = Arc::new(Inner {
                    state: Mutex::new(InstanceState::Starting),
                    stop: AtomicBool::new(false),
                    activation_tx,
                });
                let thread_inner = inner.clone();
                let thread = std::thread::Builder::new()
                    .name("instance-socket".into())
                    .spawn(move || listener_loop(listener, thread_inner))
                    .map_err(io::Error::other)?;
                return Ok(AcquireOutcome::Acquired(InstanceLock {
                    inner,
                    thread: Some(thread),
                    activation_rx: Some(activation_rx),
                }));
            }
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                match query_state(name) {
                    Ok(state) => return Ok(AcquireOutcome::InUse(state)),
                    Err(e2)
                        if matches!(
                            e2.kind(),
                            io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::NotFound
                                | io::ErrorKind::UnexpectedEof
                        ) =>
                    {
                        // The previous instance exited between bind and probe.
                        if attempt == 9 {
                            return Err(e);
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(e2) => return Err(e2),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AddrInUse, "could not acquire instance lock"))
}

fn connect(name: &str) -> io::Result<UnixStream> {
    validate_name(name)?;
    let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
    let stream = UnixStream::connect_addr(&addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(stream)
}

fn request(name: &str, req: &Request) -> io::Result<Response> {
    let mut stream = connect(name)?;
    let mut body = serde_json::to_vec(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    body.push(b'\n');
    stream.write_all(&body)?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    {
        let mut limited = (&mut reader).take((MAX_RESPONSE_BYTES + 1) as u64);
        limited.read_line(&mut line)?;
    }
    if line.is_empty() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty reply from instance"));
    }
    if line.len() > MAX_RESPONSE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "reply from instance is too large"));
    }
    let resp: Response = serde_json::from_str(line.trim_end())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if !resp.ok {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "instance rejected request"));
    }
    Ok(resp)
}

fn parse_state(raw: &str) -> io::Result<InstanceState> {
    InstanceState::parse(raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown instance state"))
}

pub fn query_state(name: &str) -> io::Result<InstanceState> {
    let resp = request(name, &Request { cmd: "status".into(), token: None })?;
    parse_state(&resp.state)
}

pub fn request_present(name: &str, token: Option<&str>) -> io::Result<PresentReply> {
    let token = token.map(str::to_string).filter(|t| !t.is_empty());
    let resp = request(name, &Request { cmd: "present".into(), token })?;
    Ok(PresentReply { state: parse_state(&resp.state)?, accepted: resp.accepted })
}

fn listener_loop(listener: UnixListener, inner: Arc<Inner>) {
    while !inner.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => {
                if let Err(e) = handle_client(stream, &inner) {
                    tracing::debug!("instance client handling failed: {e}");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                tracing::warn!("instance socket accept failed: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn handle_client(stream: UnixStream, inner: &Inner) -> io::Result<()> {
    let peer = peer_uid(&stream)?;
    if !uid_allowed(peer, current_euid()) {
        // Another user's process must never be able to inspect or clean up our state.
        return Ok(());
    }
    stream.set_read_timeout(Some(Duration::from_millis(750)))?;
    stream.set_write_timeout(Some(Duration::from_millis(750)))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    {
        let mut limited = (&mut reader).take((MAX_REQUEST_BYTES + 1) as u64);
        let _ = limited.read_line(&mut line);
    }
    if line.is_empty() || line.len() > MAX_REQUEST_BYTES {
        return Ok(());
    }

    let state = inner.state();
    let response = match serde_json::from_str::<Request>(line.trim_end()) {
        Ok(req) if req.cmd == "status" => {
            Response { ok: true, state: state.as_str().into(), accepted: false }
        }
        Ok(req) if req.cmd == "present" => {
            let accepted = if state == InstanceState::GuiReady {
                let token = req.token.filter(|t| !t.is_empty());
                inner.activation_tx.send(Activation { token }).is_ok()
            } else {
                false
            };
            Response { ok: true, state: state.as_str().into(), accepted }
        }
        _ => Response { ok: false, state: state.as_str().into(), accepted: false },
    };

    let mut out = serde_json::to_vec(&response)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    out.push(b'\n');
    reader.get_mut().write_all(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT: AtomicU64 = AtomicU64::new(1);

    fn unique_name(tag: &str) -> String {
        format!(
            "hsr-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn lock_is_exclusive_and_reports_states() {
        let name = unique_name("states");
        let mut lock = match acquire_with_name(&name).unwrap() {
            AcquireOutcome::Acquired(l) => l,
            AcquireOutcome::InUse(_) => panic!("fresh socket should be free"),
        };
        assert!(matches!(acquire_with_name(&name).unwrap(), AcquireOutcome::InUse(InstanceState::Starting)));
        let control = lock.control();
        control.mark_gui_ready();
        assert_eq!(query_state(&name).unwrap(), InstanceState::GuiReady);

        let mut rx = lock.take_activation_rx();
        let reply = request_present(&name, Some("token-123")).unwrap();
        assert!(reply.accepted);
        assert_eq!(reply.state, InstanceState::GuiReady);
        let activation = rx.try_recv().expect("activation delivered");
        assert_eq!(activation.token.as_deref(), Some("token-123"));

        control.mark_shutting_down();
        let reply = request_present(&name, None).unwrap();
        assert!(!reply.accepted);
        assert_eq!(reply.state, InstanceState::ShuttingDown);

        drop(lock);
        let again = match acquire_with_name(&name).unwrap() {
            AcquireOutcome::Acquired(l) => l,
            AcquireOutcome::InUse(s) => panic!("lock should be free after drop, got {s:?}"),
        };
        again.control().mark_headless_ready();
        assert_eq!(query_state(&name).unwrap(), InstanceState::HeadlessReady);
        assert!(!request_present(&name, None).unwrap().accepted);
    }

    #[test]
    fn peer_credentials_match_current_uid() {
        let (a, b) = UnixStream::pair().unwrap();
        let uid = peer_uid(&b).unwrap();
        assert_eq!(uid, current_euid());
        assert!(uid_allowed(uid, current_euid()));
        assert!(!uid_allowed(uid.wrapping_add(1), current_euid()));
        drop(a);
    }

    #[test]
    fn socket_name_rejects_too_long_names() {
        let long = "x".repeat(MAX_SOCKET_NAME_BYTES + 1);
        let err = match acquire_with_name(&long) {
            Ok(_) => panic!("long socket name should be rejected"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn state_round_trips() {
        for state in [
            InstanceState::Starting,
            InstanceState::GuiReady,
            InstanceState::HeadlessReady,
            InstanceState::ShuttingDown,
        ] {
            assert_eq!(InstanceState::parse(state.as_str()), Some(state));
        }
        assert_eq!(InstanceState::parse("nope"), None);
    }
}
