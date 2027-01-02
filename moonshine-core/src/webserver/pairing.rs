use moonshine_management::dto::{ClientDevice, ClientFamilyPreference, ClientProfile};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration, time::SystemTime};

use async_shutdown::ShutdownManager;
use http_body_util::Full;
use hyper::{
	Response,
	body::Bytes,
	header::{self, HeaderValue},
};
use moonshine_management::dto::PairingOutcome;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::ShutdownReason;
use crate::clients::{ClientManager, PairingError, PendingClient, new_approval_token};
use crate::webserver::responses::bad_request;

// Notifications never wait for user interaction. One worker and a global
// cooldown bound D-Bus work even when clients repeatedly replace one ID.
static NOTIFICATION_BUSY: AtomicBool = AtomicBool::new(false);
static LAST_NOTIFICATION: Mutex<Option<Instant>> = Mutex::new(None);

struct PairingWaitGuard<'a> {
	manager: &'a ClientManager,
	id: &'a str,
	approval: &'a str,
	approved: bool,
}
impl Drop for PairingWaitGuard<'_> {
	fn drop(&mut self) {
		if !self.approved {
			self.manager
				.cancel_pairing(self.id, self.approval, PairingOutcome::Cancelled);
		}
	}
}

/// Fallback desktop notification. While the desktop tray runs it receives the
/// pairing request over the management interface and notifies the operator
/// itself (opening the request in the web interface), so this is skipped.
/// The text names where to approve; it carries no request token or secret.
fn notify_operator(where_to_approve: String) {
	let Ok(mut last) = LAST_NOTIFICATION.lock() else {
		return;
	};
	if last.is_some_and(|time| time.elapsed() < Duration::from_secs(30))
		|| NOTIFICATION_BUSY.swap(true, Ordering::AcqRel)
	{
		return;
	}
	*last = Some(Instant::now());
	tokio::spawn(async move {
		let _ = tokio::time::timeout(Duration::from_secs(3), async {
			let connection = crate::runtime::desktop_bus().await?;
			let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
			let name =
				zbus::names::BusName::try_from("org.freedesktop.Notifications").expect("valid notification bus name");
			if !dbus.name_has_owner(name).await? {
				return Ok::<(), zbus::Error>(());
			}
			let proxy = zbus::Proxy::new(
				&connection,
				"org.freedesktop.Notifications",
				"/org/freedesktop/Notifications",
				"org.freedesktop.Notifications",
			)
			.await?;
			let hints = HashMap::<&str, zbus::zvariant::Value<'_>>::new();
			let _: u32 = proxy
				.call(
					"Notify",
					&(
						"Pyroshine",
						0u32,
						"pyroshine",
						"Received pairing request",
						where_to_approve.as_str(),
						Vec::<&str>::new(),
						hints,
						30_000i32,
					),
				)
				.await?;
			Ok(())
		})
		.await;
		NOTIFICATION_BUSY.store(false, Ordering::Release);
	});
}

/// Why a step is answered with 400: the text the client gets.
struct Refused(String);

impl From<&str> for Refused {
	fn from(message: &str) -> Self {
		Self(message.to_string())
	}
}

type Answer = Result<Response<Full<Bytes>>, Refused>;
type Params = HashMap<String, String>;

fn required(params: &mut Params, name: &str) -> Result<String, Refused> {
	params
		.remove(name)
		.ok_or_else(|| Refused(format!("Expected '{name}' in request, got {:?}.", params.keys())))
}

fn required_bytes(params: &mut Params, name: &str) -> Result<Vec<u8>, Refused> {
	hex::decode(required(params, name)?).map_err(|e| Refused(e.to_string()))
}

/// Log why a step failed; the client gets only `message`.
fn step_failed(message: &'static str) -> impl Fn(PairingError) -> Refused {
	move |error| {
		tracing::warn!(%error, "{message}");
		message.into()
	}
}

/// Build a `<root status_code="200"><paired>1</paired>…</root>` XML response.
fn paired_xml_response(inner: impl std::fmt::Display) -> Response<Full<Bytes>> {
	let body = format!("<root status_code=\"200\"><paired>1</paired>{inner}</root>");
	let mut response = Response::new(Full::new(Bytes::from(body)));
	response
		.headers_mut()
		.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
	response
}

/// How a client is told no without an error.
fn declined() -> Response<Full<Bytes>> {
	super::responses::xml_document("<root status_code=\"200\"><paired>0</paired></root>".into())
}

/// Why a client that wants to pair does not get on.
pub(super) enum NotAdmitted {
	/// The request could not be made or approved.
	Failed(PairingError),
	/// Nobody entered the PIN.
	TimedOut,
	ShuttingDown,
	/// It was rejected, or a newer one replaced it.
	Gone,
}

/// The request that the operator, or another client, approves.
pub(super) struct Wish {
	pub id: String,
	pub name: Option<String>,
	/// Moonlight's certificate and salt.
	pub pem: String,
	pub salt: [u8; 16],
	pub pake: Option<crate::clients::pake::Request>,
	/// The PIN of the pairing link that the client proved to have.
	pub invited: Option<(String, Option<ClientDevice>)>,
}

/// What pairing needs from the server.
pub(super) struct Pairing<'a> {
	pub local_address: Option<SocketAddr>,
	pub peer_address: SocketAddr,
	/// The server's certificate (PEM).
	pub server_certificate: &'a str,
	pub clients: &'a ClientManager,
	pub approval_timeout: Duration,
	pub shutdown: &'a ShutdownManager<ShutdownReason>,
}

impl Pairing<'_> {
	/// Handle a pairing request from a client.
	///
	/// Over HTTP the client obtains the host certificate and trades encrypted
	/// challenges, then submits its signed pairing secret. The host persists
	/// trust at that point. Over HTTPS the client confirms the new credential
	/// with `phrase=pairchallenge`.
	///
	/// The initial `getservercert` waits for operator approval, bounded by
	/// `approval_timeout`.
	pub async fn handle(&self, mut params: Params) -> Response<Full<Bytes>> {
		let phrase = params.remove("phrase");
		// Snapshot the generation before a protocol step. Failure cleanup cannot
		// remove a request that replaced it while the step was being handled.
		// Unapproved requests reject premature steps without consuming approval.
		let cleanup = match (phrase.as_deref(), params.get("uniqueid")) {
			(Some("getservercert"), _) | (_, None) => None,
			(_, Some(id)) => self
				.clients
				.pending_approval(id)
				.filter(|pending| !pending.pake)
				.map(|pending| (id.clone(), pending.approval)),
		};
		let was_approved = cleanup
			.as_ref()
			.is_some_and(|(id, approval)| self.clients.approved(id, approval));
		let generation = cleanup.as_ref().map(|(_, approval)| approval.as_str());
		let answer = match phrase.as_deref() {
			Some("getservercert") => self.server_certificate(params).await,
			Some("pairchallenge") => pair_challenge(params),
			Some(unknown) => Err(Refused(format!("Unknown pair phrase received: {unknown}"))),
			None if params.contains_key("clientchallenge") => self.client_challenge(params, generation),
			None if params.contains_key("serverchallengeresp") => self.server_challenge_response(params, generation),
			None if params.contains_key("clientpairingsecret") => self.client_pairing_secret(params, generation),
			None => Err(Refused(format!(
				"Unknown pair command with parameter names: {:?}",
				params.keys()
			))),
		};
		answer.unwrap_or_else(|Refused(message)| {
			tracing::warn!("{message}");
			if was_approved && let Some((id, approval)) = &cleanup {
				self.clients.cancel_pairing(id, approval, PairingOutcome::Failed);
			}
			bad_request(message)
		})
	}

	async fn server_certificate(&self, mut params: Params) -> Answer {
		// PEM is expected to be a string
		let pem = String::from_utf8(required_bytes(&mut params, "clientcert")?)
			.map_err(|e| Refused(format!("Failed to parse client cert as utf8: {e}")))?;
		let id = required(&mut params, "uniqueid")?;
		let salt: [u8; 16] = required_bytes(&mut params, "salt")?.try_into().map_err(|e| {
			Refused(format!(
				"Failed to parse salt value, expected exactly 16 values but got {e:?}"
			))
		})?;
		// Moonlight's constant names no device.
		let name = params
			.remove("devicename")
			.filter(|name| name != "roth")
			.and_then(|name| crate::clients::normalize_client_label(&name).ok().flatten());
		let invited = match params.remove("otpauth") {
			Some(proof) => match self.clients.redeem_invitation(&salt, &proof) {
				Some(pin) => Some(pin),
				None => {
					tracing::warn!(requester = %self.peer_address, "Refused a pairing link that is wrong, used or expired");
					return Ok(declined());
				},
			},
			None => None,
		};
		let wish = Wish {
			id,
			name,
			pem,
			salt,
			pake: None,
			invited,
		};
		self.admit(wish).await.map_err(|reason| match reason {
			NotAdmitted::Failed(error) => step_failed("Failed to start pairing client")(error),
			NotAdmitted::TimedOut => "Pairing was not approved in time.".into(),
			NotAdmitted::ShuttingDown => "Server is shutting down.".into(),
			NotAdmitted::Gone => "Pairing request expired or was replaced.".into(),
		})?;
		Ok(paired_xml_response(format!(
			"<plaincert>{}</plaincert>",
			hex::encode(self.server_certificate)
		)))
	}

	/// Wait until the client's PIN is entered. Returns the token of its request, which
	/// is then approved and still pending. It ends if the client goes away meanwhile.
	pub async fn admit(&self, wish: Wish) -> Result<String, NotAdmitted> {
		let Wish {
			id,
			name,
			pem,
			salt,
			pake,
			invited,
		} = wish;
		let approval = new_approval_token().map_err(NotAdmitted::Failed)?;

		let pin_notify = Arc::new(Notify::new());
		// Register interest before the request becomes visible to the operator, so a
		// PIN submitted immediately cannot be missed.
		let pin_notified = pin_notify.notified();
		tokio::pin!(pin_notified);
		pin_notified.as_mut().enable();

		self.clients.ensure_cleanup(self.shutdown.clone());
		self.clients
			.start_pairing(PendingClient {
				deadline: Instant::now() + self.approval_timeout + Duration::from_secs(60),
				id: id.clone(),
				pem,
				salt,
				pin_notify: pin_notify.clone(),
				approval: approval.clone(),
				requester: self.peer_address.ip(),
				received_at: SystemTime::now(),
				approval_deadline: Instant::now() + self.approval_timeout,
				name,
				label: None,
				profile: None,
				approver: None,
				key: None,
				server_secret: None,
				server_challenge: None,
				client_hash: None,
				pake,
			})
			.map_err(NotAdmitted::Failed)?;
		let mut guard = PairingWaitGuard {
			manager: self.clients,
			id: &id,
			approval: &approval,
			approved: false,
		};
		if let Some((pin, device)) = invited {
			let profile = ClientProfile {
				device,
				family: ClientFamilyPreference::Nightjar,
				..Default::default()
			};
			self.clients
				.register_pin_with_profile(&id, &pin, &approval, None, Some(profile))
				.map_err(NotAdmitted::Failed)?;
			tracing::info!(requester = %self.peer_address, "Pairing a client that has the pairing link");
		} else if self.local_address.is_some() {
			self.tell_operator();
		}

		tokio::select! {
			_ = &mut pin_notified => {},
			_ = tokio::time::sleep(self.approval_timeout) => {
				self.clients.cancel_pairing(&id, &approval, PairingOutcome::Expired);
				return Err(NotAdmitted::TimedOut);
			},
			_ = self.shutdown.wait_shutdown_triggered() => {
				self.clients.cancel_pairing(&id, &approval, PairingOutcome::Cleared);
				return Err(NotAdmitted::ShuttingDown);
			},
		}
		if !self.clients.approved(&id, &approval) {
			return Err(NotAdmitted::Gone);
		}
		guard.approved = true;
		drop(guard);
		Ok(approval)
	}

	/// Tell the operator where to approve. Approval needs the web interface's
	/// sign-in, the tray or `pyroshine pair`; none of them is a link that
	/// approves anything by itself.
	fn tell_operator(&self) {
		let where_to_approve = match self.clients.operator_page() {
			Some(page) => format!("Open {page} to enter the PIN, or run `pyroshine pair` on the host."),
			None => "Run `pyroshine pair` on the host to enter the PIN.".to_string(),
		};
		tracing::info!(
			requester = %self.peer_address,
			"Waiting for the host operator to approve pairing. {where_to_approve}"
		);
		if !self.clients.operator_ui_present() {
			notify_operator(where_to_approve);
		}
	}

	fn client_challenge(&self, mut params: Params, generation: Option<&str>) -> Answer {
		let id = required(&mut params, "uniqueid")?;
		let challenge = required_bytes(&mut params, "clientchallenge")?;
		let response = self
			.clients
			.client_challenge(&id, generation, challenge)
			.map_err(step_failed("Failed to process client challenge"))?;
		Ok(paired_xml_response(format!(
			"<challengeresponse>{}</challengeresponse>",
			hex::encode(response)
		)))
	}

	fn server_challenge_response(&self, mut params: Params, generation: Option<&str>) -> Answer {
		let response = required_bytes(&mut params, "serverchallengeresp")?;
		let id = required(&mut params, "uniqueid")?;
		let secret = self
			.clients
			.server_challenge_response(&id, generation, response)
			.map_err(step_failed("Failed to process server challenge response"))?;
		Ok(paired_xml_response(format!(
			"<pairingsecret>{}</pairingsecret>",
			hex::encode(secret)
		)))
	}

	fn client_pairing_secret(&self, mut params: Params, generation: Option<&str>) -> Answer {
		let secret = required_bytes(&mut params, "clientpairingsecret")?;
		let id = required(&mut params, "uniqueid")?;
		self.clients
			.check_client_pairing_secret(&id, generation, secret)
			.map_err(step_failed("Failed to check client pairing secret"))?;
		Ok(paired_xml_response(""))
	}
}

fn pair_challenge(params: Params) -> Answer {
	if !params.contains_key("uniqueid") {
		return Err(Refused(format!(
			"Expected 'uniqueid' in pair challenge, got {:?}.",
			params.keys()
		)));
	}
	// Client is not persisted here; it is only persisted after the
	// RSA signature verification succeeds in the clientpairingsecret step.
	Ok(paired_xml_response(""))
}
