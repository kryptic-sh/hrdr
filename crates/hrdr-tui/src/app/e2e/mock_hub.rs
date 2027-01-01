//! The mock remote-control hub a session connects to, and the waits on it.

use super::*;

/// Loopback Noise IK mock hub used by the remote-control hub command tests.
///
/// The test asks it to send signed commands and reads the session's
/// acknowledgements and streamed events back, without any HTTP server.
pub(super) struct TestHub {
    addr: std::net::SocketAddr,
    public_key: String,
    noise_public_key: String,
    fingerprint: String,
    cmd_tx: mpsc::UnboundedSender<(String, Option<String>, hrdr_agent::hub::HubCommand)>,
    pub(super) ack_rx: mpsc::UnboundedReceiver<(String, bool, Option<String>)>,
    pub(super) event_rx: mpsc::UnboundedReceiver<hrdr_agent::hub::HubEventUpload>,
    pub(super) registrations_rx:
        tokio::sync::watch::Receiver<Vec<hrdr_agent::hub::HubSessionRegistration>>,
    /// Flips to `true` when the client's connection closes (its reader hits EOF).
    connection_closed_rx: tokio::sync::watch::Receiver<bool>,
    /// Asks the mock hub to drop the current link, the way a hub restart would.
    drop_link_tx: mpsc::UnboundedSender<()>,
    next_id: u32,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestHub {
    pub(super) async fn start() -> Self {
        use hrdr_agent::hub::{
            HubFrame,
            SignedHubCommand,
            noise_accept_node,
            read_hub_frame,
            write_hub_frame,
        };
        use hrdr_agent::messaging::identity::{
            InstallKey,
            unix_now_secs,
        };
        use std::time::Duration;

        let key = InstallKey::generate();
        let public_key = key.public_key_b64();
        let noise_public_key = key.noise_keypair().public_key_b64();
        let fingerprint = key.fingerprint();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cmd_tx, mut cmd_rx) =
            mpsc::unbounded_channel::<(String, Option<String>, hrdr_agent::hub::HubCommand)>();
        let (ack_tx, ack_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (registrations_tx, registrations_rx) =
            tokio::sync::watch::channel::<Vec<hrdr_agent::hub::HubSessionRegistration>>(Vec::new());
        let (closed_tx, connection_closed_rx) = tokio::sync::watch::channel(false);
        let noise_keypair = key.noise_keypair();
        let task_registrations_rx = registrations_rx.clone();
        let (accept_tx, mut accept_rx) = mpsc::unbounded_channel::<()>();
        let (drop_link_tx, mut drop_link_rx) = mpsc::unbounded_channel::<()>();

        let task = tokio::spawn(async move {
            let mut reg_rx = task_registrations_rx;
            // A hub that keeps listening is a hub a link can come back to: after
            // a dropped link the client reconnects and is accepted here again.
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    break;
                };
                let Ok((stream, _)) =
                    noise_accept_node(sock, &noise_keypair, |_| true, Duration::from_secs(10))
                        .await
                else {
                    continue;
                };
                let (mut reader, mut writer) = stream.into_split();
                let registrations_tx = registrations_tx.clone();
                let ack_tx = ack_tx.clone();
                let event_tx = event_tx.clone();
                let closed_tx = closed_tx.clone();
                let accept_tx = accept_tx.clone();
                let reader_task = tokio::spawn(async move {
                    loop {
                        match read_hub_frame(&mut reader, Duration::from_secs(60)).await {
                            Ok(HubFrame::Register(reg)) => {
                                registrations_tx.send_modify(|list| list.push(reg));
                                let _ = accept_tx.send(());
                            }
                            Ok(HubFrame::CommandAck {
                                request_id,
                                ok,
                                error,
                            }) => {
                                let _ = ack_tx.send((request_id, ok, error));
                            }
                            Ok(HubFrame::Event(env)) => {
                                let _ = event_tx.send(env);
                            }
                            Ok(_) => {}
                            Err(_) => {
                                let _ = closed_tx.send(true);
                                break;
                            }
                        }
                    }
                });
                loop {
                    tokio::select! {
                        accept = accept_rx.recv() => {
                            if accept.is_none() {
                                reader_task.abort();
                                return;
                            }
                            if write_hub_frame(
                                &mut writer,
                                &HubFrame::RegisterAccepted,
                                Duration::from_secs(5),
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                        }
                        _ = drop_link_rx.recv() => {
                            break;
                        }
                        maybe_cmd = cmd_rx.recv() => {
                            let Some((request_id, session_override, command)) = maybe_cmd else {
                                reader_task.abort();
                                return;
                            };
                            let session = match session_override {
                                Some(session) => session,
                                None => loop {
                                    if let Some(session) = reg_rx
                                        .borrow()
                                        .last()
                                        .map(|reg| reg.session_id.clone())
                                    {
                                        break session;
                                    }
                                    if reg_rx.changed().await.is_err() {
                                        reader_task.abort();
                                        return;
                                    }
                                },
                            };
                            let signed = SignedHubCommand::new_signed(
                                &key,
                                request_id,
                                unix_now_secs(),
                                session,
                                command,
                            );
                            if write_hub_frame(
                                &mut writer,
                                &HubFrame::Command(signed),
                                Duration::from_secs(5),
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                // The link is gone (the client dropped it, a write failed, or a
                // test asked for a restart): close it and accept the next one.
                reader_task.abort();
                drop(writer);
            }
        });

        Self {
            addr,
            public_key,
            noise_public_key,
            fingerprint,
            cmd_tx,
            ack_rx,
            event_rx,
            registrations_rx,
            connection_closed_rx,
            drop_link_tx,
            next_id: 0,
            task,
        }
    }

    pub(super) fn config(&self, auto_connect: bool) -> hrdr_agent::HubConfig {
        hrdr_agent::HubConfig {
            addr: Some(self.addr.to_string()),
            public_key: Some(self.public_key.clone()),
            noise_public_key: Some(self.noise_public_key.clone()),
            fingerprint: Some(self.fingerprint.clone()),
            auto_connect,
            ..hrdr_agent::HubConfig::default()
        }
    }

    fn configure(&self, app: &mut App) {
        app.cfg.hub = self.config(false);
    }

    /// Sign the command with the newest registration, as the hub would for a
    /// command that names no address of its own.
    pub(super) fn send(&mut self, command: hrdr_agent::hub::HubCommand) -> String {
        self.next_id += 1;
        let request_id = format!("{:032x}", self.next_id);
        self.cmd_tx
            .send((request_id.clone(), None, command))
            .expect("hub command channel open");
        request_id
    }

    /// Sign the command for `session_id` specifically, whatever the newest
    /// registration says — for a prompt addressed to an id the hub knew
    /// earlier, or to a conversation that registered after a `/clear`.
    pub(super) fn send_for(
        &mut self,
        session_id: &str,
        command: hrdr_agent::hub::HubCommand,
    ) -> String {
        self.next_id += 1;
        let request_id = format!("{:032x}", self.next_id);
        self.cmd_tx
            .send((request_id.clone(), Some(session_id.to_string()), command))
            .expect("hub command channel open");
        request_id
    }

    pub(super) fn latest_registration(&self) -> Option<hrdr_agent::hub::HubSessionRegistration> {
        self.registrations_rx.borrow().last().cloned()
    }

    /// Every session id a registration has arrived under, in arrival order.
    pub(super) fn registration_ids(&self) -> Vec<String> {
        self.registrations_rx
            .borrow()
            .iter()
            .map(|reg| reg.session_id.clone())
            .collect()
    }

    pub(super) fn registration_count(&self) -> usize {
        self.registrations_rx.borrow().len()
    }

    pub(super) async fn wait_registration(
        &mut self,
        pred: impl Fn(&hrdr_agent::hub::HubSessionRegistration) -> bool,
    ) -> hrdr_agent::hub::HubSessionRegistration {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let found = self
                    .registrations_rx
                    .borrow()
                    .iter()
                    .rev()
                    .find(|reg| pred(reg))
                    .cloned();
                if let Some(reg) = found {
                    return reg;
                }
                if self.registrations_rx.changed().await.is_err() {
                    panic!("hub registration channel closed");
                }
            }
        })
        .await
        .expect("hub saw matching session registration")
    }

    pub(super) async fn wait_registered(&mut self) {
        let _ = self.wait_registration(|_| true).await;
    }

    pub(super) async fn wait_registration_count(&mut self, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if self.registration_count() >= count {
                    return;
                }
                if self.registrations_rx.changed().await.is_err() {
                    panic!("hub registration channel closed");
                }
            }
        })
        .await
        .expect("hub saw expected number of registrations");
    }

    /// Drop the current link the way a hub restart would: the client reconnects
    /// on its own and this mock accepts it again.
    pub(super) fn drop_link(&mut self) {
        let _ = self.drop_link_tx.send(());
    }

    /// Wait until the hub sees the client's connection close (its reader hits
    /// EOF), proving the link was actually dropped.
    pub(super) async fn wait_disconnected(&mut self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if *self.connection_closed_rx.borrow() {
                    return;
                }
                if self.connection_closed_rx.changed().await.is_err() {
                    panic!("hub connection-closed channel closed before the link closed");
                }
            }
        })
        .await
        .expect("hub saw the client connection close");
    }
}

/// Connect the session to the hub and read the status it says on every connect,
/// so that the next event is what the test does. Returns that status's note.
pub(super) async fn connect_to_test_hub(h: &mut Harness, hub: &mut TestHub) -> Option<String> {
    use hrdr_agent::hub::{
        HubConnectionStatus,
        HubEvent,
    };

    hub.configure(&mut h.app);
    h.submit("/remote-control on").await;
    assert!(h.app.hub_client.is_some(), "hub client started");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if h.app
                .hub_client
                .as_ref()
                .is_some_and(|client| client.status() == HubConnectionStatus::Connected)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hub client connected");
    hub.wait_registered().await;
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), hub.event_rx.recv())
        .await
        .expect("a status on connect")
        .expect("hub event channel open");
    match first.event {
        HubEvent::StatusUpdate { detail, .. } => detail,
        other => panic!("the first event is a status, not {other:?}"),
    }
}

/// Pump the TUI event loop until the hub receives the acknowledgement for
/// `request_id`, returning `(ok, error)`.
pub(super) async fn pump_until_hub_ack(
    h: &mut Harness,
    hub: &mut TestHub,
    request_id: &str,
) -> (bool, Option<String>) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            tokio::select! {
                msg = h.rx.recv() => {
                    let msg = msg.expect("turn channel open");
                    h.app.on_turn_msg(msg);
                }
                ack = hub.ack_rx.recv() => {
                    let (id, ok, error) = ack.expect("hub ack channel open");
                    if id == request_id {
                        return (ok, error);
                    }
                }
            }
        }
    })
    .await
    .expect("command acknowledged within timeout")
}

/// Wait for a hub event upload whose event matches `pred`, discarding
/// unrelated uploads.
pub(super) async fn wait_hub_event(
    hub: &mut TestHub,
    pred: impl Fn(&hrdr_agent::hub::HubEvent) -> bool,
) -> hrdr_agent::hub::HubEventUpload {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let upload = hub.event_rx.recv().await.expect("hub event channel open");
            if pred(&upload.event) {
                return upload;
            }
        }
    })
    .await
    .expect("expected hub event within timeout")
}

/// Every event uploaded to the hub through the next `TurnEnd`, which ends the
/// list.
pub(super) async fn uploads_through_turn_end(hub: &mut TestHub) -> Vec<hrdr_agent::hub::HubEvent> {
    let mut events = Vec::new();
    loop {
        let upload = tokio::time::timeout(std::time::Duration::from_secs(10), hub.event_rx.recv())
            .await
            .expect("hub uploads within timeout")
            .expect("hub event channel open");
        let done = matches!(upload.event, hrdr_agent::hub::HubEvent::TurnEnd { .. });
        events.push(upload.event);
        if done {
            return events;
        }
    }
}

pub(super) fn save_hub_test_session(base_url: &str, cwd: &str, name: &str) -> String {
    let saved = hrdr_app::SessionState {
        name: name.to_string(),
        cwd: cwd.to_string(),
        model: "local://test-model".parse().unwrap(),
        base_url: base_url.to_string(),
        messages: vec![
            hrdr_agent::Message::system("sys"),
            hrdr_agent::Message::user("earlier prompt"),
            hrdr_agent::Message::assistant("earlier reply"),
        ],
        transcript: vec![Entry::user("earlier prompt")],
        ..Default::default()
    };
    let outcome = hrdr_app::save_session(&saved, true).unwrap().unwrap();
    let id = outcome.id.clone();
    drop(outcome);
    id
}
