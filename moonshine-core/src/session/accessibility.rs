//! Which text field has the focus, for X11 applications: native Wayland ones tell the compositor,
//! and X11 has no such message. GTK and Qt applications tell the accessibility bus (AT-SPI), as they
//! do for a screen reader. Each session's sandbox has its own D-Bus, so [`FocusWatch`] sees the
//! session's applications only. It runs only while a client wants text field notices.
//!
//! AT-SPI's services write "accessibility is on" to the user's settings when a listener comes, and
//! the sandbox shares these settings with the desktop. So the sandbox keeps the services' settings
//! in memory (`crate::sandbox`), and the watch does not start unless it sees that they do.
//!
//! Games, and Windows applications in Wine, do not use AT-SPI. From upstream Moonshine (de88c9a5).

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::watch;
use zbus::message::Type;
use zbus::zvariant::{ObjectPath, Structure, Value};
use zbus::{Connection, Message, MessageStream};

use crate::session::capture::text_field::{TextField, TextPurpose};

/// How long an application may take to describe a field.
const ANSWERS_WITHIN: Duration = Duration::from_secs(1);
const ASK_AGAIN: Duration = Duration::from_millis(30);

/// How long to wait before another try to reach the session's bus.
const TRY_AGAIN: Duration = Duration::from_secs(3);

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";

/// AT-SPI's numbers of states and roles (`atspi-constants.h`).
const STATE_EDITABLE: u32 = 7;
const STATE_MULTI_LINE: u32 = 17;
const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_SPIN_BUTTON: u32 = 52;
const ROLE_TERMINAL: u32 = 60;

/// Watches the focus of a session's applications until it drops.
pub(crate) struct FocusWatch {
	task: tokio::task::JoinHandle<()>,
	/// The field that has the focus.
	pub field: watch::Receiver<Option<TextField>>,
}

impl FocusWatch {
	/// Watches the applications of the sandbox whose file system is at `root` (`/proc/<pid>/root`).
	pub fn new(root: PathBuf) -> Self {
		let (field, changes) = watch::channel(None);
		let task = tokio::spawn(async move {
			loop {
				if let Err(e) = watch_focus(&root, &field).await {
					tracing::debug!("The session's accessibility bus: {e}");
				}
				set(&field, None);
				tokio::time::sleep(TRY_AGAIN).await;
			}
		});
		Self { task, field: changes }
	}
}

impl Drop for FocusWatch {
	fn drop(&mut self) {
		self.task.abort();
	}
}

fn set(field: &watch::Sender<Option<TextField>>, change: Option<TextField>) {
	field.send_if_modified(|now| std::mem::replace(now, change) != change);
}

type Failure = Box<dyn std::error::Error + Send + Sync>;

async fn watch_focus(root: &Path, field: &watch::Sender<Option<TextField>>) -> Result<(), Failure> {
	let runtime_dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").ok_or("no XDG_RUNTIME_DIR")?);
	let bus = in_sandbox(root, &runtime_dir.join("bus"));
	// Without a user manager in the sandbox, its applications are on the desktop's bus. The desktop's text
	// fields are nobody's business.
	let id = |path: &Path| std::fs::metadata(path).map(|file| (file.dev(), file.ino()));
	if id(&bus)? == id(&runtime_dir.join("bus")).unwrap_or_default() {
		return Err("the applications use the desktop's session bus".into());
	}

	let session = zbus::connection::Builder::address(format!("unix:path={}", bus.display()).as_str())?
		.build()
		.await?;
	let (service, path) = ("org.a11y.Bus", "/org/a11y/bus");
	started_with_own_settings(root, &session, service).await?;
	let answer = session
		.call_method(Some(service), path, Some(service), "GetAddress", &())
		.await?;
	let address: String = answer.body().deserialize()?;
	let connection = zbus::connection::Builder::address(address_in_sandbox(root, &address).as_str())?
		.build()
		.await?;

	let mut messages = MessageStream::from(&connection);
	for rule in [
		"type='signal',interface='org.a11y.atspi.Event.Object',member='StateChanged'",
		"type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged'",
	] {
		let bus = "org.freedesktop.DBus";
		connection
			.call_method(Some(bus), "/org/freedesktop/DBus", Some(bus), "AddMatch", &rule)
			.await?;
	}
	let registry = "org.a11y.atspi.Registry";
	started_with_own_settings(root, &connection, registry).await?;
	let event = "object:state-changed:focused";
	connection
		.call_method(
			Some(registry),
			"/org/a11y/atspi/registry",
			Some(registry),
			"RegisterEvent",
			&event,
		)
		.await?;
	tracing::debug!("Watching the text fields of the session's applications.");

	// The application and the path of the field that has the focus.
	let mut focused: Option<(String, String)> = None;
	while let Some(message) = messages.next().await {
		let message = message?;
		if message.message_type() != Type::Signal {
			continue;
		}
		let header = message.header();
		if header
			.member()
			.is_some_and(|member| member.as_str() == "NameOwnerChanged")
		{
			let (name, _, owner): (String, String, String) = message.body().deserialize()?;
			if owner.is_empty() && focused.as_ref().is_some_and(|(app, _)| *app == name) {
				focused = None;
				set(field, None);
			}
			continue;
		}
		let (Some(has_focus), Some(app), Some(path)) = (focus_event(&message), header.sender(), header.path()) else {
			continue;
		};
		let object = (app.to_string(), path.to_string());
		if has_focus {
			let described = tokio::time::timeout(ANSWERS_WITHIN, describe(&connection, app.as_str(), path));
			let change = described.await.unwrap_or_default();
			focused = Some(object);
			set(field, change);
		} else if focused.as_ref() == Some(&object) {
			focused = None;
			set(field, None);
		}
	}
	Err("it closed".into())
}

/// Start `service` on `bus`, and check that it keeps its settings in memory.
async fn started_with_own_settings(root: &Path, bus: &Connection, service: &str) -> Result<(), Failure> {
	let dbus = "org.freedesktop.DBus";
	let ask = |method: &'static str| bus.call_method(Some(dbus), "/org/freedesktop/DBus", Some(dbus), method, &service);
	bus.call_method(
		Some(dbus),
		"/org/freedesktop/DBus",
		Some(dbus),
		"StartServiceByName",
		&(service, 0u32),
	)
	.await?;
	let pid: u32 = ask("GetConnectionUnixProcessID").await?.body().deserialize()?;
	let environment = std::fs::read(in_sandbox(root, Path::new(&format!("/proc/{pid}/environ"))))?;
	let own = environment
		.split(|byte| *byte == 0)
		.any(|variable| variable == b"GSETTINGS_BACKEND=memory");
	if !own {
		return Err(format!("{service} would change the desktop's settings").into());
	}
	Ok(())
}

/// Whether a signal says that an object got (`true`) or lost the focus.
fn focus_event(message: &Message) -> Option<bool> {
	let body = message.body();
	let body: Structure<'_> = body.deserialize().ok()?;
	match body.fields() {
		[Value::Str(state), Value::I32(on), ..] if state.as_str() == "focused" => Some(*on != 0),
		_ => None,
	}
}

/// The text field at `path` of `app`, or `None` when it is something else.
///
/// GTK 4 announces the focus of an application's first field a moment before the field answers, so
/// a failure is no answer yet. The caller limits the time.
async fn describe(connection: &Connection, app: &str, path: &ObjectPath<'_>) -> Option<TextField> {
	loop {
		match ask_for_field(connection, app, path).await {
			Ok(field) => return field,
			Err(error) => tracing::trace!(%error, "The focused object does not answer yet"),
		}
		tokio::time::sleep(ASK_AGAIN).await;
	}
}

async fn ask_for_field(connection: &Connection, app: &str, path: &ObjectPath<'_>) -> zbus::Result<Option<TextField>> {
	let ask = |method: &'static str| connection.call_method(Some(app), path, Some(ACCESSIBLE), method, &());
	let states: Vec<u32> = ask("GetState").await?.body().deserialize()?;
	let role: u32 = ask("GetRole").await?.body().deserialize()?;
	Ok(text_field(role, &states))
}

fn text_field(role: u32, states: &[u32]) -> Option<TextField> {
	let has = |state: u32| {
		states
			.get(state as usize / 32)
			.is_some_and(|bits| bits & (1 << (state % 32)) != 0)
	};
	if !has(STATE_EDITABLE) && role != ROLE_TERMINAL {
		return None;
	}
	Some(TextField {
		purpose: match role {
			ROLE_PASSWORD_TEXT => TextPurpose::Password,
			ROLE_SPIN_BUTTON => TextPurpose::Number,
			ROLE_TERMINAL => TextPurpose::Terminal,
			_ => TextPurpose::Normal,
		},
		multiline: has(STATE_MULTI_LINE),
		sensitive: role == ROLE_PASSWORD_TEXT,
		lowercase: false,
	})
}

/// A path of the sandbox, as Pyroshine sees it.
fn in_sandbox(root: &Path, path: &Path) -> PathBuf {
	root.join(path.strip_prefix("/").unwrap_or(path))
}

/// A D-Bus address of the sandbox, as Pyroshine reaches it.
fn address_in_sandbox(root: &Path, address: &str) -> String {
	match address.strip_prefix("unix:path=") {
		Some(path) => format!("unix:path={}", in_sandbox(root, Path::new(path)).display()),
		None => address.to_string(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn fields_from_roles_and_states() {
		let editable = [1 << STATE_EDITABLE, 0];
		// GTK's entry has the role "text", its button none of the states.
		let entry = text_field(61, &editable).unwrap();
		assert_eq!((entry.purpose, entry.multiline), (TextPurpose::Normal, false));
		let password = text_field(ROLE_PASSWORD_TEXT, &editable).unwrap();
		assert!(password.sensitive && password.purpose == TextPurpose::Password);
		let editor = text_field(61, &[1 << STATE_EDITABLE | 1 << STATE_MULTI_LINE, 0]).unwrap();
		assert!(editor.multiline);
		assert_eq!(text_field(43, &[1 << 12, 0]), None);
		assert_eq!(text_field(61, &[]), None);
	}

	#[test]
	fn the_sandbox_s_addresses() {
		let root = Path::new("/proc/7/root");
		assert_eq!(
			address_in_sandbox(root, "unix:path=/run/user/1000/at-spi/bus_0,guid=12ab"),
			"unix:path=/proc/7/root/run/user/1000/at-spi/bus_0,guid=12ab"
		);
		assert_eq!(address_in_sandbox(root, "unix:abstract=/x"), "unix:abstract=/x");
	}
}
