//! System tray icon over the StatusNotifierItem D-Bus protocol (KDE Plasma
//! natively; GNOME with the AppIndicator extension; most other panels).
//!
//! The icon and menu show the server's authoritative session state (no state
//! machine of their own). Clicks open web interface pages in the browser;
//! only End Session acts directly, through the server's management
//! interface, so it works without a browser.

use std::collections::HashMap;
use std::sync::Arc;

use ksni::menu::{MenuItem, StandardItem};
use ksni::{Category, Icon, Status, ToolTip, Tray, TrayMethods};
use moonshine_management::dto::{PairingSnapshot, SessionDetails, SessionPhase, SessionSnapshot};
use tokio::runtime::Handle;
use tokio::sync::Notify;

use super::icons::{self, Badge, MenuIcon, Style};
use super::notifications::Notifier;
use super::service::Service;

/// What the tray shows.
#[derive(Clone, Debug)]
struct View {
	connected: bool,
	connecting: bool,
	phase: SessionPhase,
	session: Option<SessionDetails>,
	/// Pending pairing requests, newest last (token).
	requests: Vec<String>,
}

impl Default for View {
	fn default() -> Self {
		Self {
			connected: false,
			connecting: true,
			phase: SessionPhase::Idle,
			session: None,
			requests: Vec::new(),
		}
	}
}

impl View {
	fn badge(&self) -> Badge {
		if !self.connected {
			return if self.connecting {
				Badge::Busy
			} else {
				Badge::Unavailable
			};
		}
		match self.phase {
			SessionPhase::Idle => Badge::None,
			SessionPhase::Starting | SessionPhase::Reconnecting => Badge::Busy,
			SessionPhase::Streaming => Badge::Streaming,
			SessionPhase::ClientDisconnected => Badge::Retained,
			SessionPhase::Stopping => Badge::Stopping,
			SessionPhase::Error => Badge::Error,
		}
	}

	fn status_line(&self) -> String {
		if !self.connected {
			return if self.connecting {
				"Connecting to Pyroshine…".into()
			} else {
				"Pyroshine is not reachable".into()
			};
		}
		match self.phase {
			SessionPhase::Idle => "Ready for connections",
			SessionPhase::Starting => "Starting session…",
			SessionPhase::Streaming => "Streaming",
			SessionPhase::ClientDisconnected => "Session running · client disconnected",
			SessionPhase::Reconnecting => "Client reconnecting…",
			SessionPhase::Stopping => "Ending session…",
			SessionPhase::Error => "Session error · service restarting",
		}
		.into()
	}

	/// Application, mode and client of the live session.
	fn session_lines(&self) -> Vec<String> {
		let Some(session) = &self.session else {
			return Vec::new();
		};
		let title = &session.application.title;
		let mut lines = vec![match &session.foreground_application {
			_ if session.choosing_console => format!("Choosing a console for {title}"),
			Some(application) => application.title.clone(),
			None => title.clone(),
		}];
		match &session.video {
			Some(video) => lines.push(format!(
				"{}×{} @ {} Hz · {}{}",
				video.width,
				video.height,
				video.fps,
				video.codec_label,
				if video.dynamic_range == "SDR" { "" } else { " · HDR" }
			)),
			None => lines.push(format!(
				"{}×{} @ {} Hz",
				session.requested.width, session.requested.height, session.requested.refresh_rate
			)),
		}
		lines.push(format!("Client {}", session.client_address));
		lines
	}
}

pub struct PyroTray {
	runtime: Handle,
	service: Arc<Service>,
	notifier: Notifier,
	hide: Arc<Notify>,
	view: View,
	icons: HashMap<Badge, Vec<Icon>>,
	menu_icons: HashMap<(MenuIcon, Style), Vec<u8>>,
	/// The desktop's light or dark style, for the menu icons.
	style: Style,
}

/// The XDG activation token the tray host sent for the click being handled,
/// so the browser window may take focus. Only valid inside a tray callback.
/// Plasma can deliver it just after the click itself, so one short retry
/// catches it in most cases (as ksni's own example does); without it the
/// browser still opens, only without focus.
fn click_activation_token() -> Option<String> {
	let token = ksni::current_xdg_activation_token().or_else(|| {
		std::thread::sleep(std::time::Duration::from_millis(1));
		ksni::current_xdg_activation_token()
	})?;
	super::browser::activation_token(&token)
}

impl PyroTray {
	fn icon(&self, icon: MenuIcon) -> Vec<u8> {
		self.menu_icons[&(icon, self.style)].clone()
	}

	fn open(&mut self, page: &str) {
		let service = self.service.clone();
		let notifier = self.notifier.clone();
		let token = click_activation_token();
		let page = page.to_string();
		self.runtime.spawn(async move {
			if let Err(error) = service.open(&page, token).await {
				tracing::warn!("Cannot open the browser: {error}");
				notifier.error("Could not open Pyroshine in the browser", &error).await;
			}
		});
	}
}

impl Tray for PyroTray {
	fn id(&self) -> String {
		// The earlier desktop app's id: panels keep the user's visibility
		// choice for the icon under it.
		"pyroshine-ui".into()
	}

	fn title(&self) -> String {
		"Pyroshine".into()
	}

	fn category(&self) -> Category {
		Category::ApplicationStatus
	}

	fn status(&self) -> Status {
		if self.view.connected && !self.view.requests.is_empty() {
			Status::NeedsAttention
		} else {
			Status::Active
		}
	}

	fn icon_pixmap(&self) -> Vec<Icon> {
		self.icons[&self.view.badge()].clone()
	}

	fn attention_icon_pixmap(&self) -> Vec<Icon> {
		self.icons[&Badge::Pairing].clone()
	}

	fn tool_tip(&self) -> ToolTip {
		let mut description = self.view.session_lines();
		if !self.view.requests.is_empty() {
			description.push(pairing_label(self.view.requests.len()));
		}
		ToolTip {
			title: format!("Pyroshine — {}", self.view.status_line()),
			description: description.join("\n"),
			..Default::default()
		}
	}

	/// Left click opens the dashboard (at a waiting pairing request first).
	fn activate(&mut self, _x: i32, _y: i32) {
		let page = match self.view.requests.last() {
			Some(request) => format!("clients?request={request}"),
			None => "dashboard".into(),
		};
		self.open(&page);
	}

	fn menu(&self) -> Vec<MenuItem<Self>> {
		let info = |label: String| -> MenuItem<Self> {
			StandardItem {
				label: label.replace('_', "__"),
				enabled: false,
				..Default::default()
			}
			.into()
		};
		let mut items = vec![info(self.view.status_line())];
		items.extend(self.view.session_lines().into_iter().map(info));
		items.push(MenuItem::Separator);
		items.push(
			StandardItem {
				label: "_Open Pyroshine".into(),
				icon_data: self.icon(MenuIcon::Dashboard),
				activate: Box::new(|tray: &mut Self| tray.open("dashboard")),
				..Default::default()
			}
			.into(),
		);
		let pairing = match self.view.requests.last() {
			Some(request) => {
				let page = format!("clients?request={request}");
				StandardItem {
					label: format!("{}…", pairing_label(self.view.requests.len())),
					icon_data: self.icon(MenuIcon::Pairing),
					activate: Box::new(move |tray: &mut Self| tray.open(&page)),
					..Default::default()
				}
			},
			None => StandardItem {
				label: "_Pair a Client…".into(),
				icon_data: self.icon(MenuIcon::Pair),
				activate: Box::new(|tray: &mut Self| tray.open("clients")),
				..Default::default()
			},
		};
		items.push(pairing.into());
		if self.view.connected && self.view.phase.can_end() {
			let closes = match &self.view.session {
				// Nothing runs yet.
				Some(session) if session.choosing_console => String::new(),
				Some(session) => format!(" (closes {})", session.application.title.replace('_', "__")),
				None => " (closes the application)".into(),
			};
			items.push(MenuItem::Separator);
			items.push(
				StandardItem {
					label: format!("_End Session{closes}"),
					icon_data: self.icon(MenuIcon::EndSession),
					activate: Box::new(|tray: &mut Self| {
						let service = tray.service.clone();
						let notifier = tray.notifier.clone();
						tray.runtime.spawn(async move {
							let result = match service.proxy().await {
								Ok(proxy) => proxy.end_session().await.map_err(Into::into),
								Err(error) => Err(error),
							};
							if let Err(error) = result {
								notifier.error("Could not end the session", &error.message).await;
							}
						});
					}),
					..Default::default()
				}
				.into(),
			);
		}
		items.push(MenuItem::Separator);
		items.push(
			StandardItem {
				label: "Session _History".into(),
				icon_data: self.icon(MenuIcon::History),
				activate: Box::new(|tray: &mut Self| tray.open("history")),
				..Default::default()
			}
			.into(),
		);
		items.push(
			StandardItem {
				label: "_Updates".into(),
				icon_data: self.icon(MenuIcon::Updates),
				activate: Box::new(|tray: &mut Self| tray.open("updates")),
				..Default::default()
			}
			.into(),
		);
		items.push(MenuItem::Separator);
		items.push(
			StandardItem {
				// Only the tray exits, until the next desktop login or server
				// start: the server, its web interface and any stream keep
				// running.
				label: "_Hide Tray Icon".into(),
				icon_data: self.icon(MenuIcon::Hide),
				activate: Box::new(|tray: &mut Self| tray.hide.notify_one()),
				..Default::default()
			}
			.into(),
		);
		items
	}
}

fn pairing_label(count: usize) -> String {
	match count {
		1 => "Pairing request waiting".into(),
		count => format!("{count} pairing requests waiting"),
	}
}

/// Cheap, cloneable access to the running tray (absent without a tray host
/// connection).
#[derive(Clone)]
pub struct TrayHandle(Option<ksni::Handle<PyroTray>>);

impl TrayHandle {
	/// Stop the SNI worker explicitly before its final sender is dropped.
	pub async fn shutdown(&self) {
		if let Some(handle) = &self.0 {
			let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
				handle.shutdown().await;
			})
			.await;
		}
	}

	async fn change(&self, change: impl FnOnce(&mut View) + Send) {
		if let Some(handle) = &self.0 {
			handle.update(|tray| change(&mut tray.view)).await;
		}
	}

	pub async fn connected(&self, session: &SessionSnapshot, pairing: &PairingSnapshot) {
		let (session, requests) = (session.clone(), requests(pairing));
		self.change(move |view| {
			view.connected = true;
			view.connecting = false;
			view.phase = session.phase;
			view.session = session.session;
			view.requests = requests;
		})
		.await;
	}

	pub async fn session(&self, snapshot: &SessionSnapshot) {
		let snapshot = snapshot.clone();
		self.change(move |view| {
			view.phase = snapshot.phase;
			view.session = snapshot.session;
		})
		.await;
	}

	pub async fn pairing(&self, snapshot: &PairingSnapshot) {
		let requests = requests(snapshot);
		self.change(move |view| view.requests = requests).await;
	}

	pub async fn disconnected(&self) {
		self.change(|view| {
			*view = View {
				connecting: false,
				..Default::default()
			};
		})
		.await;
	}

	pub async fn style(&self, style: Style) {
		if let Some(handle) = &self.0 {
			handle.update(|tray| tray.style = style).await;
		}
	}
}

/// Request tokens waiting for the operator, newest last.
fn requests(snapshot: &PairingSnapshot) -> Vec<String> {
	snapshot
		.requests
		.iter()
		.filter(|request| !request.approved)
		.map(|request| request.request.clone())
		.collect()
}

pub async fn spawn(service: Arc<Service>, notifier: Notifier, hide: Arc<Notify>) -> TrayHandle {
	let icons = [
		Badge::None,
		Badge::Streaming,
		Badge::Retained,
		Badge::Busy,
		Badge::Stopping,
		Badge::Error,
		Badge::Pairing,
		Badge::Unavailable,
	]
	.into_iter()
	.map(|badge| (badge, icons::pixmaps(badge)))
	.collect();
	let tray = PyroTray {
		runtime: Handle::current(),
		service,
		notifier,
		hide,
		view: View::default(),
		icons,
		menu_icons: icons::menu_icons(),
		style: Style::default(),
	};
	// The panel may start after the tray, so a missing
	// StatusNotifierWatcher is not fatal: the icon appears once one does.
	match tray.assume_sni_available(true).spawn().await {
		Ok(handle) => TrayHandle(Some(handle)),
		Err(error) => {
			tracing::debug!("System tray unavailable: {error}");
			TrayHandle(None)
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn initial_attachment_is_not_reported_as_offline() {
		let mut view = View::default();
		assert_eq!(view.badge(), Badge::Busy);
		assert_eq!(view.status_line(), "Connecting to Pyroshine…");
		view.connecting = false;
		assert_eq!(view.badge(), Badge::Unavailable);
		assert_eq!(view.status_line(), "Pyroshine is not reachable");
	}

	#[test]
	fn retained_session_lines_prefer_foreground_and_fall_back_to_launch_entry() {
		let snapshot: SessionSnapshot =
			serde_json::from_str(include_str!("../../web/src/api/session.fixture.json")).unwrap();
		let mut view = View {
			connected: true,
			phase: snapshot.phase,
			session: snapshot.session,
			..Default::default()
		};
		assert_eq!(view.session_lines()[0], "Grim Dawn");
		assert_eq!(view.badge(), Badge::Retained);
		let session = view.session.as_mut().unwrap();
		assert_eq!(session.application.title, "Steam");
		assert_eq!(session.application.id, 42);
		session.foreground_application = None;
		assert_eq!(view.session_lines()[0], "Steam");
		view.session.as_mut().unwrap().choosing_console = true;
		assert_eq!(view.session_lines()[0], "Choosing a console for Steam");
	}
}
