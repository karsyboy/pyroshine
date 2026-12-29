//! Two hosts on a simulated network, for tests with paused time.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_enet::{Host, HostConfig, UdpSocketImpl};

pub const LATENCY: Duration = Duration::from_millis(10);

type Drop = Box<dyn FnMut(&[u8]) -> bool + Send>;

/// The datagrams on their way to one side.
#[derive(Default)]
struct Queue {
    datagrams: Mutex<VecDeque<(tokio::time::Instant, Vec<u8>)>>,
    arrived: Notify,
}

/// One end of the link. A datagram arrives [`LATENCY`] after it was sent.
pub struct Socket {
    address: SocketAddr,
    peer: SocketAddr,
    incoming: Arc<Queue>,
    outgoing: Arc<Queue>,
    /// Returns true for a datagram that this side sends and that gets lost.
    pub drop: Mutex<Drop>,
    pub sent: Mutex<Vec<Vec<u8>>>,
}

impl Socket {
    pub fn drop_if(&self, drop: impl FnMut(&[u8]) -> bool + Send + 'static) {
        *self.drop.lock().unwrap() = Box::new(drop);
    }

    pub fn sent_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl UdpSocketImpl for Socket {
    fn send_to<'a>(
        &'a self,
        buf: &'a [u8],
        _addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send + 'a>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(buf.to_vec());
            if !(self.drop.lock().unwrap())(buf) {
                let at = tokio::time::Instant::now() + LATENCY;
                let mut datagrams = self.outgoing.datagrams.lock().unwrap();
                datagrams.push_back((at, buf.to_vec()));
                self.outgoing.arrived.notify_one();
            }
            Ok(buf.len())
        })
    }

    fn recv_from<'a>(
        &'a self,
        buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = std::io::Result<(usize, SocketAddr)>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                let next = self.incoming.datagrams.lock().unwrap().front().map(|d| d.0);
                match next {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => {
                        self.incoming.arrived.notified().await;
                        continue;
                    }
                }
                let (_, data) = self.incoming.datagrams.lock().unwrap().pop_front().unwrap();
                buf[..data.len()].copy_from_slice(&data);
                return Ok((data.len(), self.peer));
            }
        })
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.address)
    }
}

/// A client and a server host with the sockets between them.
pub struct Link {
    pub client: Host,
    pub server: Host,
    pub client_socket: Arc<Socket>,
    pub server_socket: Arc<Socket>,
    pub server_address: SocketAddr,
}

pub fn link() -> Link {
    let (a, b): (Arc<Queue>, Arc<Queue>) = Default::default();
    let client_address: SocketAddr = ([10, 0, 0, 1], 1).into();
    let server_address: SocketAddr = ([10, 0, 0, 2], 2).into();
    let socket = |address, peer, incoming: &Arc<Queue>, outgoing: &Arc<Queue>| {
        Arc::new(Socket {
            address,
            peer,
            incoming: incoming.clone(),
            outgoing: outgoing.clone(),
            drop: Mutex::new(Box::new(|_: &[u8]| false)),
            sent: Mutex::default(),
        })
    };
    let client_socket = socket(client_address, server_address, &a, &b);
    let server_socket = socket(server_address, client_address, &b, &a);
    let config = HostConfig {
        channel_limit: 2,
        ..Default::default()
    };
    Link {
        client: Host::from_socket(client_socket.clone(), config.clone()).unwrap(),
        server: Host::from_socket(server_socket.clone(), config).unwrap(),
        client_socket,
        server_socket,
        server_address,
    }
}
