//! HTTP responses in the form GameStream clients expect.

use http_body_util::Full;
use hyper::{
	Response, StatusCode,
	body::Bytes,
	header::{self, HeaderValue},
};

/// A refused request: the status and message its client is shown.
#[derive(Debug)]
pub(super) struct Rejection {
	pub(super) status: u16,
	message: String,
}

impl Rejection {
	pub(super) fn new(status: u16, message: impl Into<String>) -> Self {
		Self {
			status,
			message: message.into(),
		}
	}

	/// A malformed or unusable request (status 400).
	pub(super) fn invalid(message: impl Into<String>) -> Self {
		Self::new(400, message)
	}

	pub(super) fn response(&self) -> Response<Full<Bytes>> {
		// The client's own confirmation prompt is not a problem to log.
		if self.status != 410 {
			tracing::warn!(status = self.status, "{}", self.message);
		}
		xml_error(self.status, &self.message)
	}
}

pub(super) fn bad_request(message: String) -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::BAD_REQUEST)
		.body(Full::new(Bytes::from(message)))
		.unwrap()
}

/// An XML document without caching instructions.
pub(super) fn xml_document(xml: String) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::from(xml)));
	response
		.headers_mut()
		.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
	response
}

pub(super) fn xml_response(xml: String) -> Response<Full<Bytes>> {
	let mut response = xml_document(xml);
	response
		.headers_mut()
		.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
	response
}

pub(super) fn xml_error(status_code: u16, message: &str) -> Response<Full<Bytes>> {
	// Always return HTTP 200 so that Moonlight (Qt) reads the response body.
	// Qt treats HTTP 4xx/5xx as network errors and never reads the body,
	// so the XML error would be invisible to the client.
	// The actual status code is embedded in the XML body for Moonlight to parse.
	let body = format!(
		"<root status_code=\"{status_code}\" status_message=\"{}\"></root>",
		escape_xml(message)
	);
	match Response::builder()
		.status(StatusCode::OK)
		.body(Full::new(Bytes::from(body)))
	{
		Ok(mut response) => {
			response
				.headers_mut()
				.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
			response
		},
		Err(e) => {
			tracing::error!("Failed to build error response: {e}");
			bad_request("Failed to build error response.".to_string())
		},
	}
}

/// A JSON answer of a Rubylight API, whose clients read the HTTP status.
pub(super) fn json_response(status: StatusCode, body: &impl serde::Serialize) -> Response<Full<Bytes>> {
	let body = serde_json::to_vec(body).expect("a document of plain values");
	Response::builder()
		.status(status)
		.header(header::CONTENT_TYPE, "application/json")
		.header(header::CACHE_CONTROL, "no-store")
		.body(Full::new(Bytes::from(body)))
		.expect("a static head")
}

pub(super) fn json_error(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
	json_response(status, &serde_json::json!({ "error": message }))
}

pub(super) fn unauthorized(message: &str) -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::UNAUTHORIZED)
		.body(Full::new(Bytes::from(message.to_string())))
		.unwrap()
}

pub(super) fn not_found() -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::NOT_FOUND)
		.body(Full::new(Bytes::from("NOT FOUND")))
		.unwrap()
}

/// A 404 whose body says what is missing.
pub(super) fn not_found_because(message: String) -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::NOT_FOUND)
		.body(Full::new(Bytes::from(message)))
		.unwrap()
}

pub(crate) fn escape_xml(input: impl AsRef<str>) -> String {
	input
		.as_ref()
		.replace("&", "&amp;")
		.replace("<", "&lt;")
		.replace(">", "&gt;")
		.replace("\"", "&quot;")
		.replace("'", "&apos;")
}
