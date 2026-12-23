//! `/actions/clipboard`: a client reads or sets the clipboard of its running
//! session, as text or as a PNG image (Vibepollo's route, with Rubylight's
//! `type=png`). Clipboard sync has no room for larger copies.

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};

use super::{Caller, Params, Webserver};
use crate::session::capture::clipboard::{ClipboardItem, ClipboardKind};

pub(super) const PATH: &str = "/actions/clipboard";

fn status(status: StatusCode) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::default());
	*response.status_mut() = status;
	response
}

impl Webserver {
	pub(super) async fn clipboard(
		&self,
		request: Request<hyper::body::Incoming>,
		params: Params,
		caller: &Caller,
	) -> Response<Full<Bytes>> {
		if self
			.verify_paired_client(&caller.fingerprint, caller.address.ip())
			.is_some()
		{
			return status(StatusCode::UNAUTHORIZED);
		}
		let client = caller.fingerprint.as_deref().unwrap_or_default();
		if !self.client_manager.permissions(client).clipboard {
			return status(StatusCode::FORBIDDEN);
		}
		let kind = match params.get("type").map(String::as_str) {
			Some("text") => ClipboardKind::Text,
			Some("png") => ClipboardKind::Png,
			_ => return status(StatusCode::BAD_REQUEST),
		};
		// Without a stream of its own a client has no clipboard to share.
		let Some(clipboard) = self.session_manager.clipboard(client).await else {
			return status(StatusCode::FORBIDDEN);
		};
		match *request.method() {
			Method::GET => match (clipboard.read(kind).await, kind) {
				(Some(item), _) => copy(&item),
				(None, ClipboardKind::Text) => copy(&ClipboardItem::Text(String::new())),
				(None, ClipboardKind::Png) => status(StatusCode::NOT_FOUND),
			},
			Method::POST => {
				let body = match Limited::new(request.into_body(), kind.limit()).collect().await {
					Ok(body) => body.to_bytes(),
					Err(error) if error.is::<http_body_util::LengthLimitError>() => {
						return status(StatusCode::PAYLOAD_TOO_LARGE);
					},
					Err(_) => return status(StatusCode::BAD_REQUEST),
				};
				match ClipboardItem::new(kind, body.into()) {
					Some(item) => {
						clipboard.set(item);
						status(StatusCode::OK)
					},
					None => status(StatusCode::BAD_REQUEST),
				}
			},
			_ => status(StatusCode::METHOD_NOT_ALLOWED),
		}
	}
}

fn copy(item: &ClipboardItem) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::copy_from_slice(item.bytes())));
	let headers = response.headers_mut();
	headers.insert(
		header::CONTENT_TYPE,
		HeaderValue::from_static(match item.kind() {
			ClipboardKind::Text => "text/plain; charset=utf-8",
			ClipboardKind::Png => "image/png",
		}),
	);
	headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
	response
}
