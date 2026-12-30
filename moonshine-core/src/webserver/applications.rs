//! `/applist` and box art.

use http_body_util::Full;
use hyper::{
	Response,
	body::Bytes,
	header::{self, HeaderValue},
};
use std::collections::HashMap;

use super::Webserver;
use super::client_list::Read;
use super::responses::{bad_request, escape_xml, not_found_because, xml_document, xml_response};
use crate::app_scanner::{CatalogEntry, CatalogSnapshot};

impl Webserver {
	pub(super) async fn app_list(&self, client: &str) -> Response<Full<Bytes>> {
		let list = self.client_list(client, Read::Now).await;
		let foundation = crate::clients::settings::mac_foundation(&self.client_manager.settings(client));
		let response = app_list_xml(&list.catalog, self.hdr_supported, foundation);
		if foundation {
			xml_response(response)
		} else {
			xml_document(response)
		}
	}

	pub(super) async fn app_asset(&self, mut params: HashMap<String, String>, client: &str) -> Response<Full<Bytes>> {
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

		// Clients ask for the art of many entries at once, after they read the list.
		let catalog = self.client_list(client, Read::Last).await.catalog;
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
		let buffer = match self.library.render_artwork(entry.pictures()).await {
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

/// The `/applist` document for `catalog`: Moonlight's fields for each offered
/// entry. The list is only served to paired clients, like the titles themselves.
fn app_list_xml(catalog: &CatalogSnapshot, hdr_supported: bool, foundation: bool) -> String {
	let desktop = foundation.then(|| connect_desktop(catalog)).flatten();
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
		if desktop.is_some_and(|desktop| desktop.id == entry.id) {
			response += "<FsKind>desktop</FsKind>";
		} else if desktop.is_some() && enhanced_matches_desktop_name(&entry.application.title) {
			// Enhanced chooses the first Desktop match, including its legacy title heuristics.
			response += "<FsKind>game</FsKind>";
		}

		response += "</App>";
	}

	response += "</root>";
	response
}

fn connect_desktop(catalog: &CatalogSnapshot) -> Option<&CatalogEntry> {
	let mut desktops = catalog.offered().filter(|entry| !entry.application.mode.is_game());
	if let Some(desktop) = desktops.next() {
		return desktops.next().is_none().then_some(desktop);
	}
	if super::foundation::supports_catalog(catalog) {
		return catalog
			.offered()
			.find(|entry| super::foundation::is_isolated_desktop_title(&entry.application.title));
	}
	None
}

fn enhanced_matches_desktop_name(title: &str) -> bool {
	super::foundation::is_isolated_desktop_title(title) || title.to_ascii_lowercase().contains("remote desktop")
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
			icons_in_place: Vec::new(),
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
	fn applist_reports_moonlight_fields_of_offered_entries() {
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
		let xml = app_list_xml(&catalog, true, false);
		assert_eq!(
			xml,
			"<root status_code=\"200\">\
			 <App><IsHdrSupported>1</IsHdrSupported><AppTitle>Desktop &amp; More</AppTitle><ID>11</ID></App>\
			 <App><IsHdrSupported>1</IsHdrSupported><AppTitle>Valheim</AppTitle><ID>22</ID></App>\
			 </root>"
		);
	}
}
