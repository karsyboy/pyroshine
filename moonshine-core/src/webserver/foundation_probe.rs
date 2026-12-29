//! A paired, pre-stream TCP download for Enhanced's bandwidth measurement.

use std::{
	sync::OnceLock,
	time::{Duration, Instant},
};

use futures_util::stream;
use http_body_util::{BodyExt, StreamBody};
use hyper::{
	Method, Request, Response, StatusCode,
	body::{Bytes, Frame, Incoming},
	header,
};
use serde_json::json;

use super::{Caller, Params, Webserver, bandwidth::ResponseBody, json_error, json_response};
use crate::session::network_test::Refused;

pub(super) const CAPABILITIES: &str = "/api/network/capabilities";
pub(super) const PROBE: &str = "/api/network/probe";
const MIN_BYTES: usize = 64 * 1024;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const CHUNK_BYTES: usize = MIN_BYTES;
const COOLDOWN: Duration = Duration::from_secs(5);
const DURATION: Duration = Duration::from_secs(3);

impl Webserver {
	pub(super) fn foundation_probe(
		&self,
		request: Request<Incoming>,
		params: &Params,
		caller: &Caller,
	) -> Response<ResponseBody> {
		let error = |status, reason| json_error(status, reason).map(BodyExt::boxed_unsync);
		if self
			.verify_paired_client(&caller.fingerprint, caller.address.ip())
			.is_some()
		{
			return error(StatusCode::FORBIDDEN, "not_paired");
		}
		if request.method() != Method::GET {
			return super::abr::method_not_allowed("GET").map(BodyExt::boxed_unsync);
		}
		if request.uri().path() == CAPABILITIES {
			return json_response(
				StatusCode::OK,
				&json!({
					"version": 1,
					"features": ["bandwidth-probe-v1"],
					"bandwidthProbe": {
						"version": 1, "endpoint": PROBE, "minBytes": MIN_BYTES,
						"maxBytes": MAX_BYTES, "cooldownMs": COOLDOWN.as_millis(),
					},
				}),
			)
			.map(BodyExt::boxed_unsync);
		}
		if request.headers().contains_key(header::RANGE) {
			return error(StatusCode::BAD_REQUEST, "range_not_supported");
		}
		let Some((size, nonce)) = probe_parameters(params) else {
			return error(StatusCode::BAD_REQUEST, "invalid_request");
		};
		if !self.session_manager.is_idle() {
			return error(StatusCode::CONFLICT, "stream_active");
		}
		let Ok(permit) = self.probe_slots.clone().try_acquire_owned() else {
			return rate_limited(COOLDOWN);
		};
		let turn = {
			let mut last = self
				.foundation_probe_last
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			let now = Instant::now();
			if let Some(left) = last.and_then(|last| COOLDOWN.checked_sub(now.saturating_duration_since(last)))
				&& !left.is_zero()
			{
				return rate_limited(left);
			}
			let turn = match self.session_manager.start_network_test() {
				Ok(turn) => turn,
				Err(Refused::Busy) => return rate_limited(COOLDOWN),
				Err(Refused::Session) => return error(StatusCode::CONFLICT, "stream_active"),
			};
			*last = Some(now);
			turn
		};
		let (send, receive) = tokio::sync::mpsc::channel(1);
		let shutdown = self.shutdown.clone();
		// A stalled HTTP receiver may stop polling its body. The task
		// still releases admission when a session starts or the test expires.
		tokio::spawn(async move {
			let transfer = async {
				let mut remaining = size;
				while remaining > 0 {
					let count = remaining.min(CHUNK_BYTES);
					if send.send(payload().slice(..count)).await.is_err() {
						break;
					}
					remaining -= count;
				}
			};
			let session_start = async {
				while !turn.must_stop() {
					tokio::time::sleep(Duration::from_millis(10)).await;
				}
			};
			tokio::select! {
				biased;
				_ = session_start => {}
				_ = tokio::time::sleep(DURATION) => {}
				_ = shutdown.wrap_cancel(transfer) => {}
			}
			drop((permit, turn));
		});
		let body = stream::unfold(receive, |mut receive| async {
			receive.recv().await.map(|bytes| (Ok(Frame::data(bytes)), receive))
		});
		Response::builder()
			.header(header::CONTENT_TYPE, "application/octet-stream")
			.header(header::CONTENT_LENGTH, size)
			.header(header::CACHE_CONTROL, "no-store, no-transform")
			.header("X-Bandwidth-Probe-Version", "1")
			.header("X-Bandwidth-Probe-Nonce", nonce)
			.body(StreamBody::new(body).boxed_unsync())
			.expect("validated response headers")
	}
}

fn probe_parameters(params: &Params) -> Option<(usize, &str)> {
	let bytes = params.get("bytes")?;
	let nonce = params.get("nonce")?;
	if bytes.len() > 7
		|| !bytes.bytes().all(|c| c.is_ascii_digit())
		|| !(1..=64).contains(&nonce.len())
		|| !nonce
			.bytes()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
	{
		return None;
	}
	let bytes = bytes
		.parse::<usize>()
		.ok()
		.filter(|bytes| (MIN_BYTES..=MAX_BYTES).contains(bytes))?;
	Some((bytes, nonce))
}

fn rate_limited(retry: Duration) -> Response<ResponseBody> {
	let millis = u64::try_from(retry.as_millis()).unwrap_or(u64::MAX).max(1);
	let mut response = json_response(
		StatusCode::TOO_MANY_REQUESTS,
		&json!({
			"error": "rate_limited", "retryAfterMs": millis,
		}),
	)
	.map(BodyExt::boxed_unsync);
	response
		.headers_mut()
		.insert(header::RETRY_AFTER, millis.div_ceil(1000).into());
	response
}

fn payload() -> &'static Bytes {
	static CHUNK: OnceLock<Bytes> = OnceLock::new();
	CHUNK.get_or_init(|| {
		use aws_lc_rs::rand::{SecureRandom, SystemRandom};
		let mut bytes = vec![0; CHUNK_BYTES];
		// The payload is for throughput measurement and is served without compression.
		let _ = SystemRandom::new().fill(&mut bytes);
		Bytes::from(bytes)
	})
}
