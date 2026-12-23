//! Keyboard layout of the session, discovered from the host by default.

use serde::{Deserialize, Serialize};
use smithay::input::keyboard::XkbConfig;

use super::state::MoonshineCompositor;
use crate::session::capture::input::KeyboardLayout;
// The shared capture contract this backend produces; submodules reach it as
// `super::super::frame` and `super::super::admission`.

/// How long [`KeyboardConfig::resolve`] waits for systemd-localed.
const LOCALED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The layout when none is configured and the host's cannot be read.
const FALLBACK_LAYOUT: &str = "us";

/// As `layout`: the client's.
const CLIENT_LAYOUT: &str = "client";

/// Keyboard configuration for the compositor's XKB state.
///
/// An empty `layout` (the default) uses the host's X11 keymap, as `localectl`
/// shows it, for each stream. `client` uses the layout of the client's keyboard,
/// and the host's for a client that does not tell it.
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct KeyboardConfig {
	/// XKB layout, for example `us` or `de`; empty for the host's, `client` for
	/// the client's.
	pub layout: String,
	/// XKB variant; empty for the host's when `layout` is empty.
	pub variant: String,
	/// XKB model; empty for the host's when `layout` is empty.
	pub model: String,
	/// XKB options; unset for the host's when `layout` is empty.
	pub options: Option<String>,
}

/// The host's X11 keymap, from `org.freedesktop.locale1`.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct HostKeymap {
	layout: String,
	variant: String,
	model: String,
	options: String,
}

impl KeyboardConfig {
	/// Whether the keymap follows the client's keyboard.
	pub(crate) fn follows_client(&self) -> bool {
		self.layout == CLIENT_LAYOUT
	}

	/// This keymap with the layout of the client's keyboard. The same layout keeps
	/// what the host has besides: a variant and further layouts to switch to.
	fn with_client_layout(&self, client: &KeyboardLayout) -> Self {
		let first = |names: &str| names.split(',').next().unwrap_or_default().to_string();
		let same_variant = client.variant.is_empty() || client.variant == first(&self.variant);
		if client.layout == first(&self.layout) && same_variant {
			return self.clone();
		}
		Self {
			layout: client.layout.clone(),
			variant: client.variant.clone(),
			..self.clone()
		}
	}

	pub(super) fn xkb(&self) -> XkbConfig<'_> {
		// An empty name keeps xkbcommon's default.
		XkbConfig {
			layout: &self.layout,
			variant: &self.variant,
			model: &self.model,
			options: self.options.clone().filter(|options| !options.is_empty()),
			..Default::default()
		}
	}

	/// The keymap for a stream.
	///
	/// A configured `layout` is used as it is. Without one, the host's X11
	/// keymap is read from systemd-localed (the service behind `localectl`),
	/// because a systemd service has no desktop environment to ask. Its
	/// variant, model and options fill in the fields the configuration leaves
	/// empty. When it cannot be read, or has no layout, the layout is `us`.
	pub(crate) fn resolve(&self) -> Self {
		if self.follows_client() {
			// The host's until the client tells its own.
			return Self {
				layout: String::new(),
				variant: String::new(),
				..self.clone()
			}
			.resolve();
		}
		if !self.layout.is_empty() {
			return self.clone();
		}
		// The compositor thread is synchronous; a stuck bus must not hold the
		// stream's start beyond the timeout.
		let (tx, rx) = std::sync::mpsc::channel();
		let spawned = std::thread::Builder::new()
			.name("localed-keymap".into())
			.spawn(move || {
				let _ = tx.send(host_keymap());
			});
		let host = match spawned
			.map_err(zbus::Error::from)
			.map(|_| rx.recv_timeout(LOCALED_TIMEOUT))
		{
			Ok(Ok(Ok(host))) => Some(host),
			Ok(Ok(Err(e))) | Err(e) => {
				tracing::warn!("Failed to read the host's keyboard layout from systemd-localed: {e}");
				None
			},
			Ok(Err(_)) => {
				tracing::warn!("Timed out reading the host's keyboard layout from systemd-localed.");
				None
			},
		};
		let resolved = self.with_host_keymap(host.as_ref());
		tracing::info!(
			layout = resolved.layout,
			variant = resolved.variant,
			model = resolved.model,
			options = resolved.options.as_deref().unwrap_or_default(),
			"Using the host's keyboard layout (no layout configured)."
		);
		resolved
	}

	/// This configuration with its empty fields filled in from `host`, or as
	/// it is when it configures a layout.
	fn with_host_keymap(&self, host: Option<&HostKeymap>) -> Self {
		if !self.layout.is_empty() {
			return self.clone();
		}
		let Some(host) = host.filter(|host| !host.layout.is_empty()) else {
			return Self {
				layout: FALLBACK_LAYOUT.to_string(),
				..self.clone()
			};
		};
		let or_host = |configured: &str, host: &str| if configured.is_empty() { host } else { configured }.to_string();
		Self {
			layout: host.layout.clone(),
			variant: or_host(&self.variant, &host.variant),
			model: or_host(&self.model, &host.model),
			options: self
				.options
				.clone()
				.or_else(|| (!host.options.is_empty()).then(|| host.options.clone())),
		}
	}
}

/// The keymap of the running session.
pub(super) struct SessionKeymap {
	follows_client: bool,
	/// Without a client's layout.
	own: KeyboardConfig,
	current: KeyboardConfig,
}

impl SessionKeymap {
	pub(super) fn new(config: &KeyboardConfig) -> Self {
		let own = config.resolve();
		Self {
			follows_client: config.follows_client(),
			current: own.clone(),
			own,
		}
	}

	pub(super) fn current(&self) -> &KeyboardConfig {
		&self.current
	}

	/// The keymap to change to for a client's layout, if that is another one.
	fn change(&self, client: Option<&KeyboardLayout>) -> Option<KeyboardConfig> {
		let wanted = client.map_or_else(|| self.own.clone(), |client| self.own.with_client_layout(client));
		(self.follows_client && wanted != self.current).then_some(wanted)
	}
}

impl MoonshineCompositor {
	/// Follow the client's keyboard, if configured. Each change reaches every
	/// application, and Wine rebuilds its keyboard tables on it, so the same
	/// keymap is never set again. Keys that are held stay held.
	pub(super) fn follow_client_keyboard(&mut self, client: Option<&KeyboardLayout>) {
		let Some(wanted) = self.keymap.change(client) else {
			return;
		};
		let Some(keyboard) = self.seat.get_keyboard() else {
			return;
		};
		match keyboard.set_xkb_config(self, wanted.xkb()) {
			Ok(()) => {
				tracing::info!(
					layout = wanted.layout,
					variant = wanted.variant,
					from_client = client.is_some(),
					"The session's keyboard layout changed."
				);
				self.keymap.current = wanted;
			},
			Err(error) => tracing::warn!(
				layout = wanted.layout,
				variant = wanted.variant,
				"This host does not have the client's keyboard layout: {error}"
			),
		}
	}
}

/// Read the host's X11 keymap from systemd-localed.
fn host_keymap() -> zbus::Result<HostKeymap> {
	let connection = zbus::blocking::Connection::system()?;
	let proxy = zbus::blocking::Proxy::new(
		&connection,
		"org.freedesktop.locale1",
		"/org/freedesktop/locale1",
		"org.freedesktop.locale1",
	)?;
	Ok(HostKeymap {
		layout: proxy.get_property("X11Layout")?,
		variant: proxy.get_property("X11Variant")?,
		model: proxy.get_property("X11Model")?,
		options: proxy.get_property("X11Options")?,
	})
}

#[cfg(test)]
mod keyboard_tests {
	use super::{HostKeymap, KeyboardConfig, KeyboardLayout, SessionKeymap};

	fn host() -> HostKeymap {
		HostKeymap {
			layout: "de".to_string(),
			variant: "nodeadkeys".to_string(),
			model: "pc105".to_string(),
			options: "caps:escape".to_string(),
		}
	}

	#[test]
	fn the_keymap_follows_the_client_only_when_configured() {
		let own = KeyboardConfig::default().with_host_keymap(Some(&host()));
		let mut keymap = SessionKeymap {
			follows_client: true,
			current: own.clone(),
			own: own.clone(),
		};
		// The host has `de` with a variant and options already.
		assert_eq!(keymap.change(Some(&KeyboardLayout::new("de", ""))), None);
		let french = keymap.change(Some(&KeyboardLayout::new("fr", "oss"))).unwrap();
		assert_eq!((french.layout.as_str(), french.variant.as_str()), ("fr", "oss"));
		assert_eq!(
			(&french.model, &french.options),
			(&own.model, &own.options),
			"the host's options stay"
		);
		keymap.current = french;
		assert_eq!(keymap.change(Some(&KeyboardLayout::new("fr", "oss"))), None);
		assert_eq!(keymap.change(None), Some(own), "the client left");
		keymap.follows_client = false;
		assert_eq!(keymap.change(None), None);
	}

	#[test]
	fn a_configured_layout_ignores_the_host() {
		let config = KeyboardConfig {
			layout: "fr".to_string(),
			..KeyboardConfig::default()
		};
		assert_eq!(config.with_host_keymap(Some(&host())), config);
	}

	#[test]
	fn an_empty_layout_takes_the_host_keymap() {
		let resolved = KeyboardConfig::default().with_host_keymap(Some(&host()));
		assert_eq!(
			resolved,
			KeyboardConfig {
				layout: "de".to_string(),
				variant: "nodeadkeys".to_string(),
				model: "pc105".to_string(),
				options: Some("caps:escape".to_string()),
			}
		);
	}

	#[test]
	fn configured_fields_win_over_the_host() {
		let config = KeyboardConfig {
			variant: "neo".to_string(),
			options: Some(String::new()),
			..KeyboardConfig::default()
		};
		let resolved = config.with_host_keymap(Some(&host()));
		assert_eq!(resolved.layout, "de");
		assert_eq!(resolved.variant, "neo");
		assert_eq!(resolved.options, Some(String::new()));
	}

	#[test]
	fn no_host_layout_falls_back_to_us() {
		assert_eq!(KeyboardConfig::default().with_host_keymap(None).layout, "us");
		let empty = HostKeymap::default();
		assert_eq!(KeyboardConfig::default().with_host_keymap(Some(&empty)).layout, "us");
	}
}
