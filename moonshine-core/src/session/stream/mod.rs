use serde::Deserialize;
use serde::Serialize;

use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::video::VideoStreamConfig;

pub(crate) mod addressed;
pub mod audio;
pub(crate) mod cipher;
pub mod control;
pub(crate) mod counters;
pub mod encryption;
pub(crate) mod port_socket;
pub(crate) mod qos;
pub mod video;

#[cfg(test)]
pub(crate) mod test_support;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamConfig {
	/// Port to bind the RTSP server to.
	pub port: u16,

	/// Sunshine-compatible LAN video encryption policy (0, 1 or 2).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lan_encryption_mode: Option<u8>,
	/// Sunshine-compatible WAN video encryption policy (0, 1 or 2).
	#[serde(skip_serializing_if = "Option::is_none")]
	pub wan_encryption_mode: Option<u8>,

	/// Configuration for the video stream.
	pub video: VideoStreamConfig,

	/// Configuration for the audio stream.
	pub audio: AudioStreamConfig,

	/// Configuration for the control stream.
	pub control: ControlStreamConfig,

	/// Seconds the active client may go without a control ping before it is
	/// treated as gone. Its input is released and media delivery paused, but
	/// the session and application keep running for a later resume.
	pub timeout: u64,

	/// Seconds after the client left until the application is paused; 0 never
	/// does. Game Mode only.
	pub pause_after_disconnect_secs: u64,

	/// Seconds after the client left until the session and its application are
	/// ended; 0 never does. Game Mode only.
	pub close_after_disconnect_secs: u64,

	/// Let a client cover the stream until the application's window is in front.
	/// Game Mode only.
	pub launch_curtain: bool,
}

impl Default for StreamConfig {
	fn default() -> Self {
		Self {
			port: 48010,
			lan_encryption_mode: None,
			wan_encryption_mode: None,
			video: Default::default(),
			audio: Default::default(),
			control: Default::default(),
			timeout: 60,
			pause_after_disconnect_secs: 0,
			close_after_disconnect_secs: 0,
			launch_curtain: false,
		}
	}
}

impl StreamConfig {
	/// Explicit policies take precedence over the legacy video encryption opt-in.
	pub fn encryption_policy(&self) -> encryption::EncryptionPolicy {
		encryption::EncryptionPolicy::new(
			self.lan_encryption_mode.unwrap_or(u8::from(self.video.encrypt)),
			self.wan_encryption_mode.unwrap_or(1),
		)
	}
}

/// Whether a client can currently receive a stream's media (review
/// 2026-10-05 PERF-001). Each packet handler clears it on every pause (client
/// detached or reconnecting). Video demand requires an activated epoch, StartB
/// and the current client's discovered endpoint; audio enables it at activation. While it is
/// clear, the video encoder requests no captures and replays nothing, and the
/// audio encoder recycles PCM without encoding it, so capture, conversion,
/// encoding and packetization stop after in-flight work drains. The compositor
/// keeps presenting to the application and the Pulse server keeps serving it.
///
/// It also wakes an encoder that sleeps while demand is clear: changing demand,
/// and [`MediaDemand::wake`] for any other command the encoder must see (epoch
/// activation, start, stop), end [`MediaDemand::wait_for_wake`].
#[derive(Clone, Debug)]
pub(crate) struct MediaDemand(std::sync::Arc<DemandState>);

#[derive(Debug)]
struct DemandState {
	wanted: std::sync::atomic::AtomicBool,
	/// Wakes so far; a waiter compares it with the count it last saw, so a wake
	/// between its check and its wait is never lost.
	wakes: std::sync::Mutex<u64>,
	woken: std::sync::Condvar,
}

impl MediaDemand {
	pub(crate) fn new() -> Self {
		Self(std::sync::Arc::new(DemandState {
			wanted: std::sync::atomic::AtomicBool::new(true),
			wakes: std::sync::Mutex::new(0),
			woken: std::sync::Condvar::new(),
		}))
	}

	pub(crate) fn wanted(&self) -> bool {
		self.0.wanted.load(std::sync::atomic::Ordering::Acquire)
	}

	pub(crate) fn set(&self, wanted: bool) {
		if self.0.wanted.swap(wanted, std::sync::atomic::Ordering::AcqRel) != wanted {
			self.wake();
		}
	}

	/// Wake a sleeping encoder so it re-reads its commands.
	pub(crate) fn wake(&self) {
		*self.0.wakes.lock().unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
		self.0.woken.notify_all();
	}

	/// The wake count to pass to [`Self::wait_for_wake`], read before the
	/// caller checks the state it would otherwise sleep on.
	pub(crate) fn wakes(&self) -> u64 {
		*self.0.wakes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Sleep until a wake after `seen` or `timeout`.
	pub(crate) fn wait_for_wake(&self, seen: u64, timeout: std::time::Duration) {
		let guard = self.0.wakes.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		let _ = self
			.0
			.woken
			.wait_timeout_while(guard, timeout, |wakes| *wakes == seen)
			.unwrap_or_else(std::sync::PoisonError::into_inner);
	}
}

/// UDP socket registered in Tokio's epoll reactor for `READABLE` interest only.
///
/// `tokio::net::UdpSocket` unconditionally registers `EPOLLIN | EPOLLOUT`. When
/// media threads (`video-tx`, `audio-encode`) submit ~2,000+ datagrams/s, every
/// kernel TX completion triggers `sock_def_write_space` -> `EPOLLOUT` and wakes
/// idle Tokio worker threads out of `epoll_wait` even though nothing is awaiting
/// writability. Keeping only `READABLE` on the persistent registration lets the
/// kernel filter `EPOLLOUT` in `ep_poll_callback` while rare `WouldBlock` sends
/// still wait on writability explicitly.
pub(crate) struct ReadableUdpSocket {
	inner: tokio::io::unix::AsyncFd<std::net::UdpSocket>,
}

impl ReadableUdpSocket {
	pub(crate) async fn bind(addr: impl tokio::net::ToSocketAddrs) -> std::io::Result<Self> {
		let socket = tokio::net::UdpSocket::bind(addr).await?;
		Self::from_tokio(socket)
	}

	pub(crate) fn from_tokio(socket: tokio::net::UdpSocket) -> std::io::Result<Self> {
		Self::registered(socket.into_std()?, tokio::io::Interest::READABLE)
	}

	/// One that [`Self::poll_write`] works with. Only for streams that send little.
	pub(crate) fn from_std_both_ways(socket: std::net::UdpSocket) -> std::io::Result<Self> {
		Self::registered(socket, tokio::io::Interest::READABLE.add(tokio::io::Interest::WRITABLE))
	}

	fn registered(socket: std::net::UdpSocket, interest: tokio::io::Interest) -> std::io::Result<Self> {
		socket.set_nonblocking(true)?;
		// SAFETY: `inner` owns the socket for as long as it is registered and is
		// only ever borrowed immutably, so the descriptor is never closed or replaced.
		let inner = unsafe { tokio::io::unix::AsyncFd::register_with_interest(socket, interest)? };
		Ok(Self { inner })
	}

	pub(crate) fn as_std(&self) -> &std::net::UdpSocket {
		self.inner.get_ref()
	}

	/// `receive` something once there is something.
	pub(crate) fn poll_read<R>(
		&self,
		cx: &mut std::task::Context<'_>,
		mut receive: impl FnMut(&std::net::UdpSocket) -> std::io::Result<R>,
	) -> std::task::Poll<std::io::Result<R>> {
		loop {
			let mut ready = std::task::ready!(self.inner.poll_read_ready(cx))?;
			if let Ok(received) = ready.try_io(|socket| receive(socket.get_ref())) {
				return std::task::Poll::Ready(received);
			}
		}
	}

	/// `send` something once there is room. Only for a socket made with [`Self::from_std_both_ways`].
	pub(crate) fn poll_write<R>(
		&self,
		cx: &mut std::task::Context<'_>,
		mut send: impl FnMut(&std::net::UdpSocket) -> std::io::Result<R>,
	) -> std::task::Poll<std::io::Result<R>> {
		loop {
			let mut ready = std::task::ready!(self.inner.poll_write_ready(cx))?;
			if let Ok(sent) = ready.try_io(|socket| send(socket.get_ref())) {
				return std::task::Poll::Ready(sent);
			}
		}
	}

	/// Wait for writability on a temporary duplicated descriptor so `EPOLLOUT`
	/// is removed as soon as the rare `WouldBlock` stall clears.
	pub(crate) async fn async_write_io<R>(&self, mut send: impl FnMut() -> std::io::Result<R>) -> std::io::Result<R> {
		let dup = self.inner.get_ref().try_clone()?;
		// SAFETY: `writable` owns the duplicate until this function returns.
		let writable = unsafe { tokio::io::unix::AsyncFd::register_with_interest(dup, tokio::io::Interest::WRITABLE)? };
		writable.async_io(tokio::io::Interest::WRITABLE, |_| send()).await
	}
}

impl std::os::fd::AsRawFd for ReadableUdpSocket {
	fn as_raw_fd(&self) -> std::os::fd::RawFd {
		self.inner.as_raw_fd()
	}
}

#[cfg(test)]
mod readable_udp_tests {
	use super::ReadableUdpSocket;
	use super::port_socket::PortSocket;

	#[tokio::test]
	async fn a_blocked_send_clears_stale_readiness_and_waits_until_success() {
		use std::cell::Cell;
		use std::future::Future;
		use std::os::fd::OwnedFd;
		use std::os::unix::net::UnixDatagram;
		use std::task::{Context, Poll, Waker};

		// UDP loopback normally drops packets instead of filling the send queue.
		// A Unix datagram pair supplies deterministic kernel backpressure; Tokio's
		// fd readiness tracking is the same. Use only raw I/O on this test fd.
		let (sender, receiver) = UnixDatagram::pair().unwrap();
		sender.set_nonblocking(true).unwrap();
		receiver.set_nonblocking(true).unwrap();
		let socket = ReadableUdpSocket::from_tokio(
			tokio::net::UdpSocket::from_std(std::net::UdpSocket::from(OwnedFd::from(sender.try_clone().unwrap())))
				.unwrap(),
		)
		.unwrap();
		// SAFETY: `watcher` owns the duplicate until the end of the test.
		let watcher = unsafe {
			tokio::io::unix::AsyncFd::register_with_interest(sender.try_clone().unwrap(), tokio::io::Interest::WRITABLE)
		}
		.unwrap();
		let fill = || loop {
			match sender.send(&[0; 1024]) {
				Ok(_) => {},
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
				Err(e) => panic!("filling datagram queue: {e}"),
			}
		};
		let drain = || loop {
			match receiver.recv(&mut [0; 1024]) {
				Ok(_) => {},
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
				Err(e) => panic!("draining datagram queue: {e}"),
			}
		};
		fill();
		let attempts = Cell::new(0);
		let mut send = std::pin::pin!(socket.async_write_io(|| {
			attempts.set(attempts.get() + 1);
			// Fail promptly if a regression starts spinning inside a single poll.
			assert!(attempts.get() <= 16, "raw send spun on stale readiness");
			sender.send(&[1])
		}));
		let mut cx = Context::from_waker(Waker::noop());
		for expected_attempts in 0..=2 {
			for _ in 0..1000 {
				assert!(send.as_mut().poll(&mut cx).is_pending());
			}
			assert_eq!(
				attempts.get(),
				expected_attempts,
				"retry must await a new readiness event"
			);
			drain();
			// Let the reactor process the kernel writable event on our dup fd.
			let mut guard = watcher.writable().await.unwrap();
			guard.clear_ready();
			tokio::task::yield_now().await;
			if expected_attempts < 2 {
				fill();
			}
		}
		assert!(matches!(send.as_mut().poll(&mut cx), Poll::Ready(Ok(1))));
		assert_eq!(attempts.get(), 3);
	}

	#[tokio::test]
	async fn readable_udp_socket_sends_and_receives_without_epollout() {
		let mut receiver = PortSocket::bind("127.0.0.1:0").await.unwrap();
		let sender = PortSocket::bind("127.0.0.1:0").await.unwrap();
		let dest = receiver.as_std().local_addr().unwrap();

		assert_eq!(sender.send_to(b"PING", dest).await.unwrap(), 4);
		let mut buf = [0u8; 16];
		let (len, from) = receiver.recv_from(&mut buf).await.unwrap();
		assert_eq!(&buf[..len], b"PING");
		assert_eq!(from, sender.as_std().local_addr().unwrap());

		#[cfg(target_os = "linux")]
		{
			use std::os::fd::AsRawFd;
			let target_fds = [receiver.as_raw_fd(), sender.as_raw_fd()];
			let mut matched = 0usize;
			for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
				let Ok(link) = std::fs::read_link(entry.path()) else {
					continue;
				};
				if !link.to_string_lossy().contains("eventpoll") {
					continue;
				}
				let fdinfo_path = std::path::PathBuf::from("/proc/self/fdinfo").join(entry.file_name());
				let Ok(fdinfo) = std::fs::read_to_string(fdinfo_path) else {
					continue;
				};
				for line in fdinfo.lines() {
					let mut parts = line.split_whitespace();
					if parts.next() != Some("tfd:") {
						continue;
					}
					let Ok(tfd) = parts.next().unwrap_or_default().parse::<i32>() else {
						continue;
					};
					if !target_fds.contains(&tfd) {
						continue;
					}
					let events_hex = parts
						.skip_while(|part| *part != "events:")
						.nth(1)
						.expect("epoll fdinfo must report events");
					let events = u32::from_str_radix(events_hex, 16).unwrap();
					assert_eq!(
						events & (libc::EPOLLOUT as u32),
						0,
						"ReadableUdpSocket tfd {tfd} unexpectedly registered EPOLLOUT (events=0x{events:x})"
					);
					matched += 1;
				}
			}
			assert!(
				matched >= 2,
				"expected both ReadableUdpSocket fds in /proc/self/fdinfo, found {matched}"
			);
		}
	}
}
