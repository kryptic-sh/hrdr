//! Authenticated local session messaging, independent of the agent and frontend.
mod protocol;
#[cfg(test)]
mod tests;

use crate::{PeerIdentity, PeerMessage, Steer};
use hrdr_tools::local_ipc::{Connection, Listener, Registration, SessionDescriptor, UserDirectory};
use protocol::{DEADLINE, Hello, Payload, Reply, Request, SessionRef, VERSION};
pub use protocol::{MAX_MESSAGE_BYTES, SendStatus};
use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep, timeout},
};

pub const MAX_INBOX_MESSAGES: usize = 128;
pub const MAX_INBOX_BYTES: usize = 1024 * 1024;
const MAX_WORKERS: usize = 16;
const MAX_PROBES: usize = 64;
/// Probes in flight at once during discovery. Bounds the connections it opens
/// while keeping a full directory's worst case to a few protocol deadlines.
const PROBE_CONCURRENCY: usize = 8;
/// Pause before a failed probe's single retry: long enough for a briefly
/// starved peer to reach its accept loop.
const PROBE_RETRY_DELAY: Duration = Duration::from_millis(200);
/// How long a discovery-directory operation retries a contended lock. Longer
/// than the wire [`DEADLINE`]: a peer holds the lock across an fsync, which a
/// loaded disk can stretch well past it.
const DIRECTORY_DEADLINE: Duration = Duration::from_secs(10);
/// How long a message exchange may take, on both ends: the wire [`DEADLINE`]
/// plus the receiver's [`DIRECTORY_DEADLINE`] wait for the directory while it
/// verifies the sender. A shorter bound would cut the exchange off while that
/// wait is still allowed to run, and the sender would see a dropped pipe.
const MESSAGE_DEADLINE: Duration = DEADLINE.saturating_add(DIRECTORY_DEADLINE);
/// How many connection events [`Messaging::connections`] keeps, newest last.
const RECENT_CONNECTIONS: usize = 16;

struct State {
    descriptor: SessionDescriptor,
    open: bool,
    /// The accept error that stopped the server, when one did rather than a close.
    stopped_by: Option<String>,
    /// The most recent connection events, oldest first: each accept, and how
    /// each connection ended while the runtime served, answered or not.
    connections: VecDeque<String>,
    inbox: VecDeque<PeerMessage>,
    bytes: usize,
}
struct Shared {
    state: Mutex<State>,
    notify: Notify,
    #[cfg(test)]
    worker_exit: Mutex<Option<Arc<tests::WorkerExit>>>,
}
struct Refresh {
    session_id: String,
    name: String,
    cwd: String,
    reply: oneshot::Sender<io::Result<()>>,
}

/// What [`Messaging::discover_detailed`] found: the sessions that answered a
/// probe, and the registered ones that did not, with why.
#[derive(Debug, Default)]
pub struct Discovery {
    pub live: Vec<SessionDescriptor>,
    pub unreachable: Vec<(SessionDescriptor, String)>,
}

/// Owns listener lifetime. Explicitly close and drain pending messages before drop
/// when the frontend must report cancellation. Drop aborts all transport workers.
pub struct Messaging {
    directory: Arc<UserDirectory>,
    shared: Arc<Shared>,
    refresh: mpsc::Sender<Refresh>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Messaging {
    pub async fn start(
        directory: UserDirectory,
        session_id: String,
        name: String,
        cwd: String,
    ) -> io::Result<Self> {
        let listener = retry(|| Listener::bind(&directory)).await?;
        let descriptor = SessionDescriptor {
            endpoint: listener.endpoint().clone(),
            session_id,
            session_name: name,
            working_directory: cwd,
        };
        let registration = retry(|| Registration::publish(&listener, descriptor.clone())).await?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                descriptor,
                open: true,
                stopped_by: None,
                connections: VecDeque::new(),
                inbox: VecDeque::new(),
                bytes: 0,
            }),
            notify: Notify::new(),
            #[cfg(test)]
            worker_exit: Mutex::new(None),
        });
        let directory = Arc::new(directory);
        let (refresh, commands) = mpsc::channel(1);
        let (shutdown, stopping) = oneshot::channel();
        let task = tokio::spawn(serve(
            listener,
            registration,
            commands,
            stopping,
            directory.clone(),
            shared.clone(),
        ));
        Ok(Self {
            directory,
            shared,
            refresh,
            shutdown: Mutex::new(Some(shutdown)),
            task: Mutex::new(Some(task)),
        })
    }

    /// Internal endpoint-bearing selection; do not serialize this into model tools.
    pub fn descriptor(&self) -> SessionDescriptor {
        self.shared.state.lock().unwrap().descriptor.clone()
    }

    /// Republish this session under a new id, name and working directory. The
    /// endpoint, and with it the inbox, stays: a frontend renames a registration
    /// when its session gets an id, and rotates it (a new [`Self::start`]) only
    /// when the conversation itself is replaced.
    pub async fn refresh(&self, session_id: String, name: String, cwd: String) -> io::Result<()> {
        let (reply, result) = oneshot::channel();
        self.refresh
            .send(Refresh {
                session_id,
                name,
                cwd,
                reply,
            })
            .await
            .map_err(|_| closed())?;
        result.await.map_err(|_| closed())?
    }

    /// Only kernel-authenticated live probes are returned. At most
    /// [`PROBE_CONCURRENCY`] probes run at once, so discovery opens a bounded
    /// number of connections rather than one per registry candidate.
    ///
    /// A candidate whose probe fails twice — unreachable, or a session speaking
    /// another protocol version — is left out rather than failing the whole scan:
    /// one incompatible session must not hide every other one. The retry keeps a
    /// live session that was momentarily too loaded to answer in the list.
    pub async fn discover(&self) -> io::Result<Vec<SessionDescriptor>> {
        Ok(self.discover_detailed().await?.live)
    }

    /// [`Self::discover`], keeping the candidates it left out and why: the
    /// status a probe was answered with, or the error it failed with. A session
    /// that is registered but cannot be reached is otherwise indistinguishable
    /// from one that is not there at all.
    pub async fn discover_detailed(&self) -> io::Result<Discovery> {
        use futures_util::StreamExt;

        let candidates = retry(|| self.directory.list_candidates()).await?;
        if candidates.len() > MAX_PROBES {
            return Err(io::Error::other(
                "messaging discovery probe budget exceeded",
            ));
        }
        let probes = futures_util::stream::iter(candidates)
            .map(|candidate| async move {
                // Retried once on an error AND on `Unavailable`: `exchange`
                // reports a connect that failed as unavailable (refused, reset,
                // not found) as that status, not as an error, so a live session
                // missing one connect would otherwise drop out on its first try.
                let probe = match exchange(&self.directory, &candidate, Payload::Probe).await {
                    Err(_) | Ok((SendStatus::Unavailable, _)) => {
                        sleep(PROBE_RETRY_DELAY).await;
                        exchange(&self.directory, &candidate, Payload::Probe).await
                    }
                    probe => probe,
                };
                (candidate, probe)
            })
            .buffered(PROBE_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let mut discovery = Discovery::default();
        for (candidate, probe) in probes {
            match probe {
                Ok((SendStatus::Accepted, descriptor)) => discovery.live.push(descriptor),
                Ok((status, _)) => discovery
                    .unreachable
                    .push((candidate, format!("answered {status:?}"))),
                Err(error) => discovery.unreachable.push((candidate, error.to_string())),
            }
        }
        Ok(discovery)
    }

    pub async fn send(&self, target: &SessionDescriptor, text: String) -> io::Result<SendStatus> {
        if text.len() > MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "peer message exceeds byte limit",
            ));
        }
        let sender = {
            let state = self.shared.state.lock().unwrap();
            if !state.open {
                return Ok(SendStatus::Unavailable);
            }
            SessionRef::from(&state.descriptor)
        };
        // Once payload IO starts, even a disconnect can mean the receiver accepted
        // it. Preserve that error rather than claiming delivery failed safely.
        exchange(&self.directory, target, Payload::Message { sender, text })
            .await
            .map(|(status, _)| status)
    }

    /// Removing a message releases its byte and count budget, not wakeup polling.
    pub fn dequeue(&self) -> Option<Steer> {
        let mut state = self.shared.state.lock().unwrap();
        let message = state.inbox.pop_front()?;
        state.bytes -= message_bytes(&message);
        Some(Steer::peer(message))
    }

    /// Single frontend consumer. Register before inspecting the queue so arrival
    /// between the idle check and awaiting cannot be lost.
    pub async fn wait(&self) {
        let notified = self.shared.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let state = self.shared.state.lock().unwrap();
            if !state.inbox.is_empty() || !state.open {
                return;
            }
        }
        notified.await;
    }

    /// Messages accepted but not yet dequeued.
    pub fn pending(&self) -> usize {
        self.shared.state.lock().unwrap().inbox.len()
    }

    /// The accepted-but-undelivered inbox, oldest first, as peer steers.
    ///
    /// Read without dequeuing: the caller is a handoff that is about to exit and
    /// needs a durable copy. The sender was already told `Accepted`, so a
    /// message carried here is delivered at least once — a sender that retries
    /// can produce a duplicate, which is the accepted trade for never losing
    /// one.
    pub fn pending_steers(&self) -> Vec<Steer> {
        let state = self.shared.state.lock().unwrap();
        state.inbox.iter().cloned().map(Steer::peer).collect()
    }

    /// Whether the runtime still admits messages.
    pub fn is_open(&self) -> bool {
        self.shared.state.lock().unwrap().open
    }

    /// Why the runtime stopped serving, when an accept error stopped it rather
    /// than a close. A server that stops this way also leaves discovery — its
    /// lease is released, so the next listing reaps its record — and nothing
    /// else would say why the session became unreachable.
    pub fn stopped_by(&self) -> Option<String> {
        self.shared.state.lock().unwrap().stopped_by.clone()
    }

    /// The last [`RECENT_CONNECTIONS`] connection events, oldest first, each
    /// stamped with the milliseconds since the runtime started: every accept
    /// with its peer's pid, and how each connection ended while the runtime
    /// served — what it was answered, or the step it failed at and why. The
    /// serve loop carries on after a failed connection (one peer's failure, not
    /// the server's), so a session can be open and serving while a peer's
    /// probes fail; this says what this side saw of them, including the
    /// connections it answered. Connections still open when the runtime stops
    /// are cancelled unrecorded.
    pub fn connections(&self) -> Vec<String> {
        let state = self.shared.state.lock().unwrap();
        state.connections.iter().cloned().collect()
    }

    /// Resolve on the next arrival or close, without inspecting the inbox — for a
    /// consumer that dequeues elsewhere and only needs waking. An arrival with no
    /// waiter is kept for the next call, so none is lost between calls. Shares
    /// [`Self::wait`]'s wakeups: use one or the other.
    pub async fn arrival(&self) {
        self.shared.notify.notified().await;
    }

    /// Refuse admission atomically and return the pending cancellation count.
    /// Pending typed messages remain available through dequeue after closing.
    pub async fn close(&self) -> usize {
        let pending = {
            let mut state = self.shared.state.lock().unwrap();
            state.open = false;
            state.inbox.len()
        };
        self.shared.notify.notify_one();
        if let Some(shutdown) = self.shutdown.lock().unwrap().take() {
            let _ = shutdown.send(());
        }
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        pending
    }
}

impl Drop for Messaging {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().open = false;
        self.shared.notify.notify_one();
        if let Some(task) = self.task.lock().unwrap().as_ref() {
            task.abort();
        }
    }
}

async fn serve(
    mut listener: Listener,
    mut registration: Registration,
    mut commands: mpsc::Receiver<Refresh>,
    mut stopping: oneshot::Receiver<()>,
    directory: Arc<UserDirectory>,
    shared: Arc<Shared>,
) {
    let mut workers = JoinSet::new();
    // Each worker's peer, kept outside the task so a worker that panicked is
    // still named.
    let mut peers = HashMap::new();
    let started = Instant::now();
    let record = |event: String| {
        let mut state = shared.state.lock().unwrap();
        if state.connections.len() == RECENT_CONNECTIONS {
            state.connections.pop_front();
        }
        let ms = started.elapsed().as_millis();
        state.connections.push_back(format!("{ms}ms {event}"));
    };
    loop {
        tokio::select! {
            _ = &mut stopping => break,
            Some(command) = commands.recv() => {
                let mut descriptor = shared.state.lock().unwrap().descriptor.clone();
                descriptor.session_id = command.session_id;
                descriptor.session_name = command.name;
                descriptor.working_directory = command.cwd;
                let result = retry(|| registration.refresh(&listener, descriptor.clone())).await;
                if result.is_ok() { shared.state.lock().unwrap().descriptor = descriptor; }
                let _ = command.reply.send(result);
            }
            Some(joined) = workers.join_next_with_id(), if !workers.is_empty() => {
                let id = joined.as_ref().map_or_else(|error| error.id(), |(id, _)| *id);
                let pid = peers.remove(&id).map_or_else(|| "unknown".into(), |pid: u32| pid.to_string());
                record(match joined {
                    Ok((_, Ok(Ok(answered)))) => format!("pid {pid}: answered {answered}"),
                    Ok((_, Ok(Err(error)))) => format!("pid {pid}: connection failed: {error}"),
                    Ok((_, Err(_))) => format!("pid {pid}: connection timed out"),
                    Err(error) => format!("pid {pid}: connection worker ended: {error}"),
                });
            }
            accepted = listener.accept(DEADLINE), if workers.len() < MAX_WORKERS => {
                match accepted {
                    Ok(connection) => {
                        let pid = connection.peer_pid();
                        record(format!("pid {pid}: accepted"));
                        let directory = directory.clone();
                        let shared = shared.clone();
                        let worker = workers.spawn(async move {
                            #[cfg(test)]
                            let _exit = tests::WorkerExitGuard(shared.worker_exit.lock().unwrap().clone());
                            timeout(MESSAGE_DEADLINE, receive(connection, &directory, &shared)).await
                        });
                        peers.insert(worker.id(), pid);
                    }
                    Err(error) if unavailable(&error) => {
                        // An idle accept times out every DEADLINE; that is no event.
                        if error.kind() != io::ErrorKind::TimedOut {
                            record(format!("accept failed: {error}"));
                        }
                    },
                    Err(error) => {
                        shared.state.lock().unwrap().stopped_by = Some(error.to_string());
                        break;
                    }
                }
            }
        }
    }
    shared.state.lock().unwrap().open = false;
    shared.notify.notify_one();
    workers.abort_all();
    while workers.join_next().await.is_some() {}
}

/// Serve one connection, returning what it was answered: the request's kind
/// and the status sent back. An error names the step it failed at — the
/// greeting, the request, or, once the request is read, its kind.
async fn receive(
    mut connection: Connection,
    directory: &UserDirectory,
    shared: &Shared,
) -> io::Result<String> {
    let descriptor = shared.state.lock().unwrap().descriptor.clone();
    protocol::write(
        &mut connection,
        &Hello {
            version: VERSION,
            descriptor: descriptor.clone(),
        },
    )
    .await
    .map_err(|error| at_step("writing the greeting", error))?;
    let request: Request = protocol::read(&mut connection)
        .await
        .map_err(|error| at_step("reading the request", error))?;
    protocol::version(request.version).map_err(|error| at_step("reading the request", error))?;
    let kind = match request.payload {
        Payload::Probe => "probe",
        Payload::Message { .. } => "message",
    };
    answer(&mut connection, request, &descriptor, directory, shared)
        .await
        .map(|status| format!("{kind} with {status:?}"))
        .map_err(|error| at_step(kind, error))
}

/// Act on `request` and send its reply, returning the status sent.
async fn answer(
    connection: &mut Connection,
    request: Request,
    descriptor: &SessionDescriptor,
    directory: &UserDirectory,
    shared: &Shared,
) -> io::Result<SendStatus> {
    let status = if !request.receiver.matches(descriptor) {
        SendStatus::SessionChanged
    } else {
        match request.payload {
            Payload::Probe => {
                if shared.state.lock().unwrap().open {
                    SendStatus::Accepted
                } else {
                    SendStatus::Unavailable
                }
            }
            Payload::Message { sender, text } => {
                if text.len() > MAX_MESSAGE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "peer message exceeds byte limit",
                    ));
                }
                let candidates = retry(|| directory.list_candidates()).await?;
                let sender = candidates
                    .into_iter()
                    .find(|candidate| {
                        sender.matches(candidate)
                            && candidate.endpoint.pid() == connection.peer_pid()
                    })
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::PermissionDenied, "unregistered peer sender")
                    })?;
                let message = PeerMessage {
                    sender: PeerIdentity {
                        session_id: sender.session_id,
                        session_name: sender.session_name,
                        cwd: sender.working_directory,
                        agent: "main".into(),
                    },
                    body: text,
                };
                let mut state = shared.state.lock().unwrap();
                if !state.open {
                    SendStatus::Unavailable
                } else if state.inbox.len() >= MAX_INBOX_MESSAGES
                    || state.bytes + message_bytes(&message) > MAX_INBOX_BYTES
                {
                    SendStatus::QueueFull
                } else {
                    state.bytes += message_bytes(&message);
                    state.inbox.push_back(message);
                    shared.notify.notify_one();
                    SendStatus::Accepted
                }
            }
        }
    };
    protocol::write(
        connection,
        &Reply {
            version: VERSION,
            status,
        },
    )
    .await?;
    Ok(status)
}

async fn exchange(
    directory: &UserDirectory,
    target: &SessionDescriptor,
    payload: Payload,
) -> io::Result<(SendStatus, SessionDescriptor)> {
    // A probe's reply is immediate; a message's waits on the receiver checking
    // the sender against the directory.
    let reply_deadline = match payload {
        Payload::Probe => DEADLINE,
        Payload::Message { .. } => MESSAGE_DEADLINE,
    };
    timeout(DEADLINE.saturating_add(reply_deadline), async {
        let mut connection = match Connection::connect(directory, &target.endpoint, DEADLINE).await
        {
            Ok(connection) => connection,
            Err(error) if unavailable(&error) => {
                return Ok((SendStatus::Unavailable, target.clone()));
            }
            Err(error) => return Err(at_step("connecting", error)),
        };
        let hello: Hello = protocol::read(&mut connection)
            .await
            .map_err(|error| at_step("reading the greeting", error))?;
        protocol::version(hello.version)?;
        if !SessionRef::from(target).matches(&hello.descriptor) {
            return Ok((SendStatus::SessionChanged, hello.descriptor));
        }
        protocol::write(
            &mut connection,
            &Request {
                version: VERSION,
                receiver: SessionRef::from(target),
                payload,
            },
        )
        .await
        .map_err(|error| at_step("sending the request", error))?;
        let reply: Reply = protocol::read_within(&mut connection, reply_deadline)
            .await
            .map_err(|error| at_step("reading the reply", error))?;
        protocol::version(reply.version)?;
        Ok((reply.status, hello.descriptor))
    })
    .await?
}

/// `error` prefixed with the step of an exchange it failed at, its kind kept
/// for the callers that branch on it. A peer that "did not answer" is otherwise
/// one bare OS error, with no telling which side hung up when.
fn at_step(step: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{step}: {error}"))
}

async fn retry<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let end = Instant::now() + DIRECTORY_DEADLINE;
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                sleep(Duration::from_millis(5)).await
            }
            result => return result,
        }
    }
}
fn unavailable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
    )
}
fn message_bytes(message: &PeerMessage) -> usize {
    message.body.len()
        + message.sender.session_id.len()
        + message.sender.session_name.len()
        + message.sender.cwd.len()
        + message.sender.agent.len()
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "messaging runtime closed")
}
