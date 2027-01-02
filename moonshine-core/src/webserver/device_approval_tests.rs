//! Pairing without the operator's PIN: another client's approval, and the link.

use moonshine_management::dto::ClientPermissions;
use serde_json::{Value, json};

use super::WebLimits;
use super::security_tests::{Fixture, PairingClient, fixture};

/// A host whose client `approver` may let others in, but has no keyboard itself.
async fn host() -> Fixture {
	let host = fixture(true, WebLimits::default());
	for client in ["approver", "other"] {
		let trust = host.client_manager.persistent_state();
		trust.pair(client.into(), client.into()).unwrap();
	}
	permit(&host, true).await;
	host
}

async fn permit(host: &Fixture, approve_devices: bool) {
	let permissions = ClientPermissions {
		keyboard: false,
		power: true,
		approve_devices,
		..Default::default()
	};
	host.client_manager
		.set_permissions(&host.server.session_manager, "approver", permissions)
		.await
		.unwrap();
}

async fn act(host: &Fixture, action: &str, body: Value) -> (u16, Value) {
	let answer = host
		.native(
			Some("approver"),
			"POST",
			&format!("pairing/{action}"),
			"",
			&body.to_string(),
		)
		.await;
	(answer.status, answer.body)
}

/// The only waiting request.
async fn waiting(host: &Fixture) -> Value {
	host.get("approver", "pairing/requests").await["requests"][0].clone()
}

#[tokio::test]
async fn a_paired_client_lets_another_one_in() {
	let host = host().await;
	for (method, route) in [("GET", "requests"), ("POST", "approve"), ("POST", "deny")] {
		let refused = host
			.native(Some("other"), method, &format!("pairing/{route}"), "", "{}")
			.await;
		assert_eq!(
			(refused.status, &refused.body["error"]["code"]),
			(403, &json!("permission_required"))
		);
	}
	let offered = host.get("approver", "capabilities").await;
	assert!(
		offered["features"]
			.as_array()
			.unwrap()
			.contains(&json!("pairing.approve"))
	);
	assert_eq!(offered["permissions"]["pairing_approve"], true);
	assert_eq!(
		host.get("other", "capabilities").await["permissions"]["pairing_approve"],
		false
	);

	let tv = PairingClient::new("tv", "4321");
	let certificate = tv.request_server_cert_with(&host.server, "&devicename=Living%20room%20TV");
	tv.wait_pending(&host.client_manager).await;
	let request = waiting(&host).await;
	assert_eq!(
		(&request["name"], &request["address"]),
		(&json!("Living room TV"), &json!("192.168.1.50"))
	);
	assert_eq!(
		act(&host, "approve", json!({ "id": request["id"], "pin": "12345" }))
			.await
			.0,
		422
	);
	assert_eq!(act(&host, "approve", json!({ "id": "x", "pin": "4321" })).await.0, 404);

	let finish = async {
		assert_eq!(certificate.await.unwrap().0, 200);
		assert_eq!(waiting(&host).await, Value::Null, "it has its PIN");
		tv.complete(&host.server).await
	};
	let approve = act(&host, "approve", json!({ "id": request["id"], "pin": "4321" }));
	let (approved, finished) = tokio::join!(approve, finish);
	assert!(finished);
	assert_eq!(approved, (200, json!({ "name": "Living room TV" })));
	let new = host.client_manager.permissions(&tv.fingerprint());
	let expected = ClientPermissions {
		keyboard: false,
		..Default::default()
	};
	assert_eq!(new, expected, "no more than the approver has, and nothing extra");
	assert_eq!(
		host.client_manager.label(&tv.fingerprint()).as_deref(),
		Some("Living room TV")
	);
}

#[tokio::test]
async fn a_wrong_pin_a_denial_and_a_lost_permission_let_nobody_in() {
	let host = host().await;
	let start = async |pin: &str| {
		let client = PairingClient::new("tv", pin);
		let certificate = client.request_server_cert(&host.server);
		client.wait_pending(&host.client_manager).await;
		(client, certificate, waiting(&host).await)
	};

	let (_, denied, request) = start("1111").await;
	assert_eq!(request["name"], "Unnamed device", "Moonlight's constant is no name");
	assert_eq!(
		act(&host, "deny", json!({ "id": request["id"] })).await,
		(200, json!({ "requests": [] }))
	);
	assert_eq!(denied.await.unwrap().0, 400);
	assert_eq!(act(&host, "deny", json!({ "id": request["id"] })).await.0, 404);

	// The approver loses the right while the other client finishes.
	let (client, certificate, request) = start("1111").await;
	let finish = async {
		assert_eq!(certificate.await.unwrap().0, 200);
		permit(&host, false).await;
		client.complete(&host.server).await
	};
	let approve = act(&host, "approve", json!({ "id": request["id"], "pin": "1111" }));
	let (_, finished) = tokio::join!(approve, finish);
	assert!(!finished && !host.client_manager.is_cert_paired(&client.fingerprint()).unwrap());
	permit(&host, true).await;

	// That counted as one wrong PIN: wait it out in another host.
	let host = self::host().await;
	let client = PairingClient::new("tv", "1111");
	let certificate = client.request_server_cert(&host.server);
	client.wait_pending(&host.client_manager).await;
	let request = waiting(&host).await;
	let finish = async {
		assert_eq!(certificate.await.unwrap().0, 200);
		client.complete(&host.server).await
	};
	let approve = act(&host, "approve", json!({ "id": request["id"], "pin": "2222" }));
	let ((status, refused), finished) = tokio::join!(approve, finish);
	assert!(!finished);
	assert_eq!((status, &refused["error"]["code"]), (422, &json!("wrong_pin")));

	let again = PairingClient::new("tv", "3333");
	let _certificate = again.request_server_cert(&host.server);
	again.wait_pending(&host.client_manager).await;
	let request = waiting(&host).await;
	let (status, refused) = act(&host, "approve", json!({ "id": request["id"], "pin": "3333" })).await;
	assert_eq!((status, &refused["error"]["code"]), (409, &json!("pairing_cooldown")));
	assert_eq!(
		waiting(&host).await["id"],
		request["id"],
		"the operator can still approve it"
	);
}

#[tokio::test]
async fn a_link_pairs_one_client_without_a_pin() {
	let host = host().await;
	let secret = host.client_manager.invite(None).unwrap();
	let proof =
		|client: &PairingClient| format!("&otpauth={}", crate::clients::invitation_proof(&secret, &client.salt));
	let wrong = PairingClient::new("phone", &secret.pin);
	let (status, body) = wrong
		.request_server_cert_with(&host.server, "&otpauth=00")
		.await
		.unwrap();
	assert_eq!((status, body.contains("<paired>0</paired>")), (200, true), "{body}");
	assert!(!body.contains("plaincert") && host.client_manager.pending_approvals().is_empty());

	let phone = PairingClient::new("phone", &secret.pin);
	let (status, body) = phone
		.request_server_cert_with(&host.server, &(proof(&phone) + "&devicename=Phone"))
		.await
		.unwrap();
	assert_eq!((status, body.contains("<paired>1</paired>")), (200, true), "{body}");
	assert!(phone.complete(&host.server).await);
	assert_eq!(
		host.client_manager.label(&phone.fingerprint()).as_deref(),
		Some("Phone")
	);
	assert_eq!(
		host.client_manager.permissions(&phone.fingerprint()),
		ClientPermissions::default()
	);

	let second = PairingClient::new("tablet", &secret.pin);
	let (_, body) = second
		.request_server_cert_with(&host.server, &proof(&second))
		.await
		.unwrap();
	assert!(body.contains("<paired>0</paired>"), "used");
}
