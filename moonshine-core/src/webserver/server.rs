//! Listeners and connections of the HTTP and HTTPS servers.

use crate::{
	ShutdownReason,
	ingress::{ActivityIo, ConnectionActivity, Ingress},
	tls::TlsAcceptor,
};
use hyper::service::service_fn;
use hyper_util::rt::tokio::{TokioIo, TokioTimer};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use tokio::net::TcpListener;

use super::Webserver;
use super::server_info::get_mac_address;

/// Concurrent connections per HTTP/HTTPS listener. Moonlight uses a handful
/// (server polling, app list, a few parallel box-art downloads).
pub(super) const MAX_HTTP_CONNECTIONS: usize = 64;

/// Hyper read buffer bound per connection. Pairing requests carry a hex PEM
/// certificate in the query string, which fits comfortably.
const MAX_HTTP_BUFFER_BYTES: usize = 64 * 1024;

/// Deadlines applied to every accepted HTTP/HTTPS connection.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WebLimits {
	/// Time for a client to complete the TLS handshake.
	pub tls_handshake_timeout: std::time::Duration,
	/// Time to receive request headers. Hyper also applies it while a keep-alive
	/// connection waits for the next request, bounding idle connections.
	pub header_read_timeout: std::time::Duration,
	/// Time an operator has to approve a pairing request.
	pub pairing_approval_timeout: std::time::Duration,
}

impl Default for WebLimits {
	fn default() -> Self {
		Self {
			tls_handshake_timeout: std::time::Duration::from_secs(10),
			header_read_timeout: std::time::Duration::from_secs(30),
			pairing_approval_timeout: std::time::Duration::from_secs(300),
		}
	}
}

impl Webserver {
	/// Run a listener until global shutdown; a listener failure shuts down the server.
	pub(super) fn spawn_listener(
		&self,
		name: &'static str,
		address: SocketAddr,
		tls: Option<std::sync::Arc<TlsAcceptor>>,
		reason: ShutdownReason,
	) {
		let server = self.clone();
		tokio::spawn(async move {
			let shutdown = server.shutdown.clone();
			let _ = shutdown
				.wrap_cancel(shutdown.wrap_trigger_shutdown(reason, async move {
					let listener = bind_listener(address)
						.map_err(|e| tracing::error!("Failed to bind to address {address}: {e}"))?;
					tracing::debug!("{name} server listening for connections on {address}");
					let ingress =
						Ingress::new(name, MAX_HTTP_CONNECTIONS, server.shutdown.clone()).with_idle_eviction();
					server.serve_listener(listener, tls, ingress).await
				}))
				.await;
			tracing::debug!("{name} server shutting down.");
		});
	}

	/// Accept connections. Each one, including its TLS handshake, runs in its own
	/// bounded and cancellable task so a stalled client cannot block the others.
	pub(super) async fn serve_listener(
		&self,
		listener: TcpListener,
		tls: Option<std::sync::Arc<TlsAcceptor>>,
		ingress: Ingress,
	) -> Result<(), ()> {
		loop {
			let (connection, address) = listener
				.accept()
				.await
				.map_err(|e| tracing::error!("Failed to accept connection: {e}"))?;
			tracing::trace!("Accepted connection from {address}.");

			let Some(permit) = ingress.admit(address) else {
				continue;
			};
			let server = self.clone();
			let tls = tls.clone();
			let activity = permit.activity();
			permit.spawn(async move { server.serve_connection(connection, address, tls, activity).await });
		}
	}

	async fn serve_connection(
		&self,
		connection: tokio::net::TcpStream,
		address: SocketAddr,
		tls: Option<std::sync::Arc<TlsAcceptor>>,
		activity: std::sync::Arc<ConnectionActivity>,
	) {
		let peer_address = unmap_v4_mapped(address);
		let local_address = connection.local_addr().ok().map(unmap_v4_mapped);
		let mac_address = local_address.and_then(|address| get_mac_address(address.ip()).unwrap_or(None));
		let connection = ActivityIo::new(connection, activity.clone());

		let Some(acceptor) = tls else {
			self.serve_http(
				TokioIo::new(connection),
				local_address,
				peer_address,
				mac_address,
				false,
				None,
				activity,
			)
			.await;
			return;
		};

		let connection = match tokio::time::timeout(
			self.limits.tls_handshake_timeout,
			acceptor.accept(connection, peer_address),
		)
		.await
		{
			Ok(Ok(connection)) => connection,
			Ok(Err(())) => return,
			Err(_) => {
				tracing::debug!("TLS handshake from {peer_address} timed out.");
				return;
			},
		};

		// Extract peer certificate fingerprint from TLS connection for mTLS verification.
		let peer_cert_fingerprint = connection
			.get_ref()
			.1
			.peer_certificates()
			.and_then(|certs| certs.first())
			.map(|cert| hex::encode(Sha256::digest(cert.as_ref())));

		self.serve_http(
			TokioIo::new(connection),
			local_address,
			peer_address,
			mac_address,
			true,
			peer_cert_fingerprint,
			activity,
		)
		.await;
	}

	/// Serve HTTP/1.1 requests on an established (optionally TLS) connection.
	#[allow(clippy::too_many_arguments)]
	pub(super) async fn serve_http<I>(
		&self,
		io: I,
		local_address: Option<SocketAddr>,
		peer_address: SocketAddr,
		mac_address: Option<String>,
		https: bool,
		peer_cert_fingerprint: Option<String>,
		activity: std::sync::Arc<ConnectionActivity>,
	) where
		I: hyper::rt::Read + hyper::rt::Write + Unpin,
	{
		let _ = hyper::server::conn::http1::Builder::new()
			.timer(TokioTimer::new())
			.header_read_timeout(self.limits.header_read_timeout)
			.max_buf_size(MAX_HTTP_BUFFER_BYTES)
			.serve_connection(
				io,
				service_fn(|request| {
					// In progress until the response is produced: a waiting
					// request (a pairing PIN, an app launch) is never evicted.
					let request_guard = activity.request();
					let response = self.serve(
						request,
						local_address,
						peer_address,
						mac_address.clone(),
						https,
						peer_cert_fingerprint.clone(),
					);
					async move {
						let response = response.await;
						drop(request_guard);
						response
					}
				}),
			)
			.await;
	}
}

pub(super) fn resolve_listen_address(address: &str, port: u16) -> Result<SocketAddr, ()> {
	(address, port)
		.to_socket_addrs()
		.map_err(|e| tracing::error!("Failed to resolve address '{address}' port {port}: {e}"))?
		.next()
		.ok_or_else(|| tracing::error!("Failed to resolve address '{address}' port {port}"))
}

/// Address of the loopback listener for operator revocation, needed only when
/// the configured HTTP listener cannot accept loopback connections.
pub(super) fn operator_listen_address(http_address: SocketAddr) -> Option<SocketAddr> {
	let ip = http_address.ip();
	if ip.is_unspecified() || ip.to_canonical().is_loopback() {
		return None;
	}
	Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), http_address.port()))
}

/// Bind a TCP listener for the webserver. When the address is IPv6 we disable
/// `IPV6_V6ONLY` so the single socket also accepts IPv4-mapped connections. This
/// lets clients reach us over whichever family mDNS advertised (avahi publishes
/// both an A and AAAA record), avoiding the "online/offline" flip-flop that
/// happens when one family has no listener.
pub(super) fn bind_listener(address: SocketAddr) -> std::io::Result<TcpListener> {
	let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
	if address.is_ipv6() {
		socket.set_only_v6(false)?;
	}
	socket.set_reuse_address(true)?;
	socket.bind(&address.into())?;
	socket.listen(1024)?;
	socket.set_nonblocking(true)?;
	TcpListener::from_std(socket.into())
}

/// Collapse an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) back to plain IPv4.
/// Connections arriving over IPv4 on a dual-stack socket report such an address;
/// normalizing keeps MAC lookups and session URLs using the real IPv4 address.
fn unmap_v4_mapped(addr: SocketAddr) -> SocketAddr {
	match addr.ip() {
		IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
			Some(v4) => SocketAddr::new(IpAddr::V4(v4), addr.port()),
			None => addr,
		},
		IpAddr::V4(_) => addr,
	}
}
