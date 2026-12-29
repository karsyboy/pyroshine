use std::time::Duration;

use tokio::time::timeout;
use tokio_enet::{Event, Host, HostConfig, Packet, PacketMode};

/// Every packet arrives when unreliable ones, whole and in fragments, are sent after reliable ones.
#[tokio::test]
async fn unreliable_packets_arrive_after_reliable_ones() {
    use PacketMode::{ReliableSequenced, UnreliableFragment, UnreliableSequenced};
    let host = |peer_count| {
        let config = HostConfig {
            peer_count,
            channel_limit: 1,
            ..Default::default()
        };
        Host::bind("127.0.0.1:0".parse().unwrap(), config).unwrap()
    };
    let (mut server, mut client) = (host(4), host(1));
    let peer = client.connect(server.local_addr().unwrap(), 1, 0).unwrap();

    let wait = Duration::from_secs(5);
    let both = async {
        let (mut on_client, mut on_server) = (false, false);
        while !(on_client && on_server) {
            tokio::select! {
                event = client.recv() => on_client |= matches!(event, Ok(Event::Connect { .. })),
                event = server.recv() => on_server |= matches!(event, Ok(Event::Connect { .. })),
            }
        }
    };
    timeout(wait, both).await.unwrap();

    let packets = [
        (UnreliableSequenced, 10),
        (ReliableSequenced, 11),
        (UnreliableSequenced, 12),
        (UnreliableFragment, 4000),
        (ReliableSequenced, 13),
        (UnreliableFragment, 5000),
        (UnreliableSequenced, 14),
    ];
    let mut missing = Vec::new();
    for (index, (mode, size)) in packets.into_iter().enumerate() {
        let data = vec![index as u8; size];
        let to = client.peer_mut(peer).unwrap();
        to.send(0, Packet::new(data.clone(), mode)).unwrap();
        let event = async {
            tokio::select! {
                event = client.recv() => panic!("{event:?}"),
                event = server.recv() => event.unwrap(),
            }
        };
        match timeout(Duration::from_millis(500), event).await {
            Ok(Event::Receive { packet, .. }) => assert_eq!(packet.data(), data),
            other => missing.push((index, mode, size, other)),
        }
    }
    assert!(missing.is_empty(), "lost: {missing:?}");
}
