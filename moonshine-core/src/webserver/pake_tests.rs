//! Pairing over SPAKE2 as Nightjar does it, and as somebody else might try.

use std::net::SocketAddr;

use moonshine_management::dto::{ClientDevice, ClientFamilyPreference, ClientPermissions, PairingOutcome};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::security_tests::{Fixture, PairingClient, caller, exchange, fixture};
use super::{Caller, WebLimits};
use crate::clients::pake::MAX_PER_ADDRESS;
use crate::clients::pake::tests::Client as Exchange;
use crate::clients::{PairingEvent, PendingApproval, invitation_proof};

const PEER: &str = "192.168.1.50:50000";
const ID: &str = "0123456789ABCDEF";

/// A device with a certificate of its own.
#[derive(Clone, Copy)]
struct Device([u8; 32]);

const TV: Device = Device([0x11; 32]);
const ATTACKER: Device = Device([0x99; 32]);

impl Device {
	fn fingerprint(self) -> String {
		hex::encode(self.0)
	}
}

type Reply = (u16, Value);

fn send(host: &Fixture, device: Device, step: &str, body: &Value) -> JoinHandle<Reply> {
	send_as(host, Some(device), true, step, body.to_string())
}

fn send_as(host: &Fixture, device: Option<Device>, https: bool, step: &str, body: String) -> JoinHandle<Reply> {
	send_from(host, PEER, device, https, step, body)
}

fn send_from(
	host: &Fixture,
	peer: &str,
	device: Option<Device>,
	https: bool,
	step: &str,
	body: String,
) -> JoinHandle<Reply> {
	let caller = Caller {
		fingerprint: device.map(Device::fingerprint),
		..caller(peer.parse::<SocketAddr>().unwrap(), None, https)
	};
	let request = format!(
		"POST /access/v1/pake/{step} HTTP/1.1\r\nHost: pc\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
		body.len()
	);
	let server = host.server.clone();
	tokio::spawn(async move {
		let answer = exchange(&server, caller, request).await;
		let (_, body) = answer.split_once("\r\n\r\n").unwrap();
		(
			answer[9..12].parse().unwrap(),
			serde_json::from_str(body).unwrap_or(Value::Null),
		)
	})
}

fn host_certificate(host: &Fixture) -> [u8; 32] {
	let fingerprint = hex::decode(host.client_manager.host_fingerprint().unwrap()).unwrap();
	fingerprint.try_into().unwrap()
}

fn start_body(exchange: &Exchange) -> Value {
	json!({ "unique_id": ID, "name": "Living room TV", "client_msg_hex": hex::encode(&exchange.message) })
}

/// `device` starts, and shows `pin`.
fn start(host: &Fixture, device: Device, pin: &str) -> (Exchange, JoinHandle<Reply>) {
	let exchange = Exchange::new(pin, device.0, host_certificate(host));
	let reply = send(host, device, "start", &start_body(&exchange));
	(exchange, reply)
}

/// The request of `device`, once the operator sees it.
async fn shown(host: &Fixture, device: Device) -> PendingApproval {
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
	loop {
		let mut requests = host.client_manager.pending_approvals().into_iter();
		if let Some(request) = requests.find(|request| request.fingerprint.as_ref() == Some(&device.fingerprint())) {
			return request;
		}
		assert!(std::time::Instant::now() < deadline, "no request");
		tokio::task::yield_now().await;
	}
}

/// `device` starts and somebody enters `entered`; its answer.
async fn answered(host: &Fixture, device: Device, pin: &str, entered: &str) -> (Exchange, Reply) {
	let (exchange, reply) = start(host, device, pin);
	let request = shown(host, device).await;
	host.client_manager
		.register_pin(&request.client_id, entered, &request.approval)
		.unwrap();
	(exchange, reply.await.unwrap())
}

fn proof(exchange: Exchange, answer: &Value) -> Option<Vec<u8>> {
	let bytes = |name: &str| hex::decode(answer[name].as_str().unwrap()).unwrap();
	exchange.finish(&bytes("host_msg_hex"), &bytes("host_confirm_hex"))
}

async fn finish(host: &Fixture, device: Device, answer: &Value, proof: &[u8]) -> Reply {
	let body = json!({ "session_id": answer["session_id"], "client_confirm_hex": hex::encode(proof) });
	send(host, device, "finish", &body).await.unwrap()
}

fn paired(host: &Fixture, device: Device) -> bool {
	host.client_manager.is_cert_paired(&device.fingerprint()).unwrap()
}

#[tokio::test]
async fn the_right_pin_pairs_the_certificate_of_the_connection() {
	let host = fixture(true, WebLimits::default());
	let (exchange, (status, answer)) = answered(&host, TV, "1234", "1234").await;
	assert_eq!(status, 200, "{answer}");
	assert!(!paired(&host, TV), "not before its proof");
	let proof = proof(exchange, &answer).expect("the host has the PIN");
	assert_eq!(
		finish(&host, TV, &answer, &proof).await,
		(200, json!({ "paired": true }))
	);
	assert!(paired(&host, TV) && host.client_manager.is_paired(ID.into()).unwrap());
	let clients = &host.client_manager;
	assert_eq!(clients.label(&TV.fingerprint()).as_deref(), Some("Living room TV"));
	assert_eq!(clients.permissions(&TV.fingerprint()), ClientPermissions::default());
	assert!(clients.pending_approvals().is_empty());
	// Once.
	assert_eq!(finish(&host, TV, &answer, &proof).await.0, 403);
}

#[tokio::test]
async fn nothing_else_pairs() {
	let host = fixture(true, WebLimits::default());
	// The client notices a wrong PIN by itself, and a proof it makes up is no help.
	let (exchange, (_, answer)) = answered(&host, TV, "0000", "1234").await;
	assert!(proof(exchange, &answer).is_none());
	assert_eq!(finish(&host, TV, &answer, &[0; 32]).await.0, 403);
	// The host's own proof, sent back.
	let (_, (_, answer)) = answered(&host, TV, "1234", "1234").await;
	let own = hex::decode(answer["host_confirm_hex"].as_str().unwrap()).unwrap();
	assert_eq!(finish(&host, TV, &answer, &own).await.0, 403);
	// A wrong proof ends the exchange.
	let (exchange, (_, answer)) = answered(&host, TV, "1234", "1234").await;
	let right = proof(exchange, &answer).unwrap();
	assert_eq!(finish(&host, TV, &answer, &[0; 32]).await.0, 403);
	assert_eq!(finish(&host, TV, &answer, &right).await.0, 403);
	// Somebody in between, who shows both sides certificates of its own.
	let exchange = Exchange::new("1234", TV.0, ATTACKER.0);
	let reply = send(&host, ATTACKER, "start", &start_body(&exchange));
	let request = shown(&host, ATTACKER).await;
	host.client_manager
		.register_pin(&request.client_id, "1234", &request.approval)
		.unwrap();
	assert!(proof(exchange, &reply.await.unwrap().1).is_none());
	// Exchanges that never were.
	for id in ["", "00112233445566778899aabbccddeeff"] {
		assert_eq!(finish(&host, TV, &json!({ "session_id": id }), &[0; 32]).await.0, 403);
	}
	assert!(!paired(&host, TV) && !paired(&host, ATTACKER));
}

/// Another certificate than the one that started neither pairs nor ends the exchange.
#[tokio::test]
async fn an_exchange_belongs_to_its_certificate() {
	let host = fixture(true, WebLimits::default());
	let (exchange, (_, answer)) = answered(&host, TV, "1234", "1234").await;
	let right = proof(exchange, &answer).unwrap();
	assert_eq!(finish(&host, ATTACKER, &answer, &right).await.0, 403);
	assert_eq!(finish(&host, ATTACKER, &answer, &[0; 32]).await.0, 403);
	assert!(!paired(&host, TV) && !paired(&host, ATTACKER));
	assert_eq!(finish(&host, TV, &answer, &right).await.0, 200);
	assert!(paired(&host, TV) && !paired(&host, ATTACKER));
}

/// The HTTP and the HTTPS listener each take 16 connections from an address.
#[tokio::test]
async fn one_address_leaves_places_for_others() {
	let host = fixture(true, WebLimits::default());
	for number in 0..16 {
		let moonlight = PairingClient::new(&format!("moonlight-{number}"), "1234");
		drop(moonlight.request_server_cert(&host.server));
		moonlight.wait_pending(&host.client_manager).await;
	}
	let mut waiting = Vec::new();
	for number in 0..MAX_PER_ADDRESS as u8 {
		waiting.push(start(&host, Device([number; 32]), "1234"));
		shown(&host, Device([number; 32])).await;
	}
	assert_eq!(start(&host, ATTACKER, "1234").1.await.unwrap().0, 429);
	// The same device again takes the place that it has.
	let again = start(&host, Device([0; 32]), "1234");
	assert_eq!(waiting.remove(0).1.await.unwrap().0, 403);
	shown(&host, Device([0; 32])).await;

	let exchange = Exchange::new("1234", TV.0, host_certificate(&host));
	let other = "192.168.1.51:50000";
	let _reply = send_from(&host, other, Some(TV), true, "start", start_body(&exchange).to_string());
	assert_eq!(shown(&host, TV).await.requester.to_string(), "192.168.1.51");
	drop(again);
}

/// Nightjar goes away without a word if it sees that the PIN was wrong.
#[tokio::test]
async fn an_answer_without_a_proof_is_a_failure_after_a_minute() {
	let host = fixture(true, WebLimits::default());
	let mut events = host.client_manager.subscribe();
	let (exchange, (_, answer)) = answered(&host, TV, "1234", "1234").await;
	let right = proof(exchange, &answer).unwrap();
	tokio::time::pause();
	tokio::time::advance(std::time::Duration::from_secs(59)).await;
	assert!(host.client_manager.pending_approvals()[0].approved);
	tokio::time::advance(std::time::Duration::from_secs(1)).await;
	assert!(host.client_manager.pending_approvals().is_empty());
	tokio::time::resume();
	assert_eq!(finish(&host, TV, &answer, &right).await.0, 403);
	assert!(!paired(&host, TV));
	let mut outcomes = Vec::new();
	while let Ok(event) = events.try_recv() {
		if let PairingEvent::Resolved { outcome, .. } = event {
			outcomes.push(outcome);
		}
	}
	assert_eq!(outcomes, [PairingOutcome::Failed]);
}

#[tokio::test]
async fn failed_attempts_run_out_and_do_not_cost_a_link() {
	let host = fixture(true, WebLimits::default());
	for attempt in 0..5 {
		let (status, _) = answered(&host, Device([attempt; 32]), "0000", "1234").await.1;
		assert_eq!(status, 200, "{attempt}");
	}
	let link = host.client_manager.invite(None).unwrap();
	let salt = [7; 16];
	let start_with_link = |device: Device| {
		let exchange = Exchange::new(&link.pin, device.0, host_certificate(&host));
		let mut body = start_body(&exchange);
		body["salt_hex"] = hex::encode_upper(salt).into();
		body["otp_auth"] = invitation_proof(&link, &salt).into();
		(exchange, send(&host, device, "start", &body))
	};
	let (status, answer) = start_with_link(TV).1.await.unwrap();
	assert_eq!(status, 429);
	assert!(answer["error"].is_string(), "Nightjar shows it");
	assert_eq!(start(&host, TV, "1234").1.await.unwrap().0, 429);
	assert!(
		host.client_manager
			.pending_approvals()
			.iter()
			.all(|request| request.approved),
		"nobody is asked"
	);
	let link_proof = invitation_proof(&link, &salt);
	assert!(
		host.client_manager.redeem_invitation(&salt, &link_proof).is_some(),
		"still there"
	);

	// Another server, whose link still works: the PIN is in it.
	let host = fixture(true, WebLimits::default());
	let link = host.client_manager.invite(Some(ClientDevice::Tv)).unwrap();
	let exchange = Exchange::new(&link.pin, TV.0, host_certificate(&host));
	let mut body = start_body(&exchange);
	body["salt_hex"] = hex::encode(salt).into();
	body["otp_auth"] = "00".repeat(32).into();
	assert_eq!(send(&host, TV, "start", &body).await.unwrap().0, 403);
	body["otp_auth"] = invitation_proof(&link, &salt).into();
	let (status, answer) = send(&host, TV, "start", &body).await.unwrap();
	assert_eq!(status, 200);
	let right = proof(exchange, &answer).unwrap();
	assert_eq!(finish(&host, TV, &answer, &right).await.0, 200);
	assert!(paired(&host, TV));
	let profile = host.client_manager.settings(&TV.fingerprint()).stream_profile.unwrap();
	assert_eq!(profile.device, Some(ClientDevice::Tv));
	assert_eq!(profile.family, ClientFamilyPreference::Nightjar);
	assert_eq!(send(&host, ATTACKER, "start", &body).await.unwrap().0, 403, "used");
}

#[tokio::test]
async fn malformed_requests_ask_nobody() {
	let host = fixture(true, WebLimits::default());
	let good = start_body(&Exchange::new("1234", TV.0, host_certificate(&host)));
	let with = |name: &str, value: Value| {
		let mut body = good.clone();
		body[name] = value;
		body.to_string()
	};
	for body in [
		String::new(),
		"{}".into(),
		"[1".into(),
		with("client_msg_hex", "41".into()),
		with("client_msg_hex", "zz".repeat(33).into()),
		with("client_msg_hex", "41".repeat(34).into()),
		// No point of the curve, and one of small order.
		with("client_msg_hex", format!("4102{}", "00".repeat(31)).into()),
		with("client_msg_hex", format!("4101{}", "00".repeat(31)).into()),
		with("unique_id", "".into()),
		with("unique_id", "a&uniqueid=b".into()),
		with("unique_id", "a".repeat(65).into()),
		with("name", "n".repeat(5000).into()),
		with("otp_auth", "00".into()),
	] {
		let reply = send_as(&host, Some(TV), true, "start", body.clone()).await.unwrap();
		assert_eq!(reply.0, 400, "{body}");
	}
	for body in ["{}", r#"{"session_id":"x","client_confirm_hex":"00"}"#] {
		assert_eq!(
			send_as(&host, Some(TV), true, "finish", body.into()).await.unwrap().0,
			400
		);
	}
	assert_eq!(
		send_as(&host, None, true, "start", good.to_string()).await.unwrap().0,
		400
	);
	assert_eq!(
		send_as(&host, Some(TV), false, "start", good.to_string())
			.await
			.unwrap()
			.0,
		404
	);
	assert!(host.client_manager.pending_approvals().is_empty());

	let off = fixture(false, WebLimits::default());
	assert_eq!(send(&off, TV, "start", &good).await.unwrap().0, 403);
	assert_eq!(
		send_as(&off, Some(TV), true, "finish", "{}".into()).await.unwrap().0,
		403
	);
}

#[tokio::test]
async fn requests_end_with_the_operator_the_time_and_the_client() {
	let limits = WebLimits {
		pairing_approval_timeout: std::time::Duration::from_millis(100),
		..Default::default()
	};
	let host = fixture(true, limits);
	assert_eq!(start(&host, TV, "1234").1.await.unwrap().0, 408);
	assert!(host.client_manager.pending_approvals().is_empty());

	let host = fixture(true, WebLimits::default());
	let (_, reply) = start(&host, TV, "1234");
	let request = shown(&host, TV).await;
	assert!(
		host.client_manager
			.reject_pairing(&request.client_id, &request.approval)
	);
	assert_eq!(reply.await.unwrap().0, 403);
	// The same device asks again: only the newer request counts.
	let (_, old) = start(&host, TV, "1234");
	let first = shown(&host, TV).await;
	let (exchange, new) = start(&host, TV, "5678");
	assert_eq!(old.await.unwrap().0, 403);
	let second = shown(&host, TV).await;
	let clients = &host.client_manager;
	assert!(clients.register_pin(&first.client_id, "1234", &first.approval).is_err());
	clients
		.register_pin(&second.client_id, "5678", &second.approval)
		.unwrap();
	assert!(
		clients
			.register_pin(&second.client_id, "5678", &second.approval)
			.is_err()
	);
	let answer = new.await.unwrap().1;
	// Trust that is taken away ends what is under way.
	clients.persistent_state().add_paired_cert("other".into()).unwrap();
	clients.revoke("other").unwrap();
	let right = proof(exchange, &answer).unwrap();
	assert_eq!(finish(&host, TV, &answer, &right).await.0, 403);
	assert!(!paired(&host, TV));
}

/// All Moonlight clients have the same ID, and anybody can use one over HTTP.
#[tokio::test]
async fn requests_with_the_same_id_do_not_touch_each_other() {
	let host = fixture(true, WebLimits::default());
	let (exchange, reply) = start(&host, TV, "1234");
	let request = shown(&host, TV).await;
	let (_, _other) = start(&host, ATTACKER, "1234");
	shown(&host, ATTACKER).await;
	let moonlight = PairingClient::new(ID, "4321");
	let certificate = moonlight.request_server_cert(&host.server);
	moonlight.wait_pending(&host.client_manager).await;
	// Even with the name of the request, Moonlight's way does not lead to it.
	let same = PairingClient::new(&request.client_id.replace('/', "%2F"), "1234");
	assert_ne!(same.request_server_cert(&host.server).await.unwrap().0, 200);
	assert!(!same.complete(&host.server).await);

	let clients = &host.client_manager;
	clients
		.register_pin(&request.client_id, "1234", &request.approval)
		.unwrap();
	assert!(!same.complete(&host.server).await);
	let (status, answer) = reply.await.unwrap();
	assert_eq!(status, 200);
	let right = proof(exchange, &answer).unwrap();
	assert_eq!(finish(&host, TV, &answer, &right).await.0, 200);
	assert!(paired(&host, TV) && !paired(&host, ATTACKER));

	// Moonlight's own pairing goes on as ever.
	let waiting = clients.pending_approval(ID).unwrap();
	clients.register_pin(ID, "4321", &waiting.approval).unwrap();
	assert_eq!(certificate.await.unwrap().0, 200);
	assert!(moonlight.complete(&host.server).await);
	assert!(clients.is_cert_paired(&moonlight.fingerprint()).unwrap());
}

/// Another client enters the PIN, and hears how it went.
#[tokio::test]
async fn a_paired_client_approves_it() {
	let host = fixture(true, WebLimits::default());
	let clients = &host.client_manager;
	clients.persistent_state().pair("phone".into(), "phone".into()).unwrap();
	let permissions = ClientPermissions {
		approve_devices: true,
		keyboard: false,
		..Default::default()
	};
	let sessions = &host.server.session_manager;
	clients.set_permissions(sessions, "phone", permissions).await.unwrap();
	let mut events = clients.subscribe();
	let (exchange, reply) = start(&host, TV, "1234");
	let request = shown(&host, TV).await;
	let approve = clients.approve_for("phone", &request.approval, "1234");
	let complete = async {
		let answer = reply.await.unwrap().1;
		let right = proof(exchange, &answer).unwrap();
		finish(&host, TV, &answer, &right).await
	};
	let (approved, finished) = tokio::join!(approve, complete);
	assert_eq!((approved, finished.0), (Ok(Some("Living room TV".into())), 200));
	assert!(
		!clients.permissions(&TV.fingerprint()).keyboard,
		"no more than the phone has"
	);
	let mut outcomes = Vec::new();
	while let Ok(event) = events.try_recv() {
		if let PairingEvent::Resolved { outcome, .. } = event {
			outcomes.push(outcome);
		}
	}
	assert_eq!(outcomes, [PairingOutcome::Paired]);
}

#[tokio::test]
async fn it_is_offered_while_pairing_is_on() {
	let mut host = fixture(true, WebLimits::default());
	let field = "<PairingPakeVersion>1</PairingPakeVersion>";
	let info = async |host: &Fixture| {
		let caller = caller(PEER.parse::<SocketAddr>().unwrap(), None, false);
		let request = "GET /serverinfo HTTP/1.1\r\nHost: pc\r\nConnection: close\r\n\r\n";
		exchange(&host.server, caller, request.into()).await
	};
	assert!(!info(&host).await.contains("PairingPakeVersion"));
	host.server.offers.pairing = true;
	assert!(info(&host).await.contains(field));
	let mut config = crate::config::Config::default();
	for on in [true, false] {
		config.webserver.enable_pairing = on;
		assert_eq!(crate::extensions::HostOffers::from(&config).pairing, on);
	}
}
