//! Connections over a simulated network with a round trip of 20 ms, in paused time.

mod common;

use std::time::Duration;

use common::{LATENCY, Link, link};
use tokio::time::{Instant, timeout};
use tokio_enet::{Error, Event, Packet, PacketMode, PeerId, PeerState, Timeouts};

const ROUND_TRIP: Duration = Duration::from_millis(2 * LATENCY.as_millis() as u64);

/// Run both hosts for `duration`, and give back the events of the client and of the server.
async fn run(link: &mut Link, duration: Duration) -> (Vec<Event>, Vec<Event>) {
    let (mut client, mut server) = (Vec::new(), Vec::new());
    let both = async {
        loop {
            tokio::select! {
                event = link.client.recv() => client.push(event.unwrap()),
                event = link.server.recv() => server.push(event.unwrap()),
            }
        }
    };
    let _ = timeout(duration, both).await;
    (client, server)
}

/// A link with a connection: its ID on the client and on the server.
async fn connected() -> (Link, PeerId, PeerId) {
    let mut link = link();
    let id = link.client.connect(link.server_address, 2, 42).unwrap();
    let (client, server) = run(&mut link, 5 * ROUND_TRIP).await;
    assert!(matches!(client[..], [Event::Connect { peer_id, data: 0 }] if peer_id == id));
    let [Event::Connect { peer_id, data: 42 }] = server[..] else {
        panic!("no connection: {server:?}");
    };
    (link, id, peer_id)
}

fn received(events: &[Event]) -> Vec<&[u8]> {
    let packets = events.iter().filter_map(|event| match event {
        Event::Receive { packet, .. } => Some(packet.data()),
        _ => None,
    });
    packets.collect()
}

fn send(link: &mut Link, id: PeerId, data: impl Into<Vec<u8>>, mode: PacketMode) {
    let peer = link.client.peer_mut(id).unwrap();
    peer.send(0, Packet::new(data, mode)).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_lost_packet_is_sent_again_after_a_few_round_trips() {
    let (mut link, id, _) = connected().await;
    let mut first = true;
    link.client_socket
        .drop_if(move |_| std::mem::take(&mut first));
    let start = Instant::now();
    send(&mut link, id, [1], PacketMode::ReliableSequenced);
    send(&mut link, id, [2], PacketMode::ReliableSequenced);
    let mut events = Vec::new();
    while events.len() < 2 {
        assert!(start.elapsed() < 10 * ROUND_TRIP);
        events.extend(run(&mut link, Duration::from_millis(1)).await.1);
    }
    assert_eq!(received(&events), [[1], [2]]);
}

#[tokio::test(start_paused = true)]
async fn everything_arrives_in_order_over_a_bad_network() {
    let (mut link, id, _) = connected().await;
    for (seed, socket) in [(3, &link.client_socket), (5, &link.server_socket)] {
        let mut state: u32 = seed;
        socket.drop_if(move |_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16).is_multiple_of(5)
        });
    }
    let sent: Vec<Vec<u8>> = (0..200u8)
        .map(|i| vec![i; if i % 7 == 0 { 5000 } else { 10 }])
        .collect();
    for data in &sent {
        send(&mut link, id, data.clone(), PacketMode::ReliableSequenced);
    }
    let (client, server) = run(&mut link, Duration::from_secs(60)).await;
    assert!(client.is_empty(), "{client:?}");
    assert_eq!(received(&server), sent);
}

#[tokio::test(start_paused = true)]
async fn many_small_packets_wait_for_a_lost_one() {
    let (mut link, id, _) = connected().await;
    // The first packet gets lost for a while.
    let start = Instant::now();
    link.client_socket
        .drop_if(move |data| data.len() < 200 && start.elapsed() < Duration::from_secs(1));
    for i in 0..10_000u32 {
        send(
            &mut link,
            id,
            i.to_le_bytes(),
            PacketMode::ReliableSequenced,
        );
        if i == 0 {
            link.client.flush().await;
        }
    }
    let (_, server) = run(&mut link, Duration::from_secs(60)).await;
    let expected: Vec<_> = (0..10_000u32).map(u32::to_le_bytes).collect();
    assert_eq!(received(&server), expected);
}

#[tokio::test(start_paused = true)]
async fn reliable_numbers_wrap_around() {
    let (mut link, id, _) = connected().await;
    let mut count = 0;
    link.client_socket.drop_if(move |_| {
        count += 1;
        count % 50 == 49
    });
    let mut events = Vec::new();
    for i in 0..70_000u32 {
        send(
            &mut link,
            id,
            i.to_le_bytes(),
            PacketMode::ReliableSequenced,
        );
        if i % 1000 == 999 {
            events.extend(run(&mut link, Duration::from_secs(5)).await.1);
        }
    }
    let expected: Vec<_> = (0..70_000u32).map(u32::to_le_bytes).collect();
    assert_eq!(received(&events), expected);
}

#[tokio::test(start_paused = true)]
async fn unsequenced_packets_keep_arriving() {
    let (mut link, id, _) = connected().await;
    let mut events = Vec::new();
    for i in 0..70_000u32 {
        send(&mut link, id, i.to_le_bytes(), PacketMode::Unsequenced);
        if i % 1000 == 999 {
            events.extend(run(&mut link, ROUND_TRIP).await.1);
        }
    }
    assert_eq!(events.len(), 70_000);
}

#[tokio::test(start_paused = true)]
async fn dropping_recv_loses_nothing() {
    let (mut link, id, _) = connected().await;
    let mut events = Vec::new();
    for i in 0..100u8 {
        send(&mut link, id, [i], PacketMode::ReliableSequenced);
        // Another branch is ready at each step.
        for _ in 0..5 {
            tokio::select! {
                event = link.client.recv() => panic!("{event:?}"),
                event = link.server.recv() => events.push(event.unwrap()),
                () = tokio::time::sleep(Duration::from_millis(1)) => {},
                () = tokio::task::yield_now() => {},
            }
        }
    }
    events.extend(run(&mut link, Duration::from_secs(1)).await.1);
    let expected: Vec<_> = (0..100u8).map(|i| [i]).collect();
    assert_eq!(received(&events), expected);
}

#[tokio::test(start_paused = true)]
async fn a_quiet_connection_only_pings() {
    let (mut link, id, _) = connected().await;
    let before = link.client_socket.sent_count() + link.server_socket.sent_count();
    let (client, server) = run(&mut link, Duration::from_secs(100)).await;
    assert!(client.is_empty() && server.is_empty());
    // Two hosts, two pings a second, each with its answer.
    let sent = link.client_socket.sent_count() + link.server_socket.sent_count() - before;
    assert!((400..=800).contains(&sent), "{sent} datagrams");
    let round_trip = link.client.peer(id).unwrap().round_trip_time();
    assert!(round_trip.abs_diff(ROUND_TRIP) < Duration::from_millis(3));
}

/// Also beside packets that nobody acknowledges, which measure nothing.
#[tokio::test(start_paused = true)]
async fn the_newest_round_trip_can_be_taken_once() {
    let (mut link, id, _) = connected().await;
    let mut measured = Vec::new();
    for _ in 0..100 {
        send(&mut link, id, [1], PacketMode::Unsequenced);
        run(&mut link, Duration::from_millis(50)).await;
        measured.extend(link.client.peer_mut(id).unwrap().take_measured_round_trip());
    }
    // Two pings a second.
    assert!((8..=12).contains(&measured.len()), "{measured:?}");
    let exact = |rtt: &Duration| rtt.abs_diff(ROUND_TRIP) <= Duration::from_millis(1);
    assert!(measured.iter().all(exact), "{measured:?}");
}

#[tokio::test(start_paused = true)]
async fn a_connection_goes_on_soon_after_an_outage() {
    let (mut link, id, server_id) = connected().await;
    let timeouts = Timeouts {
        minimum: Duration::from_secs(30),
        ..Default::default()
    };
    link.client.peer_mut(id).unwrap().set_timeouts(timeouts);
    let peer = link.server.peer_mut(server_id).unwrap();
    peer.set_timeouts(timeouts);
    let start = Instant::now();
    let outage = Duration::from_secs(20);
    link.client_socket
        .drop_if(move |_| start.elapsed() < outage);
    send(&mut link, id, [1], PacketMode::ReliableSequenced);
    let (client, server) = run(&mut link, outage + Duration::from_secs(2)).await;
    assert!(client.is_empty(), "{client:?}");
    assert_eq!(received(&server), [[1]]);
}

#[tokio::test(start_paused = true)]
async fn a_silent_peer_times_out() {
    for (timeouts, expected) in [
        (Timeouts::default(), 5..12),
        (
            Timeouts {
                minimum: Duration::from_secs(30),
                ..Default::default()
            },
            29..32,
        ),
    ] {
        let (mut link, id, server_id) = connected().await;
        link.client_socket.drop_if(|_| true);
        let peer = link.server.peer_mut(server_id).unwrap();
        peer.set_timeouts(timeouts);
        let start = Instant::now();
        let event = link.server.recv().await.unwrap();
        assert!(matches!(event, Event::Disconnect { peer_id, data: 0 } if peer_id == server_id));
        let waited = start.elapsed().as_secs();
        assert!(expected.contains(&waited), "{waited} s");
        assert!(link.server.peer(server_id).is_none());
        assert_eq!(link.server.peers().count(), 0);
        let _ = id;
    }
}

#[tokio::test(start_paused = true)]
async fn both_sides_hear_of_a_disconnect() {
    // Also when the first disconnect or its answer is lost.
    for (lost_by_client, lost_by_server) in [(0, 0), (1, 0), (0, 1)] {
        let (mut link, id, server_id) = connected().await;
        for (socket, mut lost) in [
            (&link.client_socket, lost_by_client),
            (&link.server_socket, lost_by_server),
        ] {
            socket.drop_if(move |_| {
                let drop = lost > 0;
                lost -= i32::from(drop);
                drop
            });
        }
        link.client.disconnect(id, 7);
        let peer = link.client.peer_mut(id).unwrap();
        assert_eq!(peer.state(), PeerState::Disconnecting);
        let packet = Packet::new([1], PacketMode::ReliableSequenced);
        assert!(matches!(peer.send(0, packet), Err(Error::PeerNotConnected)));

        let (client, server) = run(&mut link, Duration::from_secs(10)).await;
        assert!(matches!(client[..], [Event::Disconnect { peer_id, .. }] if peer_id == id));
        assert!(
            matches!(server[..], [Event::Disconnect { peer_id, data: 7 }] if peer_id == server_id)
        );
        assert!(link.client.peer(id).is_none() && link.server.peer(server_id).is_none());

        // The place is free, and the old ID does not name the new connection.
        let new = link.client.connect(link.server_address, 1, 0).unwrap();
        assert_ne!(new, id);
        assert!(link.client.peer(id).is_none());
        let (client, server) = run(&mut link, Duration::from_secs(1)).await;
        assert!(matches!(client[..], [Event::Connect { peer_id, .. }] if peer_id == new));
        assert!(matches!(server[..], [Event::Connect { peer_id, .. }] if peer_id != server_id));
    }
}

#[tokio::test(start_paused = true)]
async fn disconnect_later_delivers_what_is_queued() {
    let (mut link, id, server_id) = connected().await;
    let mut first = true;
    link.client_socket
        .drop_if(move |_| std::mem::take(&mut first));
    send(&mut link, id, [1], PacketMode::ReliableSequenced);
    link.client.disconnect_later(id, 9);
    let (client, server) = run(&mut link, Duration::from_secs(2)).await;
    assert!(matches!(client[..], [Event::Disconnect { .. }]));
    assert!(matches!(
        server[..],
        [Event::Receive { .. }, Event::Disconnect { peer_id, data: 9 }] if peer_id == server_id
    ));
}

#[tokio::test(start_paused = true)]
async fn disconnect_now_tells_the_other_side_and_ends_the_events() {
    let (mut link, id, server_id) = connected().await;
    send(&mut link, id, [1], PacketMode::ReliableSequenced);
    send(&mut link, id, [2], PacketMode::ReliableSequenced);
    link.client.flush().await;
    let event = link.server.recv().await.unwrap();
    assert_eq!(received(&[event]), [[1]]);

    // The second packet already waits as an event.
    link.server.disconnect_now(server_id, 5);
    assert!(link.server.peer(server_id).is_none());
    // Nothing happens for a connection that ended.
    link.server.disconnect_now(server_id, 5);
    link.server.disconnect(server_id, 5);
    let (client, server) = run(&mut link, Duration::from_secs(1)).await;
    assert!(server.is_empty(), "{server:?}");
    assert!(matches!(client[..], [Event::Disconnect { peer_id, data: 5 }] if peer_id == id));
}

#[tokio::test(start_paused = true)]
async fn a_connection_that_never_completed_is_not_reported() {
    let mut link = link();
    link.client.connect(link.server_address, 1, 0).unwrap();
    link.client.flush().await;
    link.client_socket.drop_if(|_| true);
    let (client, server) = run(&mut link, Duration::from_secs(60)).await;
    // The client asked for it, and hears that it failed.
    assert!(matches!(client[..], [.., Event::Disconnect { .. }]));
    assert!(server.is_empty(), "{server:?}");
}

/// The client's first packets can overtake its acknowledgement of the VerifyConnect, or that one
/// gets lost. The server does not know the connection yet, and must not confirm what it drops.
#[tokio::test(start_paused = true)]
async fn packets_before_the_connection_is_confirmed_are_not_lost() {
    let mut link = link();
    let id = link.client.connect(link.server_address, 2, 42).unwrap();
    // Datagram 0 is the connect request, and datagram 1 confirms the VerifyConnect: lose that one.
    let mut count = 0;
    link.client_socket.drop_if(move |_| {
        count += 1;
        count == 2
    });
    let (mut client, mut server) = (Vec::new(), Vec::new());
    while client.is_empty() {
        let (c, s) = run(&mut link, Duration::from_millis(1)).await;
        client.extend(c);
        server.extend(s);
    }
    assert!(server.is_empty(), "{server:?}");
    run(&mut link, Duration::from_millis(1)).await;
    send(&mut link, id, [1], PacketMode::ReliableSequenced);
    // This one goes in fragments.
    send(&mut link, id, vec![2; 5000], PacketMode::ReliableSequenced);
    server.extend(run(&mut link, Duration::from_secs(10)).await.1);
    send(&mut link, id, [3], PacketMode::ReliableSequenced);
    server.extend(run(&mut link, Duration::from_secs(5)).await.1);
    assert!(
        matches!(server[0], Event::Connect { data: 42, .. }),
        "{server:?}"
    );
    assert_eq!(received(&server), [vec![1], vec![2; 5000], vec![3]]);
}
