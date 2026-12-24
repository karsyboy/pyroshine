//! `GET /pyrowave-udp-probe`: a paired client tests the way to it with UDP packets
//! ([`crate::session::stream::video::path_test`]), while there is no session.
//!
//! The answer's headers come first. [`PORT_HEADER`] is where the client sends its token,
//! and the packets go to the port that came from. The body comes when they are sent.

use std::convert::Infallible;

use futures_util::stream;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame};
use hyper::{Response, StatusCode, header};

use super::bandwidth::ResponseBody;
use super::responses::json_error;
use super::{Caller, Params, Webserver};
use crate::session::network_test::Refused;
use crate::session::stream::video::path_test::{PathTest, PathTestResult, TestSocket};

pub(super) const PATH: &str = "/pyrowave-udp-probe";
const PORT_HEADER: &str = "X-PyroWave-Udp-Port";

/// Nightjar offers its pace calibration, and tests jumbo packets, only for a host with all
/// of these. It reads nothing else from the last one, which says elsewhere that PyroWave's
/// bitrate includes headers and parity; here fixed parity comes on top.
pub(super) const VERSIONS: [&str; 4] = [
	"PyroWaveUdpProbeVersion",
	"PyroWaveUdpHandshakeVersion",
	"PyroWaveUdpProbeBurstVersion",
	"PyroWaveWireBudgetVersion",
];

impl Webserver {
	pub(super) async fn path_test(&self, params: &Params, caller: &Caller) -> Response<ResponseBody> {
		match self.start_path_test(params, caller).await {
			Ok(response) => response,
			Err((status, message)) => json_error(status, message).map(BodyExt::boxed_unsync),
		}
	}

	async fn start_path_test(
		&self,
		params: &Params,
		caller: &Caller,
	) -> Result<Response<ResponseBody>, (StatusCode, &'static str)> {
		if let Some(refusal) = self.verify_paired_client(&caller.fingerprint, caller.address.ip()) {
			return Ok(refusal.map(BodyExt::boxed_unsync));
		}
		let test = PathTest::parse(params).ok_or((StatusCode::BAD_REQUEST, "Invalid network test"))?;
		let turn = self
			.session_manager
			.start_network_test()
			.map_err(|refused| match refused {
				// The status by which Nightjar knows that its network was not tested.
				Refused::Session => (StatusCode::BAD_REQUEST, "End the stream before testing the network"),
				Refused::Busy => (StatusCode::TOO_MANY_REQUESTS, "Too many network tests"),
			})?;
		let no_socket = |error| {
			tracing::warn!(?error, "No socket for a client's network test");
			(StatusCode::INTERNAL_SERVER_ERROR, "The network cannot be tested")
		};
		let local = caller.local_address.ok_or_else(|| no_socket(None))?;
		let socket = TestSocket::bind(local, self.video.port)
			.await
			.map_err(|error| no_socket(Some(error)))?;
		let port = socket.port().map_err(|error| no_socket(Some(error)))?;

		let (done, result) = tokio::sync::oneshot::channel();
		let peer = caller.address.ip();
		let shutdown = self.shutdown.clone();
		let runtime = tokio::runtime::Handle::current();
		// Paced on a thread of its own, like the stream.
		tokio::task::spawn_blocking(move || {
			// The client that hangs up drops the answer, and its receiver.
			let stopped = || done.is_closed() || turn.must_stop() || shutdown.is_shutdown_triggered();
			let result = runtime.block_on(test.run(socket, peer, stopped));
			// The socket is closed: its port is free again before the client can launch.
			drop(turn);
			let _ = done.send(result);
		});
		let body = stream::once(async move { Ok::<_, Infallible>(Frame::data(xml(result.await.unwrap_or_default()))) });
		Ok(Response::builder()
			.header(header::CONTENT_TYPE, "application/xml")
			.header(header::CACHE_CONTROL, "no-store")
			.header(PORT_HEADER, port)
			.body(StreamBody::new(body).boxed_unsync())
			.expect("fixed response headers"))
	}
}

fn xml(result: PathTestResult) -> Bytes {
	format!(
		"<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><expected>{}</expected>\
		 <sent>{}</sent><elapsedMs>{:.3}</elapsedMs></root>",
		result.expected,
		result.sent,
		result.took.as_secs_f64() * 1000.0
	)
	.into()
}
