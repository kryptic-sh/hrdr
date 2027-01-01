use super::noise::NoiseStream;
use super::transfers::ForwardedTransferMap;
use super::*;
use crate::Steer;
use crate::messaging::Messaging;
use crate::messaging::attachments::OutgoingAttachment;
use crate::messaging::identity::{
    DEFAULT_CONTENT_TYPE,
    DEFAULT_SESSION_CERT_TTL_SECS,
    InstallKey,
    SessionKey,
    unix_now_secs,
};
use crate::messaging::protocol::{
    DEADLINE,
    MAX_MESSAGE_BYTES,
};
use crate::seam::{
    Address,
    AgentId,
    Envelope,
    Mailbox,
    Origin,
    Transport,
};
use ed25519_dalek::PUBLIC_KEY_LENGTH;
use hrdr_tools::local_ipc::UserDirectory;
use std::io;
use std::net::{
    IpAddr,
    Ipv4Addr,
};
use std::sync::{
    Arc,
    Mutex,
};
use std::time::{
    Duration,
    Instant,
};
use tokio::net::{
    TcpListener,
    TcpStream,
};

#[tokio::test]
async fn noise_ik_delivers_signed_envelope_including_full_64_kib_payload() {
    let server_key = Arc::new(InstallKey::generate());
    let client_key = Arc::new(InstallKey::generate());
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, Some("box-sender".into()));

    let mailbox = Mailbox::new();
    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "session-receiver".into(),
        "receiver".into(),
        "/srv/receiver".into(),
        Some("box-receiver".into()),
        server_key.clone(),
        Arc::new(Mutex::new(trust)),
        mailbox.clone(),
        None,
    )
    .await
    .unwrap();

    let transport = NetworkTransport::new(
        client_key.clone(),
        "session-sender".into(),
        "sender".into(),
        "/srv/sender".into(),
        Some("box-sender".into()),
    );
    let peer = RemotePeer {
        addr: listener.local_addr(),
        noise_public_key: listener.noise_public_key(),
        machine: Some("box-receiver".into()),
    };

    // Probe returns the live session descriptor over Noise IK.
    let (probe_status, sessions) = transport.probe(&peer, None).await.unwrap();
    assert_eq!(probe_status, SendStatus::Accepted);
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "session-receiver");
    assert_eq!(sessions[0].fingerprint, server_key.fingerprint());

    // Deliver a full 64 KiB (`MAX_MESSAGE_BYTES`) payload, which exceeds
    // `NOISE_CHUNK_MAX_BYTES` and exercises multi-chunk Noise framing.
    let full_body = "x".repeat(MAX_MESSAGE_BYTES);
    assert!(full_body.len() > NOISE_CHUNK_MAX_BYTES);
    let status = transport
        .send_text(&peer, "session-receiver", full_body.clone(), None)
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Accepted);

    let delivered = mailbox.try_recv().expect("message queued in mailbox");
    assert_eq!(delivered.body.sent, full_body);
    match delivered.from {
        Origin::Peer(identity, crate::PeerKind::MainToMain) => {
            assert_eq!(identity.session_id, "session-sender");
            assert_eq!(identity.session_name, "sender");
            assert_eq!(identity.cwd, "/srv/sender");
            assert_eq!(identity.agent, "main");
            assert_eq!(identity.machine.as_deref(), Some("box-sender"));
            assert_eq!(
                identity.fingerprint.as_deref(),
                Some(client_key.fingerprint().as_str())
            );
        }
        other => panic!("expected peer origin, got {other:?}"),
    }

    listener.close().await;
}

#[tokio::test]
async fn unpinned_or_wrong_static_key_is_refused_on_both_sides() {
    let server_key = Arc::new(InstallKey::generate());
    let trusted_client_key = Arc::new(InstallKey::generate());
    let rogue_client_key = Arc::new(InstallKey::generate());
    let wrong_server_key = Arc::new(InstallKey::generate());

    let mut trust = PeerTrust::new();
    trust.insert_install_key(&trusted_client_key, Some("trusted".into()));

    let mailbox = Mailbox::new();
    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "session-receiver".into(),
        "receiver".into(),
        "/srv/receiver".into(),
        None,
        server_key.clone(),
        Arc::new(Mutex::new(trust)),
        mailbox.clone(),
        None,
    )
    .await
    .unwrap();

    // 1. Responder refuses an unpinned initiator static key.
    let rogue_transport = NetworkTransport::new(
        rogue_client_key,
        "session-rogue".into(),
        "rogue".into(),
        "/tmp".into(),
        None,
    );
    let real_peer = RemotePeer {
        addr: listener.local_addr(),
        noise_public_key: listener.noise_public_key(),
        machine: None,
    };
    let err = rogue_transport
        .send_text(&real_peer, "session-receiver", "sneaky".into(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::PermissionDenied
        ),
        "unexpected error kind for unpinned initiator: {err:?}"
    );
    assert!(mailbox.is_empty());

    // 2. Initiator pinning the wrong responder static key fails the handshake.
    let trusted_transport = NetworkTransport::new(
        trusted_client_key,
        "session-trusted".into(),
        "trusted".into(),
        "/tmp".into(),
        None,
    );
    let wrong_pin = RemotePeer {
        addr: listener.local_addr(),
        noise_public_key: wrong_server_key.noise_keypair().public,
        machine: None,
    };
    let err = trusted_transport
        .send_text(&wrong_pin, "session-receiver", "hello".into(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::PermissionDenied
        ),
        "unexpected error kind for wrong responder pin: {err:?}"
    );
    assert!(mailbox.is_empty());

    listener.close().await;
}

#[tokio::test]
async fn tampered_or_unauthorized_signed_envelope_returns_unauthorized_without_polluting_dedupe() {
    let server_key = Arc::new(InstallKey::generate());
    let client_key = Arc::new(InstallKey::generate());
    let other_key = Arc::new(InstallKey::generate());

    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, Some("box-a".into()));

    let mailbox = Mailbox::new();
    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "session-receiver".into(),
        "receiver".into(),
        "/tmp".into(),
        None,
        server_key,
        Arc::new(Mutex::new(trust)),
        mailbox.clone(),
        None,
    )
    .await
    .unwrap();

    let transport = NetworkTransport::new(
        client_key.clone(),
        "session-sender".into(),
        "sender".into(),
        "/tmp".into(),
        Some("box-a".into()),
    );
    let peer = RemotePeer {
        addr: listener.local_addr(),
        noise_public_key: listener.noise_public_key(),
        machine: None,
    };

    let session_key = SessionKey::generate(
        &client_key,
        "session-sender",
        Some("box-a".into()),
        unix_now_secs(),
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let valid = session_key
        .sign_envelope_with_id(
            "req-tamper-1",
            "session-receiver",
            "main",
            DEFAULT_CONTENT_TYPE,
            "legitimate body",
        )
        .unwrap();

    // Tamper the body while keeping the same `request_id`.
    let mut tampered = valid.clone();
    tampered.body = "evil body".into();
    let status = transport
        .send_envelope(&peer, tampered, None)
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Unauthorized);
    assert!(mailbox.is_empty());

    // Envelope signed by a different install key over the valid Noise session is also refused.
    let other_session = SessionKey::generate(
        &other_key,
        "session-sender",
        None,
        unix_now_secs(),
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let wrong_signer = other_session
        .sign_envelope_with_id(
            "req-tamper-1",
            "session-receiver",
            "main",
            DEFAULT_CONTENT_TYPE,
            "wrong install key",
        )
        .unwrap();
    let status = transport
        .send_envelope(&peer, wrong_signer, None)
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Unauthorized);
    assert!(mailbox.is_empty());

    // Because the rejected attempts did not pollute `RequestDedupe`, the genuine
    // envelope with the same `request_id` is accepted and queued.
    let status = transport.send_envelope(&peer, valid, None).await.unwrap();
    assert_eq!(status, SendStatus::Accepted);
    let delivered = mailbox.try_recv().expect("genuine envelope queued");
    assert_eq!(delivered.body.sent, "legitimate body");

    listener.close().await;
}

#[tokio::test]
async fn duplicate_request_id_over_noise_ik_delivers_once() {
    let server_key = Arc::new(InstallKey::generate());
    let client_key = Arc::new(InstallKey::generate());
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, None);

    let mailbox = Mailbox::new();
    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "session-receiver".into(),
        "receiver".into(),
        "/tmp".into(),
        None,
        server_key,
        Arc::new(Mutex::new(trust)),
        mailbox.clone(),
        None,
    )
    .await
    .unwrap();

    let transport = NetworkTransport::new(
        client_key.clone(),
        "session-sender".into(),
        "sender".into(),
        "/tmp".into(),
        None,
    );
    let peer = RemotePeer {
        addr: listener.local_addr(),
        noise_public_key: listener.noise_public_key(),
        machine: None,
    };

    let session_key = SessionKey::generate(
        &client_key,
        "session-sender",
        None,
        unix_now_secs(),
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let envelope = session_key
        .sign_envelope_with_id(
            "req-dedupe-42",
            "session-receiver",
            "main",
            DEFAULT_CONTENT_TYPE,
            "deliver once",
        )
        .unwrap();

    assert_eq!(
        transport
            .send_envelope(&peer, envelope.clone(), None)
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(
        transport
            .send_envelope(&peer, envelope, None)
            .await
            .unwrap(),
        SendStatus::Accepted
    );

    assert_eq!(mailbox.len(), 1);
    assert_eq!(mailbox.try_recv().unwrap().body.sent, "deliver once");
    assert!(mailbox.try_recv().is_none());

    listener.close().await;
}

#[test]
fn loopback_token_store_enforces_single_use_ttl_and_port_ip_binding() {
    let start = Instant::now();
    let store = LoopbackTokenStore::new(2, Duration::from_secs(10));
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let other_ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));

    let tok = store.issue_at(4000, lo, start);
    // Wrong port and wrong client IP are refused without consuming the token.
    assert!(!store.verify_and_consume_at(&tok, 4001, lo, start + Duration::from_secs(1)));
    assert!(!store.verify_and_consume_at(&tok, 4000, other_ip, start + Duration::from_secs(1)));
    // Exact match succeeds once.
    assert!(store.verify_and_consume_at(&tok, 4000, lo, start + Duration::from_secs(2)));
    // Replay is immediately refused.
    assert!(!store.verify_and_consume_at(&tok, 4000, lo, start + Duration::from_secs(2)));

    // Expired token is refused.
    let expiring = store.issue_at(4000, lo, start);
    assert!(!store.verify_and_consume_at(&expiring, 4000, lo, start + Duration::from_secs(10)));

    // Capacity bound evicts the oldest token.
    let t1 = store.issue_at(4000, lo, start);
    let t2 = store.issue_at(4000, lo, start + Duration::from_secs(1));
    let t3 = store.issue_at(4000, lo, start + Duration::from_secs(2));
    assert_eq!(store.len(), 2);
    assert!(!store.verify_and_consume_at(&t1, 4000, lo, start + Duration::from_secs(3)));
    assert!(store.verify_and_consume_at(&t2, 4000, lo, start + Duration::from_secs(3)));
    assert!(store.verify_and_consume_at(&t3, 4000, lo, start + Duration::from_secs(3)));

    // Rapid issue+consume within TTL must not grow `order` unboundedly.
    for _ in 0..32 {
        let rapid = store.issue_at(4000, lo, start + Duration::from_secs(4));
        assert!(store.verify_and_consume_at(&rapid, 4000, lo, start + Duration::from_secs(4)));
    }
    assert!(store.inner.lock().unwrap().order.len() <= 4);
}

#[tokio::test]
async fn loopback_token_handshake_authenticates_tcp_and_never_appears_in_session_descriptor() {
    let root = hrdr_test_support::ipc_tempdir();
    let install_key = Arc::new(InstallKey::generate());
    let receiver_mailbox = Mailbox::new();
    let sender_mailbox = Mailbox::new();

    let receiver_ipc = Messaging::start_with_install_key(
        UserDirectory::open_in(root.path()).unwrap(),
        "session-receiver".into(),
        "receiver".into(),
        "/tmp/receiver".into(),
        receiver_mailbox.clone(),
        install_key.clone(),
    )
    .await
    .unwrap();
    let sender_ipc = Messaging::start_with_install_key(
        UserDirectory::open_in(root.path()).unwrap(),
        "session-sender".into(),
        "sender".into(),
        "/tmp/sender".into(),
        sender_mailbox,
        install_key.clone(),
    )
    .await
    .unwrap();

    let loopback_listener = NetworkListener::bind_loopback(
        "session-receiver".into(),
        "receiver".into(),
        "/tmp/receiver".into(),
        install_key.clone(),
        receiver_mailbox.clone(),
    )
    .await
    .unwrap();
    receiver_ipc.attach_loopback_listener(
        loopback_listener.local_addr().port(),
        loopback_listener.loopback_tokens().unwrap(),
    );

    let target_desc = receiver_ipc.descriptor();
    let grant = sender_ipc
        .request_loopback_token(&target_desc)
        .await
        .unwrap()
        .expect("loopback token grant from local_ipc");
    assert_eq!(grant.port, loopback_listener.local_addr().port());

    // Token must never appear in SessionDescriptor (or its serialized form) or grant Debug.
    let desc_json = serde_json::to_string(&target_desc).unwrap();
    assert!(!desc_json.contains(&grant.token));
    let discovered = sender_ipc.discover().await.unwrap();
    let discovered_json = serde_json::to_string(&discovered).unwrap();
    assert!(!discovered_json.contains(&grant.token));
    assert!(!format!("{grant:?}").contains(&grant.token));

    let transport = NetworkTransport::new(
        install_key.clone(),
        "session-sender".into(),
        "sender".into(),
        "/tmp/sender".into(),
        None,
    );
    let loopback_peer = RemotePeer {
        addr: loopback_listener.local_addr(),
        noise_public_key: loopback_listener.noise_public_key(),
        machine: None,
    };

    // Missing token is refused.
    assert_eq!(
        transport
            .send_text(&loopback_peer, "session-receiver", "no token".into(), None)
            .await
            .unwrap(),
        SendStatus::Unauthorized
    );
    assert!(receiver_mailbox.is_empty());

    // Wrong-port token is refused.
    let wrong_port_tok = loopback_listener.loopback_tokens().unwrap().issue(
        loopback_listener.local_addr().port().wrapping_add(1),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    );
    assert_eq!(
        transport
            .send_text(
                &loopback_peer,
                "session-receiver",
                "wrong port".into(),
                Some(wrong_port_tok),
            )
            .await
            .unwrap(),
        SendStatus::Unauthorized
    );
    assert!(receiver_mailbox.is_empty());

    // Valid token succeeds once.
    assert_eq!(
        transport
            .send_text(
                &loopback_peer,
                "session-receiver",
                "authenticated loopback".into(),
                Some(grant.token.clone()),
            )
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    assert_eq!(
        receiver_mailbox.try_recv().unwrap().body.sent,
        "authenticated loopback"
    );

    // Replaying the same token is immediately refused.
    assert_eq!(
        transport
            .send_text(
                &loopback_peer,
                "session-receiver",
                "replayed token".into(),
                Some(grant.token),
            )
            .await
            .unwrap(),
        SendStatus::Unauthorized
    );
    assert!(receiver_mailbox.is_empty());

    loopback_listener.close().await;
    sender_ipc.close().await;
    receiver_ipc.close().await;
}

#[tokio::test]
async fn oversize_frame_is_rejected_before_sending_and_on_receive() {
    let server_key = Arc::new(InstallKey::generate());
    let client_key = Arc::new(InstallKey::generate());
    let server_kp = server_key.noise_keypair();
    let client_kp = client_key.noise_keypair();

    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, None);
    let trust = Arc::new(Mutex::new(trust));

    let tcp_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = tcp_listener.local_addr().unwrap();

    // Establish a raw NoiseStream pair to test frame bounds directly.
    let server_kp_clone = server_kp.clone();
    let trust_clone = trust.clone();
    let accept_task = tokio::spawn(async move {
        let (stream, _) = tcp_listener.accept().await.unwrap();
        NoiseStream::handshake_responder(stream, &server_kp_clone, &trust_clone, DEADLINE)
            .await
            .unwrap()
    });

    let client_tcp = TcpStream::connect(addr).await.unwrap();
    let mut client_noise =
        NoiseStream::handshake_initiator(client_tcp, &client_kp, &server_kp.public, DEADLINE)
            .await
            .unwrap();
    let (mut server_noise, trusted_peer) = accept_task.await.unwrap();
    assert_eq!(trusted_peer.noise_public_key, client_kp.public);

    // 1. Send-side rejection BEFORE touching the socket: `write_frame` returns
    // InvalidInput immediately and the stream remains usable for a subsequent valid frame.
    let oversize = vec![b'a'; NETWORK_FRAME_MAX_BYTES + 1];
    let err = client_noise
        .write_frame(&oversize, DEADLINE)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    client_noise
        .write_frame(b"still clean", DEADLINE)
        .await
        .unwrap();
    assert_eq!(
        server_noise.read_frame(DEADLINE).await.unwrap(),
        b"still clean"
    );

    // 2. Receive-side rejection: craft an encrypted first chunk declaring
    // `total_len = NETWORK_FRAME_MAX_BYTES + 1` and verify `read_frame` refuses it.
    let bad_header = ((NETWORK_FRAME_MAX_BYTES + 1) as u32).to_be_bytes();
    let mut cipher_buf = vec![0u8; NOISE_MESSAGE_MAX_BYTES];
    let n = client_noise
        .transport
        .write_message(&bad_header, &mut cipher_buf)
        .unwrap();
    write_raw_frame(
        &mut client_noise.stream,
        &cipher_buf[..n],
        NOISE_MESSAGE_MAX_BYTES,
        DEADLINE,
    )
    .await
    .unwrap();

    let err = server_noise.read_frame(DEADLINE).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn network_transport_implements_seam_transport_and_delivers_to_mailbox() {
    let server_key = Arc::new(InstallKey::generate());
    let client_key = Arc::new(InstallKey::generate());
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, Some("remote-box".into()));

    let mailbox = Mailbox::new();
    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "remote-session".into(),
        "remote".into(),
        "/srv/remote".into(),
        Some("target-box".into()),
        server_key,
        Arc::new(Mutex::new(trust)),
        mailbox.clone(),
        None,
    )
    .await
    .unwrap();

    let transport = NetworkTransport::new(
        client_key.clone(),
        "local-session".into(),
        "local".into(),
        "/srv/local".into(),
        Some("remote-box".into()),
    );
    transport.register_route(
        "remote-session",
        RemotePeer {
            addr: listener.local_addr(),
            noise_public_key: listener.noise_public_key(),
            machine: Some("target-box".into()),
        },
    );

    // Call through the `crate::seam::Transport` trait.
    async fn deliver_via_seam<T: Transport>(
        transport: &T,
        to: &Address,
        body: &str,
    ) -> io::Result<SendStatus> {
        transport
            .deliver(to, Envelope::user(Steer::plain(body)))
            .await
    }

    // Sub-agent address returns Unavailable without touching the network.
    let task_addr = Address {
        session: "remote-session".into(),
        agent: AgentId::Task(7),
    };
    assert_eq!(
        deliver_via_seam(&transport, &task_addr, "nope")
            .await
            .unwrap(),
        SendStatus::Unavailable
    );

    // Unregistered route returns Unavailable.
    assert_eq!(
        deliver_via_seam(&transport, &Address::main("unknown-session"), "nope")
            .await
            .unwrap(),
        SendStatus::Unavailable
    );

    // Oversize body is rejected before sending.
    let oversize = "z".repeat(MAX_MESSAGE_BYTES + 1);
    let err = deliver_via_seam(&transport, &Address::main("remote-session"), &oversize)
        .await
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Valid main-agent delivery reaches the target Mailbox with verified provenance.
    let status = deliver_via_seam(&transport, &Address::main("remote-session"), "via seam")
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Accepted);

    let delivered = mailbox.try_recv().expect("delivered via seam::Transport");
    assert_eq!(delivered.body.sent, "via seam");
    match delivered.from {
        Origin::Peer(identity, crate::PeerKind::MainToMain) => {
            assert_eq!(identity.session_id, "local-session");
            assert_eq!(identity.machine.as_deref(), Some("remote-box"));
            assert_eq!(
                identity.fingerprint.as_deref(),
                Some(client_key.fingerprint().as_str())
            );
        }
        other => panic!("expected peer origin, got {other:?}"),
    }

    listener.close().await;
}

#[tokio::test]
async fn noise_ik_delivers_multi_chunk_binary_attachments_with_integrity_and_dedupe() {
    let root = hrdr_test_support::ipc_tempdir();
    let storage = root.path().join("net-attachments");
    let server_key = Arc::new(InstallKey::generate());
    let client_key = Arc::new(InstallKey::generate());
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, Some("box-sender".into()));

    let mailbox = Mailbox::new();
    let listener = NetworkListener::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        "session-receiver".into(),
        "receiver".into(),
        "/srv/receiver".into(),
        Some("box-receiver".into()),
        server_key,
        Arc::new(Mutex::new(trust)),
        mailbox.clone(),
        None,
    )
    .await
    .unwrap();
    listener.set_attachment_storage_dir(storage.clone());

    let transport = NetworkTransport::new(
        client_key.clone(),
        "session-sender".into(),
        "sender".into(),
        "/srv/sender".into(),
        Some("box-sender".into()),
    );
    let peer = RemotePeer {
        addr: listener.local_addr(),
        noise_public_key: listener.noise_public_key(),
        machine: Some("box-receiver".into()),
    };

    // 100 KiB deterministic binary payload (> 64 KiB, spans 4 chunks).
    let payload: Vec<u8> = (0..(100 * 1024))
        .map(|i| ((i * 53 + 9) & 0xff) as u8)
        .collect();
    let att =
        OutgoingAttachment::from_bytes("artifact.tar.gz", "application/gzip", payload.clone())
            .unwrap();
    assert_eq!(att.chunks().len(), 4);

    let status = transport
        .send_with_attachments(
            &peer,
            "session-receiver",
            "remote binary payload".into(),
            std::slice::from_ref(&att),
        )
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Accepted);

    let delivered = mailbox
        .try_recv()
        .expect("remote attachment message queued");
    assert_eq!(delivered.body.sent, "remote binary payload");
    assert_eq!(delivered.peer_attachments.len(), 1);
    let received = &delivered.peer_attachments[0];
    assert_eq!(received.filename, "artifact.tar.gz");
    assert_eq!(received.media_type, "application/gzip");
    assert_eq!(received.byte_len, payload.len() as u64);
    assert_eq!(received.sha256, att.manifest().sha256);
    assert!(received.path.starts_with(&storage));
    assert_eq!(std::fs::read(&received.path).unwrap(), payload);

    // Dedupe check over TCP + Noise IK: re-sending completed request_id returns Accepted
    // without double-delivering.
    let session_key = SessionKey::generate(
        &client_key,
        "session-sender",
        Some("box-sender".into()),
        unix_now_secs(),
        DEFAULT_SESSION_CERT_TTL_SECS,
    );
    let small =
        OutgoingAttachment::from_bytes("small.bin", "application/octet-stream", b"xyz".to_vec())
            .unwrap();
    let env = session_key
        .sign_envelope_with_attachments(
            "reqdedupenet1",
            "session-receiver",
            "main",
            DEFAULT_CONTENT_TYPE,
            "dedupe remote",
            vec![small.manifest().clone()],
        )
        .unwrap();
    let chunk = session_key
        .sign_attachment_chunk(
            "reqdedupenet1",
            &small.manifest().attachment_id,
            0,
            &small.chunks()[0],
        )
        .unwrap();

    assert_eq!(
        transport
            .send_envelope(&peer, env.clone(), None)
            .await
            .unwrap(),
        SendStatus::AwaitingAttachments
    );
    assert_eq!(
        transport
            .send_attachment_chunk(&peer, chunk, None)
            .await
            .unwrap(),
        SendStatus::Accepted
    );
    assert!(mailbox.try_recv().is_some());

    // Re-sending the same envelope request_id is deduplicated cleanly.
    assert_eq!(
        transport.send_envelope(&peer, env, None).await.unwrap(),
        SendStatus::Accepted
    );
    assert!(mailbox.is_empty());

    listener.close().await;
}

#[tokio::test]
async fn opportunistic_leader_fans_out_probes_messages_attachments_and_hands_over_on_shutdown() {
    let root = hrdr_test_support::ipc_tempdir();
    let dir_a = UserDirectory::open_in(root.path()).unwrap();
    let dir_b = UserDirectory::open_in(root.path()).unwrap();

    let key_path = root.path().join("install.key");
    let local_key_a = InstallKey::load_or_create(&key_path).unwrap();
    let local_key_b = InstallKey::load_or_create(&key_path).unwrap();
    let local_key = Arc::new(InstallKey::load_or_create(&key_path).unwrap());
    let remote_key = Arc::new(InstallKey::generate());

    let mailbox_a = Mailbox::new();
    let mailbox_b = Mailbox::new();
    let msg_a = Arc::new(
        Messaging::start_with_install_key_for_harness(
            dir_a,
            "session-a".into(),
            "alpha".into(),
            "/srv/alpha".into(),
            Harness::Hrdr,
            mailbox_a.clone(),
            local_key.clone(),
        )
        .await
        .unwrap(),
    );
    let msg_b = Arc::new(
        Messaging::start_with_install_key_for_harness(
            dir_b,
            "session-b".into(),
            "beta".into(),
            "/srv/beta".into(),
            Harness::Codex,
            mailbox_b.clone(),
            local_key.clone(),
        )
        .await
        .unwrap(),
    );
    let storage_b = root.path().join("attachments-b");
    msg_b.set_attachment_storage_dir(storage_b.clone());

    let mut trust_a = PeerTrust::new();
    trust_a.insert_install_key(&remote_key, Some("remote-box".into()));
    let mut trust_b = PeerTrust::new();
    trust_b.insert_install_key(&remote_key, Some("remote-box".into()));

    // A binds an ephemeral loopback port and becomes leader.
    let leader_a = NetworkLeader::start(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        local_key_a,
        trust_a,
        Arc::clone(&msg_a),
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    assert!(leader_a.is_leader());
    let shared_addr = leader_a.local_addr().expect("leader A has bound addr");

    // B targets the exact same port: observes AddrInUse and enters standby.
    let leader_b = NetworkLeader::start(
        shared_addr,
        local_key_b,
        trust_b,
        Arc::clone(&msg_b),
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    assert!(!leader_b.is_leader());
    assert_eq!(leader_b.local_addr(), None);

    let remote_transport = NetworkTransport::new_for_harness(
        remote_key.clone(),
        "remote-session".into(),
        "remote-worker".into(),
        "/srv/remote".into(),
        Some("remote-box".into()),
        Harness::Claude,
    );
    let peer = RemotePeer {
        addr: shared_addr,
        noise_public_key: local_key.noise_keypair().public,
        machine: Some("local-box".into()),
    };

    // 1. Remote probe against A's port returns both A and B.
    let (probe_status, sessions) = remote_transport.probe(&peer, None).await.unwrap();
    assert_eq!(probe_status, SendStatus::Accepted);
    assert_eq!(sessions.len(), 2, "sessions: {sessions:?}");
    let info_a = sessions
        .iter()
        .find(|s| s.session_id == "session-a")
        .expect("session-a listed");
    let info_b = sessions
        .iter()
        .find(|s| s.session_id == "session-b")
        .expect("session-b listed");
    assert_eq!(info_a.session_name, "alpha");
    assert_eq!(info_a.working_directory, "/srv/alpha");
    assert_eq!(info_a.harness, Harness::Hrdr);
    assert_eq!(info_a.fingerprint, local_key.fingerprint());
    assert_eq!(info_b.session_name, "beta");
    assert_eq!(info_b.working_directory, "/srv/beta");
    assert_eq!(info_b.harness, Harness::Codex);
    assert_eq!(info_b.fingerprint, local_key.fingerprint());

    // 2. Remote text message targeting B via A's port delivers to B's mailbox
    //    with independently verified remote PeerIdentity.
    let text_status = remote_transport
        .send_text(&peer, "session-b", "hello beta via alpha".into(), None)
        .await
        .unwrap();
    assert_eq!(text_status, SendStatus::Accepted);
    assert!(mailbox_a.is_empty());
    let delivered_text = mailbox_b.try_recv().expect("message delivered to B");
    assert_eq!(delivered_text.body.sent, "hello beta via alpha");
    match delivered_text.from {
        Origin::Peer(identity, crate::PeerKind::MainToMain) => {
            assert_eq!(identity.session_id, "remote-session");
            assert_eq!(identity.session_name, "remote-worker");
            assert_eq!(identity.cwd, "/srv/remote");
            assert_eq!(identity.machine.as_deref(), Some("remote-box"));
            assert_eq!(
                identity.fingerprint.as_deref(),
                Some(remote_key.fingerprint().as_str())
            );
            assert_eq!(identity.harness, Some(Harness::Claude));
        }
        other => panic!("expected peer origin, got {other:?}"),
    }

    // 3. Remote multi-chunk binary attachment targeting B via A's port delivers
    //    end-to-end into B's mailbox with verified bytes on disk.
    let payload: Vec<u8> = (0u8..=255).cycle().take(70 * 1024).collect();
    let attachment =
        OutgoingAttachment::from_bytes("archive.bin", "application/octet-stream", payload.clone())
            .unwrap();
    assert!(attachment.chunks().len() >= 2, "must span multiple chunks");
    let att_status = remote_transport
        .send_with_attachments(
            &peer,
            "session-b",
            "binary payload for beta".into(),
            &[attachment],
        )
        .await
        .unwrap();
    assert_eq!(att_status, SendStatus::Accepted);
    assert!(mailbox_a.is_empty());
    let delivered_att = mailbox_b
        .try_recv()
        .expect("attachment message delivered to B");
    assert_eq!(delivered_att.body.sent, "binary payload for beta");
    assert_eq!(delivered_att.peer_attachments.len(), 1);
    let received_att = &delivered_att.peer_attachments[0];
    assert!(received_att.path.starts_with(&storage_b));
    assert_eq!(std::fs::read(&received_att.path).unwrap(), payload);

    // Unknown target session returns SessionChanged.
    let missing_status = remote_transport
        .send_text(&peer, "session-missing", "hello?".into(), None)
        .await
        .unwrap();
    assert_eq!(missing_status, SendStatus::SessionChanged);

    // 4. Shut down leader A -> standby B takes over the port automatically.
    leader_a.shutdown().await;
    msg_a.close().await;

    let deadline = Instant::now() + Duration::from_secs(3);
    while !leader_b.is_leader() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        leader_b.is_leader(),
        "standby B did not take over as leader"
    );
    assert_eq!(leader_b.local_addr(), Some(shared_addr));

    // Remote peer can now probe and send directly to B.
    let (probe_after, sessions_after) = remote_transport.probe(&peer, None).await.unwrap();
    assert_eq!(probe_after, SendStatus::Accepted);
    assert_eq!(sessions_after.len(), 1);
    assert_eq!(sessions_after[0].session_id, "session-b");

    let direct_status = remote_transport
        .send_text(&peer, "session-b", "hello beta directly".into(), None)
        .await
        .unwrap();
    assert_eq!(direct_status, SendStatus::Accepted);
    let direct_msg = mailbox_b.try_recv().expect("direct message delivered to B");
    assert_eq!(direct_msg.body.sent, "hello beta directly");

    leader_b.shutdown().await;
    msg_b.close().await;
}

#[test]
fn forwarded_transfer_map_enforces_capacity_ttl_and_sender_install_key_isolation() {
    let root = hrdr_test_support::ipc_tempdir();
    let dir = UserDirectory::open_in(root.path()).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let desc_a = rt.block_on(async {
        let msg = Messaging::start(dir, "s-a".into(), "a".into(), "/a".into(), Mailbox::new())
            .await
            .unwrap();
        let desc = msg.descriptor();
        msg.close().await;
        desc
    });
    let mut desc_b = desc_a.clone();
    desc_b.session_id = "s-b".into();
    let mut desc_c = desc_a.clone();
    desc_c.session_id = "s-c".into();

    let key_peer1 = [1u8; PUBLIC_KEY_LENGTH];
    let key_peer2 = [2u8; PUBLIC_KEY_LENGTH];
    let t0 = Instant::now();
    let mut map = ForwardedTransferMap::new(2, Duration::from_secs(10));

    // Insert peer1's transfer for "req-1"; peer2 cannot read or evict it.
    map.insert("req-1".into(), key_peer1, desc_a.clone(), t0);
    assert_eq!(map.get("req-1", &key_peer1, t0), Some(desc_a.clone()));
    assert_eq!(map.get("req-1", &key_peer2, t0), None);
    map.remove("req-1", &key_peer2);
    assert_eq!(map.get("req-1", &key_peer1, t0), Some(desc_a.clone()));

    // Same request_id from peer2 occupies its own key without clobbering peer1.
    map.insert(
        "req-1".into(),
        key_peer2,
        desc_b.clone(),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(
        map.get("req-1", &key_peer1, t0 + Duration::from_secs(1)),
        Some(desc_a.clone())
    );
    assert_eq!(
        map.get("req-1", &key_peer2, t0 + Duration::from_secs(1)),
        Some(desc_b.clone())
    );

    // Inserting a 3rd entry at capacity 2 evicts the oldest (peer1's "req-1").
    map.insert(
        "req-2".into(),
        key_peer1,
        desc_c.clone(),
        t0 + Duration::from_secs(2),
    );
    assert_eq!(
        map.get("req-1", &key_peer1, t0 + Duration::from_secs(2)),
        None
    );
    assert_eq!(
        map.get("req-1", &key_peer2, t0 + Duration::from_secs(2)),
        Some(desc_b)
    );
    assert_eq!(
        map.get("req-2", &key_peer1, t0 + Duration::from_secs(2)),
        Some(desc_c)
    );

    // Entries expire once TTL elapses.
    let after_ttl = t0 + Duration::from_secs(15);
    assert_eq!(map.get("req-1", &key_peer2, after_ttl), None);
    assert_eq!(map.get("req-2", &key_peer1, after_ttl), None);
}

#[tokio::test]
async fn leader_self_delivery_tracks_messaging_refresh_and_session_rotation() {
    let root = hrdr_test_support::ipc_tempdir();
    let dir1 = UserDirectory::open_in(root.path()).unwrap();
    let dir2 = UserDirectory::open_in(root.path()).unwrap();
    let key_path = root.path().join("install.key");
    let local_key_leader = InstallKey::load_or_create(&key_path).unwrap();
    let local_key = Arc::new(InstallKey::load_or_create(&key_path).unwrap());
    let remote_key = Arc::new(InstallKey::generate());

    let mailbox = Mailbox::new();
    let msg1 = Arc::new(
        Messaging::start_with_install_key(
            dir1,
            "new-999".into(),
            "provisional".into(),
            "/srv/proj".into(),
            mailbox.clone(),
            local_key.clone(),
        )
        .await
        .unwrap(),
    );
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&remote_key, Some("remote-box".into()));

    let leader = NetworkLeader::start(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        local_key_leader,
        trust,
        Arc::clone(&msg1),
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    let addr = leader.local_addr().expect("leader bound");

    let remote_transport = NetworkTransport::new(
        remote_key.clone(),
        "remote-session".into(),
        "remote".into(),
        "/srv/remote".into(),
        Some("remote-box".into()),
    );
    let peer = RemotePeer {
        addr,
        noise_public_key: local_key.noise_keypair().public,
        machine: Some("local-box".into()),
    };

    // Rename provisional session -> real session via Messaging::refresh.
    msg1.refresh("real-session-1".into(), "real-1".into(), "/srv/proj".into())
        .await
        .unwrap();
    let (probe_status, sessions) = remote_transport.probe(&peer, None).await.unwrap();
    assert_eq!(probe_status, SendStatus::Accepted);
    assert!(
        sessions.iter().any(|s| s.session_id == "real-session-1"),
        "refreshed session id missing from probe: {sessions:?}"
    );
    let status = remote_transport
        .send_text(&peer, "real-session-1", "after refresh".into(), None)
        .await
        .unwrap();
    assert_eq!(status, SendStatus::Accepted);
    assert_eq!(mailbox.try_recv().unwrap().body.sent, "after refresh");

    // Stopping admission on msg1 immediately prevents further self-delivery
    // into the shared mailbox.
    msg1.stop_accepting();
    let stopped_status = remote_transport
        .send_text(&peer, "real-session-1", "must not leak".into(), None)
        .await
        .unwrap();
    assert_eq!(stopped_status, SendStatus::Unavailable);
    assert!(mailbox.is_empty());

    // Rotating to msg2 in place keeps the same TCP port bound and delivers
    // to the new session with zero gap.
    let msg2 = Arc::new(
        Messaging::start_with_install_key(
            dir2,
            "real-session-2".into(),
            "real-2".into(),
            "/srv/proj".into(),
            mailbox.clone(),
            local_key.clone(),
        )
        .await
        .unwrap(),
    );
    leader.set_local_messaging(Arc::clone(&msg2));
    msg1.close().await;

    let rotated_status = remote_transport
        .send_text(&peer, "real-session-2", "after rotation".into(), None)
        .await
        .unwrap();
    assert_eq!(rotated_status, SendStatus::Accepted);
    assert_eq!(mailbox.try_recv().unwrap().body.sent, "after rotation");

    leader.shutdown().await;
    msg2.close().await;
}

#[tokio::test]
async fn network_leader_returns_non_addr_in_use_bind_errors_immediately() {
    let root = hrdr_test_support::ipc_tempdir();
    let dir = UserDirectory::open_in(root.path()).unwrap();
    let local_key = InstallKey::generate();
    let msg = Arc::new(
        Messaging::start(
            dir,
            "s-err".into(),
            "err".into(),
            "/tmp".into(),
            Mailbox::new(),
        )
        .await
        .unwrap(),
    );
    // 192.0.2.1 (RFC 5737 TEST-NET-1) is not assigned to a local interface,
    // so bind fails immediately with AddrNotAvailable rather than entering standby.
    let err = NetworkLeader::start(
        SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 0)),
        local_key,
        PeerTrust::new(),
        Arc::clone(&msg),
        Duration::from_secs(60),
    )
    .await
    .err()
    .expect("unassignable address should fail immediately");
    assert_ne!(err.kind(), io::ErrorKind::AddrInUse);
    msg.close().await;
}

#[tokio::test]
async fn peer_frames_allocate_no_max_size_noise_buffer() {
    const FRAMES: usize = 64;

    let server_key = Arc::new(InstallKey::generate());
    let client_key = Arc::new(InstallKey::generate());
    let server_kp = server_key.noise_keypair();
    let client_kp = client_key.noise_keypair();
    let mut trust = PeerTrust::new();
    trust.insert_install_key(&client_key, None);
    let trust = Arc::new(Mutex::new(trust));
    let tcp_listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let addr = tcp_listener.local_addr().unwrap();

    let server_kp_clone = server_kp.clone();
    let trust_clone = trust.clone();
    let accept_task = tokio::spawn(async move {
        let (stream, _) = tcp_listener.accept().await.unwrap();
        NoiseStream::handshake_responder(stream, &server_kp_clone, &trust_clone, DEADLINE)
            .await
            .unwrap()
    });
    let client_tcp = TcpStream::connect(addr).await.unwrap();
    let mut client_noise =
        NoiseStream::handshake_initiator(client_tcp, &client_kp, &server_kp.public, DEADLINE)
            .await
            .unwrap();
    let (mut server_noise, _) = accept_task.await.unwrap();

    let payload = vec![0x5au8; 48];
    client_noise.write_frame(&payload, DEADLINE).await.unwrap();
    assert_eq!(server_noise.read_frame(DEADLINE).await.unwrap(), payload);

    let before = crate::test_alloc::large_allocations();
    for frame in 0..FRAMES {
        client_noise.write_frame(&payload, DEADLINE).await.unwrap();
        assert_eq!(
            server_noise.read_frame(DEADLINE).await.unwrap(),
            payload,
            "frame {frame} round trip"
        );
    }
    assert_eq!(
        crate::test_alloc::large_allocations() - before,
        0,
        "each peer frame must reuse the stream's Noise buffer"
    );
}
