//! A client's test of the way to it, with UDP packets shaped as a video stream: at which pace
//! do whole frames arrive, and do jumbo packets?
//!
//! The client sends its token to the host's socket. Only the address that asked over HTTPS
//! can start the packets that way, and they go to the port the token came from. They leave
//! through the stream's own sender, so they are paced, grouped and never fragmented as the
//! stream's are. A packet is the token, its number (u32, big-endian) and filler, together
//! [`FRAMING`] bytes more than the packet size.
//!
//! The protocol is Vibeshine's, as Nightjar and Rubylight have it
//! (`PyroWaveUdpProbeVersion`), always with its handshake.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use super::transport::gso_socket::{FramePacing, SendStats, UdpGsoSocket};
use super::transport::shard_batch::{ShardBatch, ShardBuf};

/// How long the packets go.
const RUNS_FOR: Duration = Duration::from_secs(2);
/// How long the client's token may take.
const TOKEN_WITHIN: Duration = Duration::from_millis(1500);
/// What each packet has beyond the packet size, as the stream's packets do.
const FRAMING: usize = 48;
/// What a packet takes on the wire beyond the packet size, all headers included.
const WIRE_OVERHEAD: u64 = 134;
const TOKEN_LEN: usize = 32;

/// What the client wants to measure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathTest {
	/// The rate of the packets, in kb/s on the wire.
	kbps: u64,
	/// The rate within a frame.
	pace_kbps: u64,
	packet_size: usize,
	fps: u64,
	token: String,
}

impl PathTest {
	/// The test that a query asks for; `None` outside the protocol's limits.
	pub(crate) fn parse(params: &HashMap<String, String>) -> Option<Self> {
		let number = |name: &str| params.get(name)?.parse::<u64>().ok();
		let or = |name: &str, default: u64| params.get(name).map_or(Some(default), |_| number(name));
		let token = params
			.get("token")
			.filter(|token| token.len() == TOKEN_LEN && token.bytes().all(|b| b.is_ascii_hexdigit()))?;
		let kbps = number("kbps").filter(|kbps| (5_000..=3_000_000).contains(kbps))?;
		let test = Self {
			kbps,
			pace_kbps: or("pacekbps", kbps).filter(|pace| (kbps..=9_999_999).contains(pace))?,
			packet_size: number("packetsize").filter(|size| (256..=8192).contains(size))? as usize,
			fps: or("fps", 60).filter(|fps| (10..=500).contains(fps))?,
			token: token.clone(),
		};
		(number("handshake") == Some(1)).then_some(test)
	}

	/// How many packets the rate gives in [`RUNS_FOR`].
	fn packets(&self) -> u64 {
		self.kbps * RUNS_FOR.as_millis() as u64 / (8 * (self.packet_size as u64 + WIRE_OVERHEAD))
	}

	/// Wait for the client at `peer`, then send it the packets, until `stopped`. Blocks its
	/// thread between packets, and closes the socket.
	pub(crate) async fn run(&self, socket: TestSocket, peer: IpAddr, stopped: impl Fn() -> bool) -> PathTestResult {
		let TestSocket(mut socket) = socket;
		let mut result = PathTestResult {
			expected: self.packets(),
			..PathTestResult::default()
		};
		if let Some(client) = self.client(&mut socket, peer, &stopped).await {
			self.send(&mut socket, client, stopped, &mut result).await;
		}
		tracing::debug!(test = ?self, ?result, "Network test");
		result
	}

	/// Where the client listens: the port its token comes from.
	async fn client(&self, socket: &mut UdpGsoSocket, peer: IpAddr, stopped: &impl Fn() -> bool) -> Option<SocketAddr> {
		let deadline = Instant::now() + TOKEN_WITHIN;
		let mut buffer = [0; TOKEN_LEN + 1];
		while Instant::now() < deadline && !stopped() {
			let received = tokio::time::timeout(Duration::from_millis(50), socket.recv_from(&mut buffer)).await;
			if let Ok(Ok((n, from))) = received
				&& from.ip().to_canonical() == peer.to_canonical()
				// No service of the client's computer, or of another one behind its address.
				&& from.port() >= 1024
				&& buffer[..n] == *self.token.as_bytes()
			{
				socket.settle(from);
				return Some(from);
			}
		}
		None
	}

	async fn send(
		&self,
		socket: &mut UdpGsoSocket,
		client: SocketAddr,
		stopped: impl Fn() -> bool,
		result: &mut PathTestResult,
	) {
		let frames = self.fps * RUNS_FOR.as_secs();
		let start = Instant::now();
		for frame in 0..frames {
			let numbers = result.expected * frame / frames..result.expected * (frame + 1) / frames;
			// A host that cannot keep the rate stops, and the client sees that packets are missing.
			if stopped() || start.elapsed() >= RUNS_FOR {
				break;
			}
			if numbers.is_empty() {
				continue;
			}
			let mut batch = self.frame(frame as u32, numbers);
			let due = start + RUNS_FOR.mul_f64(frame as f64 / frames as f64);
			if let Some(stats) = self.send_frame(socket, client, &mut batch, due, &stopped).await {
				result.sent += stats.outcome.submitted_datagrams as u64;
			}
		}
		if !stopped() {
			tokio::time::sleep_until((start + RUNS_FOR).into()).await;
		}
		result.took = start.elapsed();
	}

	fn frame(&self, frame: u32, numbers: std::ops::Range<u64>) -> ShardBatch {
		let mut packets = ShardBuf::new(numbers.clone().count(), self.packet_size + FRAMING, 0);
		for (index, number) in numbers.enumerate() {
			let packet = packets.shard_mut(index);
			packet[..TOKEN_LEN].copy_from_slice(self.token.as_bytes());
			packet[TOKEN_LEN..TOKEN_LEN + 4].copy_from_slice(&(number as u32).to_be_bytes());
		}
		let mut batch = packets.into_batch();
		let (bytes, packets) = (batch.as_bytes().len(), batch.shard_count());
		batch.set_frame_metadata(frame, bytes, packets, 0, 1);
		batch
	}

	/// Send a frame when it is `due`, or at once if that is over, always at the requested rate.
	async fn send_frame(
		&self,
		socket: &mut UdpGsoSocket,
		client: SocketAddr,
		batch: &mut ShardBatch,
		due: Instant,
		stopped: impl Fn() -> bool,
	) -> Option<SendStats> {
		let pace_bps = self.pace_kbps * 1000;
		let pacing = FramePacing {
			bitrate_bps: self.kbps * 1000,
			frame_interval: Duration::ZERO,
			// Never faster, neither at the start nor to make up for a delay.
			link_bps: pace_bps,
			burst_bps: pace_bps,
		};
		// Paced from its actual start: the batch gets no origin.
		tokio::time::sleep_until(due.into()).await;
		socket
			.send_batch_interruptible(batch, client, Some(pacing), stopped)
			.await
	}
}

/// The host's end of a test.
pub(crate) struct TestSocket(UdpGsoSocket);

impl TestSocket {
	/// On the address the client connected to. At `port`, the video stream's, which firewalls
	/// let through, unless another program has it.
	pub(crate) async fn bind(mut local: SocketAddr, port: u16) -> std::io::Result<Self> {
		local.set_port(port);
		let mut socket = match UdpGsoSocket::bind(local).await {
			Ok(socket) => socket,
			Err(_) => {
				local.set_port(0);
				UdpGsoSocket::bind(local).await?
			},
		};
		socket.set_direct_pacing(true);
		Ok(Self(socket))
	}

	pub(crate) fn port(&self) -> std::io::Result<u16> {
		Ok(self.0.local_addr()?.port())
	}
}

/// What was sent, for the client to compare with what it got.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PathTestResult {
	pub(crate) expected: u64,
	pub(crate) sent: u64,
	pub(crate) took: Duration,
}

#[cfg(test)]
mod tests {
	use super::*;

	const TOKEN: &str = "0123456789abcdef0123456789abcdef";
	const LOCALHOST: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

	fn test(query: &str) -> Option<PathTest> {
		PathTest::parse(&url::form_urlencoded::parse(query.as_bytes()).into_owned().collect())
	}

	#[test]
	fn a_test_stays_within_its_limits() {
		let good = format!("kbps=100000&port=5000&packetsize=1392&token={TOKEN}&handshake=1&fps=60&pacekbps=200000");
		assert_eq!(test(&good).unwrap().packets(), 16_382);
		for (from, to) in [
			("kbps=100000", "kbps=4999"),
			("kbps=100000", "kbps=3000001"),
			("packetsize=1392", "packetsize=255"),
			("packetsize=1392", "packetsize=8193"),
			("fps=60", "fps=501"),
			("fps=60", "fps=x"),
			("pacekbps=200000", "pacekbps=99999"),
			("pacekbps=200000", "pacekbps=10000000"),
			("handshake=1", "handshake=0"),
			("&handshake=1", ""),
			(TOKEN, "short"),
		] {
			assert_eq!(test(&good.replacen(from, to, 1)), None, "{to}");
		}
	}

	async fn socket() -> (TestSocket, SocketAddr) {
		let socket = TestSocket::bind((LOCALHOST, 0).into(), 0).await.unwrap();
		let address = (LOCALHOST, socket.port().unwrap()).into();
		(socket, address)
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn whole_frames_go_to_the_port_that_sent_the_token() {
		let test = test(&format!(
			"kbps=20000&packetsize=8160&token={TOKEN}&handshake=1&pacekbps=200000"
		))
		.unwrap();
		let (socket, host) = socket().await;
		let (client, other) = (
			tokio::net::UdpSocket::bind((LOCALHOST, 0)).await.unwrap(),
			tokio::net::UdpSocket::bind((LOCALHOST, 0)).await.unwrap(),
		);
		other.send_to(&[b'f'; TOKEN_LEN], host).await.unwrap();
		client.send_to(TOKEN.as_bytes(), host).await.unwrap();
		let running = tokio::spawn(async move { test.run(socket, LOCALHOST, || false).await });
		let mut seen = std::collections::HashSet::new();
		let mut buffer = [0; 9000];
		while let Ok(Ok((n, _))) = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut buffer)).await {
			assert_eq!(n, 8160 + FRAMING);
			assert_eq!(&buffer[..TOKEN_LEN], TOKEN.as_bytes());
			seen.insert(u32::from_be_bytes(buffer[TOKEN_LEN..TOKEN_LEN + 4].try_into().unwrap()));
		}
		let result = running.await.unwrap();
		assert_eq!(result.sent, result.expected);
		assert_eq!(seen.len() as u64, result.expected);
		assert!(result.took >= RUNS_FOR);
		assert!(other.try_recv(&mut buffer).is_err(), "sent to someone else");
	}

	/// The client judges the rate it asked for. A frame that starts late must not go faster,
	/// as one of a stream would, or the network fails at a rate that was not tested.
	#[tokio::test]
	async fn a_frame_that_starts_late_keeps_the_requested_rate() {
		let (TestSocket(mut socket), host) = socket().await;
		// 136 packets take 1506 bytes each with their headers. At an equal rate the frame gets the
		// time of all these bytes, too.
		for (pace, window) in [(1_000_000, 1_638_528), (100_000, 16_385_280)] {
			let test = test(&format!(
				"kbps=100000&packetsize=1392&token={TOKEN}&handshake=1&pacekbps={pace}"
			))
			.unwrap();
			for late in [0, 2, 40] {
				let mut frame = test.frame(0, 0..136);
				let due = Instant::now() - Duration::from_millis(late);
				let stats = test.send_frame(&mut socket, host, &mut frame, due, || false).await;
				let stats = stats.unwrap();
				assert_eq!(
					stats.scheduled_pacing_duration,
					Duration::from_nanos(window),
					"{pace} kb/s, {late} ms late"
				);
				assert_eq!(stats.outcome.submitted_datagrams, 136);
			}
		}
	}

	#[tokio::test]
	async fn nothing_is_sent_without_the_token_from_the_client() {
		let test = test(&format!("kbps=5000&packetsize=256&token={TOKEN}&handshake=1")).unwrap();
		let (socket, host) = socket().await;
		let client = tokio::net::UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
		client.send_to(TOKEN.as_bytes(), host).await.unwrap();
		// The token, but not from the address that asked.
		let result = test.run(socket, [192, 0, 2, 1].into(), || false).await;
		assert_eq!((result.sent, result.expected), (0, test.packets()));
		assert!(client.try_recv(&mut [0; 9000]).is_err());
	}

	#[tokio::test]
	async fn a_test_ends_when_it_is_told_to() {
		let test = test(&format!("kbps=5000&packetsize=256&token={TOKEN}&handshake=1")).unwrap();
		let (socket, host) = socket().await;
		let client = tokio::net::UdpSocket::bind((LOCALHOST, 0)).await.unwrap();
		client.send_to(TOKEN.as_bytes(), host).await.unwrap();
		let start = Instant::now();
		let result = test
			.run(socket, LOCALHOST, || start.elapsed() > Duration::from_millis(300))
			.await;
		assert!(result.sent > 0 && result.sent < result.expected);
		assert!(start.elapsed() < Duration::from_millis(1000));
	}
}
