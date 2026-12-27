//! What each client is offered, over the wire: `/applist`, box art and the native library.

use std::net::SocketAddr;

use moonshine_management::dto::ClientSettings;

use super::security_tests::{Fixture, caller, exchange, fixture};
use super::{Caller, WebLimits};
use crate::app_scanner::Library;
use crate::session::application::{ApplicationConfig, SessionMode};

const PEER: &str = "192.168.1.50:50000";

fn application(title: &str, command: &[&str]) -> ApplicationConfig {
	ApplicationConfig {
		title: title.into(),
		command: command.iter().map(|part| part.to_string()).collect(),
		..Default::default()
	}
}

/// A host with its Steam, a game, another program, an application that has a home folder of
/// its own and Desktop Mode, and with the paired client `tv`.
fn host() -> Fixture {
	let mut fixture = fixture(true, WebLimits::default());
	fixture.server.library = Library::fixed(&[
		application("Steam", &["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]),
		application("Lantern & Tide", &["/usr/bin/steam", "steam://rungameid/7001"]),
		application("Browser", &["/usr/bin/firefox"]),
		ApplicationConfig {
			profile: Some("family".into()),
			..application("Family", &["/usr/bin/steam"])
		},
		ApplicationConfig {
			mode: SessionMode::Desktop,
			..application("Desktop", &[])
		},
	]);
	fixture
		.client_manager
		.persistent_state()
		.add_paired_cert("tv".into())
		.unwrap();
	fixture
}

impl Fixture {
	/// The status and body of the answer to `GET path` from the client `tv`.
	async fn read(&self, path: &str) -> (u16, String) {
		let caller = Caller {
			fingerprint: Some("tv".into()),
			..caller(PEER.parse::<SocketAddr>().unwrap(), None, true)
		};
		let request = format!("GET {path} HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n");
		let answer = exchange(&self.server, caller, request).await;
		let (head, body) = answer.split_once("\r\n\r\n").unwrap();
		(head[9..12].parse().unwrap(), body.to_owned())
	}
}

/// Neither consoles nor other clients' settings change what a client without any is sent. The
/// bytes are the ones that the versions before consoles sent.
#[tokio::test]
async fn a_client_without_settings_gets_the_lists_from_before_consoles() {
	const APP_LIST: &str = "<root status_code=\"200\">\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Steam</AppTitle><ID>1794942107</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Lantern &amp; Tide</AppTitle><ID>439476847</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Browser</AppTitle><ID>870178041</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Family</AppTitle><ID>160398020</ID></App>\
		<App><IsHdrSupported>0</IsHdrSupported><AppTitle>Desktop</AppTitle><ID>227226473</ID></App></root>";
	const LIBRARY: &str = concat!(
		r#"{"games":["#,
		r#"{"app_id":1794942107,"artwork":{"version":""},"game_id":null,"install_id":"50c657c6-7c2b-86fb-805b-18b25e1b848b","#,
		r#""installed":null,"running":false,"store":null,"title":"Steam"},"#,
		r#"{"app_id":439476847,"artwork":{"version":""},"game_id":"steam:7001","install_id":"c1bcee53-6819-89b1-9ae1-50a765c1a972","#,
		r#""installed":null,"running":false,"store":{"id":"7001","name":"Steam","source":"steam"},"title":"Lantern & Tide"},"#,
		r#"{"app_id":870178041,"artwork":{"version":""},"game_id":null,"install_id":"e8f1dc96-c3dc-833e-a10d-e643108709b3","#,
		r#""installed":null,"running":false,"store":null,"title":"Browser"},"#,
		r#"{"app_id":160398020,"artwork":{"version":""},"game_id":null,"install_id":"6c4a44a7-894e-88e3-899c-cdb0a93bce27","#,
		r#""installed":null,"running":false,"store":null,"title":"Family"},"#,
		r#"{"app_id":227226473,"artwork":{"version":""},"game_id":null,"install_id":"c3b7363f-06c5-89d9-8969-ca762a160160","#,
		r#""installed":null,"running":false,"store":null,"title":"Desktop"}],"revision":""#,
	);
	let host = host();
	let trust = host.client_manager.persistent_state();
	trust.add_paired_cert("other".into()).unwrap();
	let console = ClientSettings {
		console: Some("alex".into()),
		console_choices: vec!["alex".into()],
		console_only: true,
		..Default::default()
	};
	host.client_manager.set_settings("other", &console).unwrap();

	assert_eq!(host.read("/applist?uniqueid=1").await, (200, APP_LIST.into()));
	let (status, library) = host.read("/api/native/v1/library").await;
	// The hash behind it may change with a toolchain.
	let revision = library.strip_prefix(LIBRARY).unwrap_or_else(|| panic!("{library}"));
	assert_eq!((status, revision.len()), (200, r#"0123456789abcdef"}"#.len()));
	let art = |id: &str| format!("/appasset?appid={id}&AssetType=2&AssetIdx=0");
	let missing = "No boxart defined for app 'Browser'.";
	assert_eq!(host.read(&art("870178041")).await, (404, missing.into()));
	let unknown = "Couldn't find application with ID 1.";
	assert_eq!(host.read(&art("1")).await, (404, unknown.into()));
}
