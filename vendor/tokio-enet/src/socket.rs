use std::future::poll_fn;
use std::net::SocketAddr;
use std::task::{Context, Poll};

use tokio::io::ReadBuf;

use crate::Error;

/// What a host sends and receives with instead of a socket that it binds itself
/// ([`crate::Host::with_socket`]). It may be more than a socket: the first datagrams may come from
/// somewhere else, for example.
pub trait DatagramSocket: Send + Sync {
    /// Receive a datagram into `buf`, and its sender. An error ends the host's service, apart
    /// from those by which a socket reports that its peer is gone.
    fn poll_recv_from(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<SocketAddr>>;

    /// Send a datagram to `address`.
    fn poll_send_to(
        &mut self,
        cx: &mut Context<'_>,
        data: &[u8],
        address: SocketAddr,
    ) -> Poll<std::io::Result<usize>>;

    /// Where it receives.
    fn local_addr(&self) -> std::io::Result<SocketAddr>;
}

/// The host's own UDP socket, created with SOCK_CLOEXEC and appropriate buffer sizes, or the one it
/// was given.
pub enum EnetSocket {
    Own(tokio::net::UdpSocket),
    Given(Box<dyn DatagramSocket>),
}

const RECEIVE_BUFFER_SIZE: usize = 256 * 1024;
const SEND_BUFFER_SIZE: usize = 256 * 1024;

impl EnetSocket {
    /// Create and bind a new UDP socket with SOCK_CLOEXEC and configured buffer sizes.
    pub fn bind(addr: SocketAddr) -> Result<Self, Error> {
        let domain = if addr.is_ipv4() {
            socket2::Domain::IPV4
        } else {
            socket2::Domain::IPV6
        };
        let socket =
            socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        socket.set_nonblocking(true)?;
        socket.set_reuse_address(true)?;
        socket.set_recv_buffer_size(RECEIVE_BUFFER_SIZE)?;
        socket.set_send_buffer_size(SEND_BUFFER_SIZE)?;
        if addr.is_ipv4() {
            socket.set_broadcast(true)?;
        }
        socket.bind(&addr.into())?;

        let std_socket: std::net::UdpSocket = socket.into();
        let tokio_socket = tokio::net::UdpSocket::from_std(std_socket)?;
        Ok(Self::Own(tokio_socket))
    }

    /// Send data to the given address.
    pub async fn send_to(&mut self, buf: &[u8], addr: SocketAddr) -> Result<usize, Error> {
        Ok(match self {
            Self::Own(socket) => socket.send_to(buf, addr).await?,
            Self::Given(socket) => poll_fn(|cx| socket.poll_send_to(cx, buf, addr)).await?,
        })
    }

    /// Receive data and the sender's address.
    pub async fn recv_from(&mut self, buf: &mut [u8]) -> Result<(usize, SocketAddr), Error> {
        Ok(match self {
            Self::Own(socket) => socket.recv_from(buf).await?,
            Self::Given(socket) => {
                let mut buf = ReadBuf::new(buf);
                let from = poll_fn(|cx| socket.poll_recv_from(cx, &mut buf)).await?;
                (buf.filled().len(), from)
            }
        })
    }

    /// Get the local address this socket is bound to.
    pub fn local_addr(&self) -> Result<SocketAddr, Error> {
        Ok(match self {
            Self::Own(socket) => socket.local_addr()?,
            Self::Given(socket) => socket.local_addr()?,
        })
    }
}
