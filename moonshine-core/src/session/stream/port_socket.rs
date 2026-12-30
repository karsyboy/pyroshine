//! The socket of a stream, which answers its client from the address that the client wrote to.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};

use tokio::io::ReadBuf;

use super::ReadableUdpSocket;
use super::addressed::{self, Source};

/// Senders remembered beside the client. ENet has as many peers.
const MAX_OTHERS: usize = 16;
/// The control stream's buffers, as ENet has them for a socket of its own.
const CONTROL_BUFFER: usize = 256 * 1024;

pub(crate) struct PortSocket {
	socket: ReadableUdpSocket,
	/// Bound to all addresses, so it tells where datagrams were sent to.
	tells: bool,
	client: Option<Sender>,
	/// Others that sent something. The last one is at the end.
	others: VecDeque<Sender>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sender {
	address: SocketAddr,
	/// The address of this PC.
	wrote_to: Option<Source>,
}

/// Sends as a [`PortSocket`] does, on another thread.
pub(crate) struct Duplicate(UdpSocket);

impl Duplicate {
	pub(crate) fn send(&self, data: &[u8], target: SocketAddr, from: Option<Source>) -> io::Result<usize> {
		addressed::send(&self.0, data, target, from)
	}
}

impl PortSocket {
	pub(crate) async fn bind(address: impl tokio::net::ToSocketAddrs) -> io::Result<Self> {
		Self::new(ReadableUdpSocket::bind(address).await?)
	}

	pub(crate) fn new(socket: ReadableUdpSocket) -> io::Result<Self> {
		Ok(Self {
			tells: addressed::tell_addresses(socket.as_std())?,
			socket,
			client: None,
			others: VecDeque::new(),
		})
	}

	pub(crate) fn readable(&self) -> &ReadableUdpSocket {
		&self.socket
	}

	pub(crate) fn as_std(&self) -> &UdpSocket {
		self.socket.as_std()
	}

	pub(crate) fn duplicate(&self) -> io::Result<Duplicate> {
		Ok(Duplicate(self.as_std().try_clone()?))
	}

	pub(crate) async fn recv_from(&mut self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
		let mut buf = ReadBuf::new(buf);
		let from = poll_fn(|cx| self.poll_recv_from(cx, &mut buf)).await?;
		Ok((buf.filled().len(), from))
	}

	fn poll_recv_from(&mut self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<SocketAddr>> {
		let tells = self.tells;
		let (length, address, wrote_to) = ready!(self.socket.poll_read(cx, |socket| {
			let buf = buf.initialize_unfilled();
			if tells {
				addressed::receive(socket, buf)
			} else {
				socket.recv_from(buf).map(|(length, from)| (length, from, None))
			}
		}))?;
		buf.advance(length);
		self.remember(Sender { address, wrote_to });
		Poll::Ready(Ok(address))
	}

	/// Others never push the client out. Nor does a datagram change where the client is answered from before
	/// [`Self::settle`]: anybody can write its address on one.
	fn remember(&mut self, sender: Sender) {
		if let Some(client) = &self.client
			&& (client.address, client.wrote_to) == (sender.address, sender.wrote_to)
		{
			self.others.retain(|other| other.address != sender.address);
			return;
		}
		if self.others.back() == Some(&sender) {
			return;
		}
		self.others.retain(|known| known.address != sender.address);
		if self.others.len() == MAX_OTHERS {
			self.others.pop_front();
		}
		self.others.push_back(sender);
	}

	/// `address`, from which a datagram came, proved to be the client's.
	pub(crate) fn settle(&mut self, address: SocketAddr) {
		if let Some(index) = self.others.iter().position(|sender| sender.address == address) {
			let last = std::mem::replace(&mut self.client, self.others.remove(index));
			// It may still get its goodbye.
			if let Some(last) = last.filter(|last| last.address != address) {
				self.remember(last);
			}
		}
	}

	/// The address of this PC that `target` wrote to, to answer from. `None`: the route decides.
	pub(crate) fn source_for(&self, target: SocketAddr) -> Option<Source> {
		let mut known = self.client.iter().chain(self.others.iter().rev());
		known.find(|sender| sender.address == target)?.wrote_to
	}

	/// This PC does not have the address any longer that `target` wrote to.
	pub(crate) fn forget_source_for(&mut self, target: SocketAddr) {
		let known = self.client.iter_mut().chain(&mut self.others);
		for sender in known.filter(|sender| sender.address == target) {
			sender.wrote_to = None;
		}
	}

	/// `target` wrote to `address`, and is the client.
	#[cfg(test)]
	pub(crate) fn pretend_wrote_to(&mut self, target: SocketAddr, address: Option<Source>) {
		self.remember(Sender {
			address: target,
			wrote_to: address,
		});
		self.settle(target);
	}

	pub(crate) async fn send_to(&self, data: &[u8], target: SocketAddr) -> io::Result<usize> {
		let from = self.source_for(target);
		let send = || addressed::send(self.as_std(), data, target, from);
		match send() {
			Err(error) if error.kind() == io::ErrorKind::WouldBlock => self.socket.async_write_io(send).await,
			result => result,
		}
	}

	fn poll_send_to(&mut self, cx: &mut Context<'_>, data: &[u8], target: SocketAddr) -> Poll<io::Result<usize>> {
		let from = self.source_for(target);
		self.socket
			.poll_write(cx, |socket| addressed::send(socket, data, target, from))
	}
}

impl AsRawFd for PortSocket {
	fn as_raw_fd(&self) -> RawFd {
		self.socket.as_raw_fd()
	}
}

/// The control stream's: ENet has one end of it, the control stream the other.
#[derive(Clone)]
pub(crate) struct ControlSocket(Arc<Mutex<PortSocket>>);

impl ControlSocket {
	pub(crate) fn bind(address: SocketAddr) -> io::Result<Self> {
		let socket = addressed::bind(address, CONTROL_BUFFER)?;
		let socket = PortSocket::new(ReadableUdpSocket::from_std_both_ways(socket)?)?;
		Ok(Self(Arc::new(Mutex::new(socket))))
	}

	fn lock(&self) -> MutexGuard<'_, PortSocket> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// See [`PortSocket::settle`].
	pub(crate) fn settle(&self, client: SocketAddr) {
		self.lock().settle(client);
	}
}

type Io<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

/// ENet drops these futures whenever the control stream does something else. Both may be dropped at any time: a datagram
/// is taken or sent only by the poll that completes them.
impl tokio_enet::UdpSocketImpl for ControlSocket {
	fn recv_from<'a>(&'a self, buf: &'a mut [u8]) -> Io<'a, (usize, SocketAddr)> {
		let mut buf = ReadBuf::new(buf);
		Box::pin(poll_fn(move |cx| {
			let from = ready!(self.lock().poll_recv_from(cx, &mut buf))?;
			Poll::Ready(Ok((buf.filled().len(), from)))
		}))
	}

	fn send_to<'a>(&'a self, data: &'a [u8], address: SocketAddr) -> Io<'a, usize> {
		Box::pin(poll_fn(move |cx| self.lock().poll_send_to(cx, data, address)))
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.lock().as_std().local_addr()
	}
}

#[cfg(test)]
mod tests {
	use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV6};
	use std::time::Duration;

	use socket2::SockRef;
	use tokio_enet::UdpSocketImpl;

	use super::*;

	/// All of 127.0.0.0/8 is this PC. The route to 127.0.0.1 starts with 127.0.0.1.
	const SECOND: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

	fn client(address: impl Into<IpAddr>) -> UdpSocket {
		let socket = UdpSocket::bind((address.into(), 0)).unwrap();
		socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
		socket
	}

	/// The client, which hears only from the address that it wrote to.
	async fn heard(socket: &mut PortSocket, client: &UdpSocket, to: SocketAddr) {
		client.connect(to).unwrap();
		client.send(b"ping").unwrap();
		let mut buf = [0; 16];
		let (length, from) = socket.recv_from(&mut buf).await.unwrap();
		assert_eq!(&buf[..length], b"ping");
		for settled in [false, true] {
			if settled {
				socket.settle(from);
			}
			socket.send_to(b"answer", from).await.unwrap();
			let sent = socket.duplicate().unwrap().send(b"copy", from, socket.source_for(from));
			assert_eq!(sent.unwrap(), 4);
			for expected in [&b"answer"[..], b"copy"] {
				let length = client.recv(&mut buf).unwrap();
				assert_eq!(&buf[..length], expected, "to {to}, settled: {settled}");
			}
		}
	}

	#[tokio::test]
	async fn the_client_hears_from_the_address_that_it_wrote_to() {
		for bound in ["0.0.0.0:0", "[::]:0", "127.0.0.2:0"] {
			let mut socket = PortSocket::bind(bound).await.unwrap();
			let port = socket.as_std().local_addr().unwrap().port();
			for _ in 0..2 {
				heard(&mut socket, &client(Ipv4Addr::LOCALHOST), (SECOND, port).into()).await;
			}
			if bound.starts_with('[') && UdpSocket::bind("[::1]:0").is_ok() {
				heard(
					&mut socket,
					&client(Ipv6Addr::LOCALHOST),
					(Ipv6Addr::LOCALHOST, port).into(),
				)
				.await;
			}
		}
	}

	#[tokio::test]
	async fn others_do_not_push_the_client_out() {
		let mut socket = PortSocket::bind("[::]:0").await.unwrap();
		let port = socket.as_std().local_addr().unwrap().port();
		let real = client(Ipv4Addr::LOCALHOST);
		heard(&mut socket, &real, (SECOND, port).into()).await;
		let mut buf = [0; 16];
		for _ in 0..MAX_OTHERS * 2 {
			client(Ipv4Addr::LOCALHOST)
				.send_to(b"other", (Ipv4Addr::LOCALHOST, port))
				.unwrap();
			socket.recv_from(&mut buf).await.unwrap();
		}
		assert_eq!(socket.others.len(), MAX_OTHERS);
		let address = socket.client.unwrap().address;
		assert_eq!(address.port(), real.local_addr().unwrap().port());
		assert_eq!(socket.source_for(address).map(Source::ip), Some(SECOND.into()));
	}

	/// The one that the client uses only changes with a datagram that proved to be the client's.
	#[tokio::test]
	async fn an_unproven_datagram_does_not_change_the_answers() {
		let mut socket = PortSocket::bind("[::]:0").await.unwrap();
		let port = socket.as_std().local_addr().unwrap().port();
		let real = client(Ipv4Addr::LOCALHOST);
		let (first, second) = (IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V4(SECOND));
		let mut from = None;
		for (to, settle, source) in [
			(first, true, first),
			(second, false, first),
			(first, true, first),
			(second, true, second),
		] {
			real.send_to(b"x", (to, port)).unwrap();
			let address = socket.recv_from(&mut [0; 16]).await.unwrap().1;
			if settle {
				socket.settle(address);
			}
			assert_eq!(
				socket.source_for(address).map(Source::ip),
				Some(source),
				"after one to {to}"
			);
			assert_eq!(*from.get_or_insert(address), address);
		}
	}

	/// The stream goes on from the address that the PC still has.
	#[tokio::test]
	async fn an_address_that_is_gone_does_not_stop_the_stream() {
		let socket = PortSocket::bind("[::]:0").await.unwrap();
		let real = client(Ipv4Addr::LOCALHOST);
		let target = SocketAddr::new(
			Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(),
			real.local_addr().unwrap().port(),
		);
		let gone = Source::new(Ipv4Addr::new(192, 0, 2, 9).into(), 0);
		assert_eq!(socket.duplicate().unwrap().send(b"answer", target, gone).unwrap(), 6);
		assert_eq!(real.recv(&mut [0; 16]).unwrap(), 6);
	}

	/// Nothing can be sent from these, but whoever wrote to them can be answered.
	#[tokio::test]
	async fn a_datagram_to_many_is_answered_from_an_address_of_its_own() {
		let everybody = Ipv4Addr::new(127, 255, 255, 255);
		let all_hosts = Ipv4Addr::new(224, 0, 0, 1);
		for bound in ["0.0.0.0:0", "[::]:0"] {
			let mut socket = PortSocket::bind(bound).await.unwrap();
			let port = socket.as_std().local_addr().unwrap().port();
			// An IPv6 socket gets no IPv4 multicast.
			let many = if bound.starts_with('[') {
				&[everybody][..]
			} else {
				&[everybody, all_hosts]
			};
			for &to in many {
				let sender = client(Ipv4Addr::LOCALHOST);
				sender.set_broadcast(true).unwrap();
				SockRef::from(&sender)
					.set_multicast_if_v4(&Ipv4Addr::LOCALHOST)
					.unwrap();
				sender.send_to(b"ping", (to, port)).unwrap();
				answers(&mut socket, &sender).await;
			}
		}
	}

	async fn answers(socket: &mut PortSocket, sender: &UdpSocket) {
		let mut buf = [0; 16];
		let received = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf)).await;
		let (_, from) = received.expect("it arrives").unwrap();
		assert_eq!(
			socket.source_for(from).map(Source::ip),
			Some(Ipv4Addr::LOCALHOST.into())
		);
		socket.send_to(b"answer", from).await.unwrap();
		assert_eq!(sender.recv(&mut buf).unwrap(), 6);
	}

	/// The interface of a link-local address goes with it, unless the client's address has it.
	#[test]
	fn a_link_local_source_needs_its_interface() {
		let link_local = Source::new("fe80::1".parse().unwrap(), 3).unwrap();
		assert!(link_local.needs_interface("[2001:db8::2]:5".parse().unwrap()));
		assert!(!link_local.needs_interface(SocketAddrV6::new("fe80::2".parse().unwrap(), 5, 0, 3).into()));
		let global = Source::new("2001:db8::1".parse().unwrap(), 3).unwrap();
		assert!(!global.needs_interface("[2001:db8::2]:5".parse().unwrap()));
		assert_eq!(Source::new("ff02::1".parse().unwrap(), 3), None);
		assert_eq!(Source::new("::ffff:0.0.0.0".parse().unwrap(), 3), None);
	}

	/// ENet waits for a datagram and gives up waiting all the time.
	#[tokio::test]
	async fn giving_up_a_receive_loses_no_datagram() {
		let socket = ControlSocket::bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
		let sender = client(Ipv4Addr::LOCALHOST);
		sender.connect(socket.local_addr().unwrap()).unwrap();
		for number in 0..100u8 {
			let mut buf = [0; 16];
			let early = tokio::time::timeout(Duration::from_micros(100), socket.recv_from(&mut buf)).await;
			assert!(early.is_err(), "{early:?}");
			sender.send(&[number]).unwrap();
			let received = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf)).await;
			assert_eq!(received.expect("it arrives").unwrap().0, 1);
			assert_eq!(buf[0], number);
		}
	}
}
