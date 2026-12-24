//! RTSP responses.

use rtsp_types::headers;

/// A response whose body tells the client what was wrong.
pub(super) fn text_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
	body: &str,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.header(headers::CONTENT_TYPE, "text/plain")
		.build(body.as_bytes().to_vec())
}

/// A response whose reason phrase tells the client what was wrong.
pub(super) fn refusal_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
	reason: &str,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.reason_phrase(reason)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}

pub(super) fn rtsp_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}
