//! `/applist` and box art.

use http_body_util::Full;
use hyper::{
	Response,
	body::Bytes,
	header::{self, HeaderValue},
};
use std::collections::HashMap;

use super::Webserver;
use super::responses::{bad_request, escape_xml, not_found_because};

impl Webserver {
	pub(super) fn app_list(&self) -> Response<Full<Bytes>> {
		let response = app_list_xml(&self.library.catalog(), self.hdr_supported);
		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	pub(super) async fn app_asset(&self, mut params: HashMap<String, String>) -> Response<Full<Bytes>> {
		let application_id = match params.remove("appid") {
			Some(application_id) => application_id,
			None => {
				let message = format!("Expected 'appasset' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};
		let application_id: i32 = match application_id.parse() {
			Ok(application_id) => application_id,
			Err(e) => {
				let message = format!("Failed to parse application ID: {e}");
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		let catalog = self.library.catalog();
		let entry = match catalog.find(application_id) {
			Some(entry) => entry,
			None => {
				// A cover for an application the catalog no longer lists does not
				// exist, like one with no art (below).
				let message = format!("Couldn't find application with ID {application_id}.");
				tracing::warn!("{message}");
				return not_found_because(message);
			},
		};
		if entry.artwork.is_empty() {
			// 404, as hosts answer for an app without art: Nightjar shows the title
			// or a cover from elsewhere for it, and retries a 400 as a failed load.
			let message = format!("No boxart defined for app '{}'.", entry.application.title);
			tracing::debug!("{message}");
			return not_found_because(message);
		}

		// Decoding and resizing run on a blocking thread, bounded and cached
		// (see `app_scanner::artwork`), never on the network runtime.
		let buffer = match self.library.render_artwork(entry.artwork.clone()).await {
			Ok(buffer) => buffer,
			Err(reason) => {
				let message = format!("No usable boxart for app '{}': {reason}", entry.application.title);
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		let mut response = Response::new(Full::new(Bytes::from(buffer)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
		response
	}
}

/// The `/applist` document for `catalog`.
///
/// Besides Moonlight's fields, each `<App>` carries one `<PyroshineSource>`
/// per launcher identity it starts (`steam:892970`; see
/// [`CatalogSnapshot::launcher_identities`](crate::app_scanner::catalog::CatalogSnapshot::launcher_identities)), so an integration such as
/// PyroDeck can find a Steam game by its app ID instead of by title.
/// Moonlight clients ignore unknown elements. The list is only served to
/// paired clients, like the titles themselves.
fn app_list_xml(catalog: &crate::app_scanner::CatalogSnapshot, hdr_supported: bool) -> String {
	let identities = catalog.launcher_identities();
	let mut response = "<root status_code=\"200\">".to_string();
	for entry in catalog.offered() {
		response += "<App>";

		// Desktop Mode streams what the desktop shares, which is SDR on
		// the desktops tested. Moonlight clients ignore this and may still
		// ask for HDR; such a stream falls back to SDR content.
		let hdr_supported = u8::from(hdr_supported && entry.application.mode.is_game());
		response += format!("<IsHdrSupported>{hdr_supported}</IsHdrSupported>").as_ref();
		response += format!("<AppTitle>{}</AppTitle>", escape_xml(&entry.application.title)).as_ref();
		response += format!("<ID>{}</ID>", entry.id).as_ref();
		for source in identities.get(entry.key.as_str()).into_iter().flatten() {
			response += format!("<PyroshineSource>{}</PyroshineSource>", escape_xml(source)).as_ref();
		}

		response += "</App>";
	}

	response += "</root>";
	response
}

#[cfg(test)]
mod app_list_tests {
	use super::*;
	use crate::app_scanner::{CatalogEntry, CatalogSnapshot, EntryState, Origin, ScannerKind};
	use crate::session::application::ApplicationConfig;

	fn entry(key: &str, id: i32, title: &str, origin: Origin, state: EntryState) -> CatalogEntry {
		CatalogEntry {
			key: key.into(),
			id,
			origin,
			application: ApplicationConfig {
				title: title.into(),
				command: vec!["/usr/bin/steam".into()],
				..Default::default()
			},
			artwork: Vec::new(),
			artwork_origin: None,
			state,
		}
	}

	fn steam(native_id: &str) -> Origin {
		Origin::Discovered {
			scanner: 0,
			kind: ScannerKind::Steam,
			native_id: native_id.into(),
			unit: "/home/u/.local/share/Steam".into(),
		}
	}

	#[test]
	fn applist_reports_launcher_identities_beside_moonlight_fields() {
		let catalog = CatalogSnapshot::new(
			1,
			vec![
				entry(
					"manual:0",
					11,
					"Desktop & More",
					Origin::Manual { index: 0 },
					EntryState::Available,
				),
				entry("steam:892970", 22, "Valheim", steam("892970"), EntryState::Available),
				entry("steam:620", 0, "Portal 2", steam("620"), EntryState::Hidden),
			],
		);
		let xml = app_list_xml(&catalog, true);
		assert_eq!(
			xml,
			"<root status_code=\"200\">\
			 <App><IsHdrSupported>1</IsHdrSupported><AppTitle>Desktop &amp; More</AppTitle><ID>11</ID></App>\
			 <App><IsHdrSupported>1</IsHdrSupported><AppTitle>Valheim</AppTitle><ID>22</ID>\
			 <PyroshineSource>steam:892970</PyroshineSource></App>\
			 </root>"
		);
	}
}
