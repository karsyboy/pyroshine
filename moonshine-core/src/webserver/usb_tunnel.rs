//! `GET /api/native/v1/usb/tunnel`: the connection that carries one USB device of a client (see
//! `crate::usb`). It leaves HTTP, with the token that the client's control stream was given.

use http_body_util::Full;
use hyper::header::{CONNECTION, UPGRADE};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use moonshine_management::dto::ClientPermissions;

use super::Webserver;
use super::native_api::{Answer, Refusal};
use crate::session::manager::SessionOwner;
use crate::usb;

impl Webserver {
	pub(super) async fn usb_tunnel(
		&self,
		mut request: Request<hyper::body::Incoming>,
		client: &str,
		permissions: ClientPermissions,
	) -> Answer {
		let host = self.session_manager.usb();
		if !host.offered() || !permissions.usb {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"usb_disabled",
				"This PC does not take this device's USB devices.",
			));
		}
		let header = |name| request.headers().get(name).and_then(|value| value.to_str().ok());
		if !header(UPGRADE.as_str()).is_some_and(|value| value.eq_ignore_ascii_case(usb::UPGRADE)) {
			return Err(Refusal::new(
				StatusCode::BAD_REQUEST,
				"invalid_request",
				"The USB tunnel needs an upgrade.",
			));
		}
		// Only the client that streams gets tokens; another one that has it gets nothing.
		let (_, session) = self.session_manager.client_session(client).await;
		let owner = session.is_some_and(|session| session.owner == SessionOwner::You);
		let tunnel = header(usb::TOKEN_HEADER)
			.filter(|_| owner)
			.and_then(|token| host.open(token));
		let Some(tunnel) = tunnel else {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"No USB device waits for this tunnel.",
			));
		};
		// The server is done with the connection once it is upgraded. The device then ends with
		// its stream.
		let upgrade = hyper::upgrade::on(&mut request);
		tokio::spawn(async move {
			match upgrade.await {
				Ok(connection) => tunnel.run(TokioIo::new(connection)).await,
				Err(error) => {
					tracing::warn!(%error, "The tunnel of a USB device failed");
					tunnel.failed();
				},
			}
		});
		Ok(Response::builder()
			.status(StatusCode::SWITCHING_PROTOCOLS)
			.header(CONNECTION, "Upgrade")
			.header(UPGRADE, usb::UPGRADE)
			.body(Full::default())
			.expect("the response is valid"))
	}
}
