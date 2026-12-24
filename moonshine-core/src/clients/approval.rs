//! A paired client with the permission approves another one's pairing.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use moonshine_management::dto::{ClientPermissions, PairingOutcome};
use tokio::time::Instant;

use super::{ClientManager, PairingError, PairingEvent, PendingApproval};

/// How long the new client has to finish once its PIN was entered.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long wrong PINs of an address count.
const MEMORY: Duration = Duration::from_secs(5 * 60);
const MAX_WRONG: usize = 3;
/// A wrong PIN may have gone to a look-alike, which can work it out from its own
/// handshake while the real client still shows it.
const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotApproved {
	/// It expired, was answered, or the operator has already entered a PIN.
	Gone,
	WrongPin,
	Unconfirmed,
	/// A wrong PIN came from the same address just now.
	TooSoon,
	/// Too many did. The operator still can.
	TooMany,
}

/// Wrong PINs by the address of the client they were entered for.
#[derive(Default)]
pub(crate) struct WrongPins(Mutex<HashMap<IpAddr, Vec<Instant>>>);

impl WrongPins {
	fn check(&self, address: IpAddr, now: Instant) -> Result<(), NotApproved> {
		let mut wrong = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		wrong.retain(|_, times| {
			times.retain(|time| now.saturating_duration_since(*time) < MEMORY);
			!times.is_empty()
		});
		match wrong.get(&network(address)).map(Vec::as_slice) {
			Some(times) if times.len() >= MAX_WRONG => Err(NotApproved::TooMany),
			Some([.., last]) if now.saturating_duration_since(*last) < COOLDOWN => Err(NotApproved::TooSoon),
			_ => Ok(()),
		}
	}

	fn count(&self, address: IpAddr, now: Instant) {
		let mut wrong = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		wrong.entry(network(address)).or_default().push(now);
	}

	fn forget(&self, address: IpAddr) {
		let mut wrong = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		wrong.remove(&network(address));
	}
}

/// One device can have all addresses of an IPv6 /64.
fn network(address: IpAddr) -> IpAddr {
	match address.to_canonical() {
		IpAddr::V6(address) => {
			let [a, b, c, d, ..] = address.segments();
			Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into()
		},
		address => address,
	}
}

impl ClientManager {
	/// Requests that still wait for a PIN.
	pub(crate) fn waiting(&self) -> Vec<PendingApproval> {
		let now = Instant::now();
		let mut waiting = self.pending_approvals();
		waiting.retain(|request| !request.approved && request.approval_deadline > now);
		waiting
	}

	/// Enter `pin` for the request with the token `approval` on behalf of the paired
	/// client `approver`, and wait until the new client is paired. Returns its name.
	pub(crate) async fn approve_for(
		&self,
		approver: &str,
		approval: &str,
		pin: &str,
	) -> Result<Option<String>, NotApproved> {
		let request = self
			.waiting()
			.into_iter()
			.find(|request| request.approval == approval)
			.ok_or(NotApproved::Gone)?;
		self.wrong_pins.check(request.requester, Instant::now())?;
		let mut events = self.subscribe();
		self.register_approval(&request.client_id, pin, approval, request.name.clone(), Some(approver))
			.map_err(|_| NotApproved::Gone)?;
		let outcome = async {
			loop {
				match events.recv().await {
					Ok(PairingEvent::Resolved {
						approval: resolved,
						outcome,
						..
					}) if resolved == approval => return Some(outcome),
					Ok(_) => {},
					Err(_) => return None,
				}
			}
		};
		let refusal = match tokio::time::timeout(PATIENCE, outcome).await.ok().flatten() {
			Some(PairingOutcome::Paired) => {
				self.wrong_pins.forget(request.requester);
				return Ok(request.name);
			},
			Some(PairingOutcome::Failed | PairingOutcome::Replaced | PairingOutcome::Cancelled) => {
				NotApproved::WrongPin
			},
			Some(_) => return Err(NotApproved::Gone),
			None => {
				// The client saw that the PIN was wrong and went away.
				self.cancel_pairing(&request.client_id, approval, PairingOutcome::Failed);
				NotApproved::Unconfirmed
			},
		};
		self.wrong_pins.count(request.requester, Instant::now());
		Err(refusal)
	}

	/// What a client gets that `approver` lets in: no more than it has itself, and
	/// nothing that is off for new clients. Fails if it may not approve any more.
	pub(super) fn handed_on(&self, approver: &str) -> Result<ClientPermissions, PairingError> {
		let own = self.permissions(approver);
		let new = ClientPermissions::default();
		if !own.approve_devices {
			return Err(PairingError::NotApproved);
		}
		Ok(ClientPermissions {
			launch: own.launch && new.launch,
			other_sessions: own.other_sessions && new.other_sessions,
			keyboard: own.keyboard && new.keyboard,
			pointer: own.pointer && new.pointer,
			controllers: own.controllers && new.controllers,
			microphone: own.microphone && new.microphone,
			power: own.power && new.power,
			approve_devices: own.approve_devices && new.approve_devices,
			commands: own.commands && new.commands,
			clipboard: own.clipboard && new.clipboard,
			usb: own.usb && new.usb,
			upload_files: own.upload_files && new.upload_files,
			download_files: own.download_files && new.download_files,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn wrong_pins_slow_an_address_down_and_then_stop_it() {
		let wrong = WrongPins::default();
		let start = Instant::now();
		let at = |seconds| start + Duration::from_secs(seconds);
		let phone: IpAddr = "192.168.1.5".parse().unwrap();
		assert_eq!(wrong.check(phone, start), Ok(()));
		wrong.count(phone, start);
		assert_eq!(wrong.check(phone, at(29)), Err(NotApproved::TooSoon));
		assert_eq!(wrong.check("192.168.1.6".parse().unwrap(), at(1)), Ok(()));
		assert_eq!(wrong.check(phone, at(30)), Ok(()));
		wrong.count(phone, at(30));
		wrong.count(phone, at(60));
		assert_eq!(wrong.check(phone, at(200)), Err(NotApproved::TooMany));
		assert_eq!(wrong.check(phone, at(300)), Ok(()), "the first is forgotten");
		wrong.forget(phone);
		assert_eq!(wrong.check(phone, at(61)), Ok(()));

		wrong.count("2001:db8::1".parse().unwrap(), start);
		let neighbor = "2001:db8::ffff:2".parse().unwrap();
		assert_eq!(wrong.check(neighbor, at(1)), Err(NotApproved::TooSoon));
	}
}
