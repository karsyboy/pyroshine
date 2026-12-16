//! Typed access to the attributes of a client's SDP document.

use std::str::FromStr;

/// Parse an ANNOUNCE body as SDP.
///
/// `sdp-types` 0.1.8 panics on some malformed bodies: its session loop stops
/// at a line that is not `<type>=<value>` and hands the following line to the
/// media parser, which asserts it is an `m=` line. Every line is checked for
/// that form first, as the parser's own tokenizer would, so such a body is an
/// error instead.
pub(super) fn parse_sdp(body: &[u8]) -> Result<sdp_types::Session, String> {
	let malformed = body
		.split(|byte| *byte == b'\n')
		.map(|line| line.strip_suffix(b"\r").unwrap_or(line))
		.position(|line| !line.is_empty() && line.iter().position(|byte| *byte == b'=') != Some(1));
	if let Some(index) = malformed {
		return Err(format!("line {} is not in <type>=<value> form", index + 1));
	}
	sdp_types::Session::parse(body).map_err(|error| error.to_string())
}

pub(super) fn unique_sdp_attribute<'a>(
	session: &'a sdp_types::Session,
	name: &str,
) -> Result<Option<&'a str>, &'static str> {
	let mut attributes = session.attributes.iter().filter(|a| a.attribute == name);
	let Some(attribute) = attributes.next() else {
		return Ok(None);
	};
	if attributes.next().is_some() {
		return Err("Duplicate protocol attribute");
	}
	let value = attribute.value.as_deref().map(str::trim).filter(|v| !v.is_empty());
	value.map(Some).ok_or("Empty protocol attribute")
}

pub(super) fn get_optional_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Option<F> {
	sdp_session
		.get_first_attribute_value(attribute)
		.flatten()
		.map(|s| s.trim())
		.and_then(|s| s.parse().ok())
}

pub(super) fn get_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Result<F, ()> {
	sdp_session
		.get_first_attribute_value(attribute)
		.ok_or_else(|| tracing::warn!("No {attribute} attribute in request"))?
		.ok_or_else(|| tracing::warn!("Attribute {attribute} has no value in request"))?
		.trim()
		.parse()
		.map_err(|_| tracing::warn!("Attribute {attribute} can't be parsed."))
}
