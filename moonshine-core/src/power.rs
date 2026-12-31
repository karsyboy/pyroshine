//! Sleep, hibernation, restart and shutdown of this PC for a paired client.
//!
//! logind decides whether Pyroshine may do it. Its service has no login session,
//! so that takes the polkit rule `dist/51-pyroshine-power.rules`, which the
//! packages ship but do not activate: applications in Game Mode run with the
//! service's groups and reach the system bus, so the rule also works for them.
//!
//! The idea and the wire formats are Rubylight's; the logind calls follow
//! Moonshine's `nightjar` branch (88f3d5c6).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::OnceCell;
use zbus::Connection;
use zbus::zvariant::{DynamicType, Type};

/// How long a client may think about its confirmation.
pub(crate) const TOKEN_LIFETIME: Duration = Duration::from_secs(30);
/// logind answers at once or not at all. `/serverinfo` waits for it. A test starts a bus of its
/// own first, which takes longer than this on a busy machine.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 2 });

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PowerAction {
	Sleep,
	Hibernate,
	Restart,
	ShutDown,
}

impl PowerAction {
	/// logind's question and method, and the kind of inhibitor that blocks it.
	fn logind(self) -> (&'static str, &'static str, &'static str) {
		match self {
			Self::Sleep => ("CanSuspend", "Suspend", "sleep"),
			Self::Hibernate => ("CanHibernate", "Hibernate", "sleep"),
			Self::Restart => ("CanReboot", "Reboot", "shutdown"),
			Self::ShutDown => ("CanPowerOff", "PowerOff", "shutdown"),
		}
	}
}

/// What a token confirms. Clients ask for the two in different places.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Confirms {
	/// `/power-actions/v1`: sleep only.
	Sleep,
	/// The native API's `/power`: everything else.
	Power,
}

#[derive(Default)]
pub(crate) struct Power {
	/// Instead of the system bus.
	address: Option<String>,
	bus: OnceCell<Connection>,
	/// Each client's latest token, by its certificate.
	tokens: Mutex<HashMap<(String, Confirms), (String, Instant)>>,
}

impl Power {
	#[cfg(test)]
	pub(crate) fn on_bus(address: &str) -> Self {
		Self {
			address: Some(address.to_owned()),
			..Default::default()
		}
	}

	/// Whether this PC can do `action` and logind lets Pyroshine.
	pub(crate) async fn can(&self, action: PowerAction) -> bool {
		let question = action.logind().0;
		match self.call::<String>(question, &()).await {
			// `inhibited`: something holds it back at the moment, see `blocker`.
			Ok(answer) if answer == "yes" || answer == "inhibited" => true,
			Ok(answer) => {
				tracing::debug!(%answer, "logind refuses {question}");
				false
			},
			Err(error) => {
				tracing::debug!(%error, "Cannot ask logind {question}");
				false
			},
		}
	}

	/// The program that asked logind to hold `action` back, and why.
	pub(crate) async fn blocker(&self, action: PowerAction) -> Option<String> {
		type Inhibitor = (String, String, String, String, u32, u32);
		let kind = action.logind().2;
		let inhibitors: Vec<Inhibitor> = match self.call("ListInhibitors", &()).await {
			Ok(inhibitors) => inhibitors,
			Err(error) => {
				// logind enforces them itself.
				tracing::debug!(%error, "Cannot list logind's inhibitors");
				return None;
			},
		};
		inhibitors
			.into_iter()
			.find(|(what, _, _, mode, ..)| mode.starts_with("block") && what.split(':').any(|what| what == kind))
			.map(|(_, who, why, ..)| match why.as_str() {
				"" => who,
				why => format!("{who} ({why})"),
			})
	}

	pub(crate) async fn run(&self, action: PowerAction) -> zbus::Result<()> {
		// Not interactive: nobody is there to enter a password.
		self.call(action.logind().1, &(false,)).await
	}

	async fn call<T>(&self, method: &str, arguments: &(impl serde::Serialize + DynamicType)) -> zbus::Result<T>
	where
		T: for<'d> serde::Deserialize<'d> + Type,
	{
		let answer = async {
			let bus = self
				.bus
				.get_or_try_init(|| async {
					match &self.address {
						Some(address) => zbus::connection::Builder::address(address.as_str())?.build().await,
						None => Connection::system().await,
					}
				})
				.await?;
			bus.call_method(
				Some("org.freedesktop.login1"),
				"/org/freedesktop/login1",
				Some("org.freedesktop.login1.Manager"),
				method,
				arguments,
			)
			.await?
			.body()
			.deserialize()
		};
		tokio::time::timeout(PATIENCE, answer)
			.await
			.unwrap_or_else(|_| Err(zbus::Error::Failure("no answer in time".into())))
	}

	/// A new token for `client`, which replaces its earlier one. `None` without
	/// random bytes.
	pub(crate) fn issue(&self, client: &str, confirms: Confirms, now: Instant) -> Option<String> {
		let mut bytes = [0; 32];
		aws_lc_rs::rand::fill(&mut bytes).ok()?;
		let token = hex::encode(bytes);
		let mut tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
		tokens.retain(|_, (_, made)| now.saturating_duration_since(*made) < TOKEN_LIFETIME);
		tokens.insert((client.to_owned(), confirms), (token.clone(), now));
		Some(token)
	}

	/// Whether `token` is `client`'s and still good. It is not afterwards.
	pub(crate) fn spend(&self, client: &str, confirms: Confirms, token: &str, now: Instant) -> bool {
		let mut tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
		let key = (client.to_owned(), confirms);
		let good = tokens
			.get(&key)
			.is_some_and(|(known, made)| known == token && now.saturating_duration_since(*made) < TOKEN_LIFETIME);
		if good {
			tokens.remove(&key);
		}
		good
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use std::sync::Arc;

	use super::*;
	use crate::management::dbus_tests::PrivateBus;

	/// A logind that records what it is asked to do.
	#[derive(Clone, Default)]
	pub(crate) struct FakeLogind(Arc<Mutex<State>>);

	#[derive(Default)]
	pub(crate) struct State {
		pub answer: String,
		pub inhibitors: Vec<(String, String, String, String, u32, u32)>,
		pub done: Vec<&'static str>,
	}

	impl FakeLogind {
		pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, State> {
			self.0.lock().unwrap()
		}

		pub(crate) fn block(&self, what: &str, who: &str, mode: &str) {
			let inhibitor = (what.into(), who.into(), "a reason".into(), mode.into(), 1000, 1);
			self.state().inhibitors.push(inhibitor);
		}
	}

	#[zbus::interface(name = "org.freedesktop.login1.Manager")]
	impl FakeLogind {
		fn can_suspend(&self) -> String {
			self.state().answer.clone()
		}
		fn can_reboot(&self) -> String {
			self.state().answer.clone()
		}
		fn can_power_off(&self) -> String {
			self.state().answer.clone()
		}
		fn can_hibernate(&self) -> String {
			"na".into()
		}
		fn list_inhibitors(&self) -> Vec<(String, String, String, String, u32, u32)> {
			self.state().inhibitors.clone()
		}
		fn suspend(&self, _interactive: bool) {
			self.state().done.push("suspend");
		}
		fn reboot(&self, _interactive: bool) {
			self.state().done.push("reboot");
		}
		fn power_off(&self, _interactive: bool) {
			self.state().done.push("power off");
		}
	}

	/// A power control on a bus of its own, with a logind that permits everything
	/// but hibernation.
	pub(crate) async fn fake() -> (Power, FakeLogind, (PrivateBus, Connection)) {
		let bus = PrivateBus::start();
		let logind = FakeLogind::default();
		logind.state().answer = "yes".into();
		let connection = bus.connect().await;
		connection
			.object_server()
			.at("/org/freedesktop/login1", logind.clone())
			.await
			.unwrap();
		connection.request_name("org.freedesktop.login1").await.unwrap();
		(Power::on_bus(bus.address()), logind, (bus, connection))
	}

	#[tokio::test]
	async fn logind_decides_and_acts() {
		let (power, logind, _bus) = fake().await;
		assert!(power.can(PowerAction::Sleep).await);
		assert!(!power.can(PowerAction::Hibernate).await);
		logind.state().answer = "challenge".into();
		assert!(!power.can(PowerAction::Sleep).await, "a password is needed: no rule");

		assert_eq!(power.blocker(PowerAction::Sleep).await, None);
		logind.block("handle-lid-switch", "Lid", "block");
		logind.block("sleep", "Clock", "delay");
		logind.block("shutdown:sleep", "Updater", "block");
		assert_eq!(
			power.blocker(PowerAction::ShutDown).await.as_deref(),
			Some("Updater (a reason)")
		);

		power.run(PowerAction::Sleep).await.unwrap();
		power.run(PowerAction::Restart).await.unwrap();
		power.run(PowerAction::ShutDown).await.unwrap();
		assert_eq!(logind.state().done, ["suspend", "reboot", "power off"]);
		assert!(power.run(PowerAction::Hibernate).await.is_err());
	}

	#[tokio::test]
	async fn without_a_system_bus_nothing_is_offered() {
		let power = Power::on_bus("unix:path=/nonexistent/bus");
		assert!(!power.can(PowerAction::Sleep).await);
		assert_eq!(power.blocker(PowerAction::Sleep).await, None);
	}

	#[test]
	fn a_token_works_once_for_its_client_and_purpose() {
		let power = Power::default();
		let now = Instant::now();
		let token = power.issue("tv", Confirms::Sleep, now).unwrap();
		assert_eq!(token.len(), 64);
		assert!(!power.spend("phone", Confirms::Sleep, &token, now));
		assert!(!power.spend("tv", Confirms::Power, &token, now));
		assert!(power.spend("tv", Confirms::Sleep, &token, now));
		assert!(!power.spend("tv", Confirms::Sleep, &token, now), "spent");

		let old = power.issue("tv", Confirms::Power, now).unwrap();
		let new = power.issue("tv", Confirms::Power, now).unwrap();
		assert!(!power.spend("tv", Confirms::Power, &old, now), "replaced");
		assert!(
			!power.spend("tv", Confirms::Power, &new, now + TOKEN_LIFETIME),
			"expired"
		);
	}
}
