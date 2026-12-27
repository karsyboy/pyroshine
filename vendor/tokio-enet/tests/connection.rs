use std::time::{Duration, Instant};

use tokio_enet::{Event, Host, HostConfig, Packet, PacketMode};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const POLL_DEADLINE: Duration = Duration::from_secs(5);

/// Poll `host.service()` in a loop until `pred` matches an event or the deadline is reached.
async fn poll_until(host: &mut Host, pred: impl Fn(&Event) -> bool) -> Option<Event> {
    let deadline = Instant::now() + POLL_DEADLINE;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let timeout = remaining.min(POLL_INTERVAL);
        if let Some(event) = host.service(timeout).await.unwrap() {
            if pred(&event) {
                return Some(event);
            }
        }
    }
}

/// Poll `host.service()` in a loop, expecting no matching event before the short deadline.
async fn poll_expect_none(host: &mut Host, duration: Duration) {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let timeout = remaining.min(POLL_INTERVAL);
        let event = host.service(timeout).await.unwrap();
        assert!(event.is_none(), "expected no event, got {event:?}");
    }
}

/// Test that a client can connect to a server and exchange reliable data.
#[tokio::test]
async fn connect_and_exchange_reliable() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("tokio_enet=trace")
        .try_init();

    // Create server host.
    let server_config = HostConfig {
        address: Some("127.0.0.1:0".parse().unwrap()),
        peer_count: 4,
        channel_limit: 2,
        ..Default::default()
    };
    let mut server = Host::new(server_config).unwrap();
    let server_addr = server.local_addr().unwrap();

    // Create client host.
    let client_config = HostConfig {
        peer_count: 1,
        channel_limit: 2,
        ..Default::default()
    };
    let mut client = Host::new(client_config).unwrap();

    // Client initiates connection.
    let peer_id = client.connect(server_addr, 2, 42).unwrap();
    client.flush().await.unwrap();

    // Server receives Connect, sends ACK + VerifyConnect. No event yet (needs ACK for VerifyConnect).
    poll_expect_none(&mut server, Duration::from_millis(200)).await;

    // Client receives VerifyConnect, transitions to Connected.
    let event = poll_until(&mut client, |e| matches!(e, Event::Connect { .. })).await;
    assert!(
        matches!(&event, Some(Event::Connect { peer_id: id, .. }) if *id == peer_id),
        "expected Connect event for peer {peer_id}, got {event:?}"
    );
    // Flush ACK for VerifyConnect to server.
    client.flush().await.unwrap();

    // Server receives ACK for VerifyConnect, transitions to Connected.
    let event = poll_until(&mut server, |e| matches!(e, Event::Connect { .. })).await;
    assert!(
        matches!(&event, Some(Event::Connect { .. })),
        "expected Connect event on server, got {event:?}"
    );

    // Client sends reliable data.
    let payload = b"Hello, ENet!";
    {
        let peer = client.peer_mut(peer_id).unwrap();
        peer.send(0, Packet::new(payload, PacketMode::ReliableSequenced))
            .unwrap();
        peer.send(0, Packet::new(b"move", PacketMode::UnreliableSequenced))
            .unwrap();
    }
    client.flush().await.unwrap();

    // Server receives the data.
    let event = poll_until(&mut server, |e| matches!(e, Event::Receive { .. })).await;
    match event {
        Some(Event::Receive {
            channel_id, packet, ..
        }) => {
            assert_eq!(channel_id, 0);
            assert_eq!(packet.data(), payload);
        }
        other => panic!("expected Receive event, got {other:?}"),
    }

    // A movement queued before the same flush belongs to the new reliable group.
    let event = poll_until(&mut server, |e| matches!(e, Event::Receive { .. })).await;
    assert!(matches!(event, Some(Event::Receive {packet, ..}) if packet.data() == b"move"));

    // Server sends reliable data back.
    let response = b"Hello back!";
    let server_peer_id = match server
        .peers()
        .find(|p| p.state() == tokio_enet::PeerState::Connected)
    {
        Some(p) => p.id(),
        None => panic!("no connected peer on server"),
    };
    {
        let peer = server.peer_mut(server_peer_id).unwrap();
        peer.send(0, Packet::new(response, PacketMode::ReliableSequenced))
            .unwrap();
    }
    server.flush().await.unwrap();

    // Client receives the response.
    let event = poll_until(&mut client, |e| matches!(e, Event::Receive { .. })).await;
    match event {
        Some(Event::Receive {
            channel_id, packet, ..
        }) => {
            assert_eq!(channel_id, 0);
            assert_eq!(packet.data(), response);
        }
        other => panic!("expected Receive event, got {other:?}"),
    }
}

/// Test that disconnect events are delivered.
#[tokio::test]
async fn disconnect_event() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("tokio_enet=trace")
        .try_init();

    // Set up server and client.
    let server_config = HostConfig {
        address: Some("127.0.0.1:0".parse().unwrap()),
        peer_count: 1,
        channel_limit: 1,
        ..Default::default()
    };
    let mut server = Host::new(server_config).unwrap();
    let server_addr = server.local_addr().unwrap();

    let client_config = HostConfig {
        peer_count: 1,
        channel_limit: 1,
        ..Default::default()
    };
    let mut client = Host::new(client_config).unwrap();

    // Connect.
    let peer_id = client.connect(server_addr, 1, 0).unwrap();
    client.flush().await.unwrap();

    // Server processes Connect, sends VerifyConnect.
    poll_expect_none(&mut server, Duration::from_millis(200)).await;

    // Client processes VerifyConnect, transitions to Connected.
    let event = poll_until(&mut client, |e| matches!(e, Event::Connect { .. })).await;
    assert!(event.is_some(), "expected Connect event on client");
    client.flush().await.unwrap();

    // Server receives ACK → Connected.
    let event = poll_until(&mut server, |e| matches!(e, Event::Connect { .. })).await;
    assert!(event.is_some(), "expected Connect event on server");

    // Client disconnects.
    {
        let peer = client.peer_mut(peer_id).unwrap();
        peer.disconnect(99);
    }
    client.flush().await.unwrap();

    // Server should get a disconnect event.
    let event = poll_until(&mut server, |e| {
        matches!(e, Event::Disconnect { data: 99, .. })
    })
    .await;
    assert!(
        matches!(&event, Some(Event::Disconnect { data: 99, .. })),
        "expected Disconnect event with data=99, got {event:?}"
    );
}

/// Pass datagrams between a client and `server` through `path` until `stop`.
async fn relay(
    client_side: std::sync::Arc<tokio::net::UdpSocket>,
    path: tokio::net::UdpSocket,
    server: std::net::SocketAddr,
    client: std::net::SocketAddr,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let (mut a, mut b) = ([0u8; 2048], [0u8; 2048]);
    loop {
        tokio::select! {
            _ = &mut stop => return,
            Ok((len, _)) = client_side.recv_from(&mut a) => {
                path.send_to(&a[..len], server).await.unwrap();
            }
            Ok((len, _)) = path.recv_from(&mut b) => {
                client_side.send_to(&b[..len], client).await.unwrap();
            }
        }
    }
}

/// A peer whose address changes keeps its connection once the server is told,
/// and gets what was sent meanwhile. Another protocol shares the port.
#[tokio::test]
async fn a_peer_continues_at_another_address() {
    let mut server = Host::new(HostConfig {
        address: Some("127.0.0.1:0".parse().unwrap()),
        channel_limit: 1,
        intercept: Some(|datagram| datagram.starts_with(b"other")),
        ..Default::default()
    })
    .unwrap();
    let server_addr = server.local_addr().unwrap();
    let bind = || tokio::net::UdpSocket::bind("127.0.0.1:0");
    let entry = std::sync::Arc::new(bind().await.unwrap());
    let (first, second) = (bind().await.unwrap(), bind().await.unwrap());
    let moved_to = second.local_addr().unwrap();
    let mut client = Host::new(HostConfig {
        address: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .unwrap();
    let client_addr = client.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    tokio::spawn(relay(
        entry.clone(),
        first,
        server_addr,
        client_addr,
        stopped,
    ));

    let _ = client.connect(entry.local_addr().unwrap(), 1, 0).unwrap();
    let mut peer = None;
    for _ in 0..100 {
        let _ = client.service(Duration::from_millis(10)).await.unwrap();
        if let Some(Event::Connect { peer_id, .. }) =
            server.service(Duration::from_millis(10)).await.unwrap()
        {
            peer = Some(peer_id);
            break;
        }
    }
    let peer = peer.expect("connected");

    stop.send(()).unwrap();
    server
        .peer_mut(peer)
        .unwrap()
        .send(0, Packet::new(&b"kept"[..], PacketMode::ReliableSequenced))
        .unwrap();
    server.flush().await.unwrap();
    let outsider = bind().await.unwrap();
    outsider.send_to(b"other", server_addr).await.unwrap();
    let event = poll_until(&mut server, |_| true).await;
    let Some(Event::Intercepted { address, data }) = event else {
        panic!("expected the datagram, got {event:?}");
    };
    assert_eq!(
        (address, &data[..]),
        (outsider.local_addr().unwrap(), &b"other"[..])
    );

    let (_running, stopped) = tokio::sync::oneshot::channel();
    tokio::spawn(relay(entry, second, server_addr, client_addr, stopped));
    server.set_peer_address(peer, moved_to);
    assert_eq!(server.peer(peer).unwrap().address(), moved_to);
    // At once: the next resend would take seconds.
    for _ in 0..100 {
        let _ = server.service(Duration::from_millis(5)).await.unwrap();
        if let Some(Event::Receive { packet, .. }) =
            client.service(Duration::from_millis(5)).await.unwrap()
        {
            assert_eq!(packet.data(), b"kept");
            return;
        }
    }
    panic!("the packet did not arrive at the new address");
}

/// Packets nobody acknowledges measure nothing, so they must not keep the
/// pings from measuring the round trip.
#[tokio::test]
async fn unsequenced_traffic_does_not_hold_back_pings() {
    let mut server = Host::new(HostConfig {
        address: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .unwrap();
    let mut client = Host::new(HostConfig {
        address: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .unwrap();
    let _ = client.connect(server.local_addr().unwrap(), 1, 0).unwrap();
    let mut peer = None;
    for _ in 0..100 {
        let _ = client.service(Duration::from_millis(5)).await.unwrap();
        if let Some(Event::Connect { peer_id, .. }) =
            server.service(Duration::from_millis(5)).await.unwrap()
        {
            peer = Some(peer_id);
            break;
        }
    }
    let peer = peer.expect("connected");
    server.peer_mut(peer).unwrap().set_ping_interval(50);

    let mut measured = Vec::new();
    for _ in 0..60 {
        server
            .peer_mut(peer)
            .unwrap()
            .send(0, Packet::new(&b"clock"[..], PacketMode::Unsequenced))
            .unwrap();
        let _ = server.service(Duration::from_millis(5)).await.unwrap();
        let _ = client.service(Duration::from_millis(5)).await.unwrap();
        measured.extend(server.peer_mut(peer).unwrap().take_measured_round_trip());
    }
    assert!(measured.len() >= 4, "{measured:?}");
    assert!(measured.iter().all(|rtt| *rtt < 100), "{measured:?}");
    assert_eq!(
        server.peer_mut(peer).unwrap().take_measured_round_trip(),
        None
    );
}

/// Another program must not be able to join the port, also not with SO_REUSEADDR, and the port must
/// be free for the next host as soon as this one is gone.
#[tokio::test]
async fn a_port_belongs_to_one_host_and_is_free_after_it() {
    let host = |address| {
        Host::new(HostConfig {
            address: Some(address),
            ..Default::default()
        })
    };
    let first = host("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = first.local_addr().unwrap();
    assert!(host(address).is_err());
    let other = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).unwrap();
    other.set_reuse_address(true).unwrap();
    assert!(other.bind(&address.into()).is_err());

    drop(first);
    host(address).unwrap();
}
