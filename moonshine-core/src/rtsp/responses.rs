//! RTSP responses.

use rtsp_types::headers;

/// A 400 response whose body tells the client which value was rejected.
pub(super) fn bad_request(cseq: i32, version: rtsp_types::Version, reason: &str) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, rtsp_types::StatusCode::BadRequest)
		.header(headers::CSEQ, cseq.to_string())
		.header(headers::CONTENT_TYPE, "text/plain")
		.build(reason.as_bytes().to_vec())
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
