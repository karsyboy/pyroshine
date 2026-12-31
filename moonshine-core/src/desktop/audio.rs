//! Lifecycle-only audio routing through the PulseAudio-compatible control API.
//! Samples still flow directly from PipeWire to the existing audio encoder.
use super::Result;
use pulseaudio::protocol as pulse;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::time::{Duration, Instant};

mod connection;
mod info;
mod server;
#[cfg(test)]
mod tests;

use self::connection::{Connection, reach};
use self::info::{List, Playback, Sink};
use self::server::{Server, servers};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Route {
	index: u32,
	destination: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct AudioSnapshot {
	pub sink: String,
	default_sink: String,
	routes: BTreeMap<String, Route>,
}
pub(super) struct Audio {
	servers: Vec<Server>,
	connection: Connection,
}

/// The module that makes the streaming sink.
const NULL_SINK: &CStr = c"module-null-sink";

fn c_string(text: &str) -> Result<CString> {
	CString::new(text).map_err(|error| error.to_string())
}

impl Audio {
	pub fn connect() -> Result<Self> {
		Self::connect_to(servers())
	}
	/// Use the first of `servers` that can be reached.
	fn connect_to(servers: Vec<Server>) -> Result<Self> {
		let unreachable =
			|reason: &str| format!("Cannot reach the user's PulseAudio-compatible server (pipewire-pulse): {reason}");
		let mut failure = unreachable("PULSE_SERVER names none on this PC");
		for server in &servers {
			let Server::Socket(path) = server else {
				return Err(
					"PULSE_SERVER names a sound server on the network. Desktop Mode can only use one on this PC, through its socket"
						.into(),
				);
			};
			match reach(path) {
				Ok(socket) => {
					let connection = Connection::open(
						socket,
						crate::runtime::desktop_sound_cookie(),
						pulse::SubscriptionMask::SINK_INPUT
							| pulse::SubscriptionMask::SINK
							| pulse::SubscriptionMask::SERVER,
					)
					.map_err(|error| unreachable(&error))?;
					return Ok(Self { servers, connection });
				},
				Err(error) => failure = unreachable(&error.to_string()),
			}
		}
		Err(failure)
	}
	/// Connect to a sound server that was restarted, once it runs again.
	fn reconnect(&mut self) -> Result<()> {
		let deadline = Instant::now() + Duration::from_secs(3);
		loop {
			match Self::connect_to(self.servers.clone()) {
				Ok(connected) => {
					*self = connected;
					return Ok(());
				},
				Err(error) if Instant::now() >= deadline => return Err(error),
				Err(_) => std::thread::sleep(Duration::from_millis(50)),
			}
		}
	}
	fn sinks(&mut self) -> Result<Vec<Sink>> {
		let List(sinks) = self.connection.ask(&pulse::Command::GetSinkInfoList)?;
		Ok(sinks)
	}
	fn playback(&mut self) -> Result<Vec<Playback>> {
		let List(playback) = self.connection.ask(&pulse::Command::GetSinkInputInfoList)?;
		Ok(playback)
	}
	fn default_sink(&mut self) -> Result<String> {
		let server: pulse::ServerInfo = self.connection.ask(&pulse::Command::GetServerInfo)?;
		server
			.default_sink_name
			.map(|name| name.to_string_lossy().into_owned())
			.ok_or_else(|| "Audio server has no default output".into())
	}
	fn set_default(&mut self, name: &str) -> Result<()> {
		if !self
			.connection
			.order(&pulse::Command::SetDefaultSink(c_string(name)?))?
		{
			return Err("Cannot set the desktop audio output".into());
		}
		Ok(())
	}
	fn move_stream(&mut self, index: u32, name: &str) -> Result<()> {
		let moved = self
			.connection
			.order(&pulse::Command::MoveSinkInput(pulse::MoveStreamParams {
				index: Some(index),
				device_index: None,
				device_name: Some(c_string(name)?),
			}))?;
		// Playback may have ended between enumeration and move; verify below.
		if !moved && self.playback()?.iter().any(|p| p.index == index) {
			return Err("Cannot move desktop playback".into());
		}
		Ok(())
	}
	/// Whether all playback comes to be on a sink that `wanted` accepts. PipeWire answers a move
	/// before it has made it, so this waits for it.
	fn playback_settles(&mut self, wanted: impl Fn(u32) -> bool) -> Result<bool> {
		let deadline = Instant::now() + Duration::from_secs(2);
		loop {
			if self.playback()?.iter().all(|p| wanted(p.sink)) {
				return Ok(true);
			}
			if Instant::now() >= deadline {
				return Ok(false);
			}
			std::thread::sleep(Duration::from_millis(5));
		}
	}
	pub fn snapshot(&mut self, lease: &str) -> Result<AudioSnapshot> {
		let sinks = self.sinks()?;
		let mut routes = BTreeMap::new();
		for playback in self.playback()? {
			if let Some(sink) = sinks.iter().find(|s| s.index == playback.sink) {
				routes.insert(
					playback.key,
					Route {
						index: playback.index,
						destination: sink.name.clone(),
					},
				);
			}
		}
		Ok(AudioSnapshot {
			sink: format!("moonshine.desktop.{lease}"),
			default_sink: self.default_sink()?,
			routes,
		})
	}
	pub fn create(&mut self, snapshot: &AudioSnapshot) -> Result<()> {
		if self.sinks()?.iter().any(|s| s.name == snapshot.sink) {
			return Err("Streaming audio sink already exists".into());
		}
		let arguments = format!(
			"sink_name={} rate=48000 channels=8 channel_map=front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right sink_properties=device.description=Pyroshine-Desktop",
			snapshot.sink
		);
		let loaded = self
			.connection
			.order(&pulse::Command::LoadModule(pulse::LoadModuleParams {
				name: NULL_SINK.into(),
				arguments: Some(c_string(&arguments)?),
			}))?;
		if !loaded || !self.sinks()?.iter().any(|s| s.name == snapshot.sink) {
			return Err("Audio server cannot create a streaming sink".into());
		}
		Ok(())
	}
	/// Called before every routing mutation so new playback destinations can be
	/// journalled before they are changed. Existing records remain immutable.
	pub fn update_snapshot(&mut self, snapshot: &mut AudioSnapshot) -> Result<bool> {
		self.connection.pump()?;
		let sinks = self.sinks()?;
		let playback = self.playback()?;
		let count = snapshot.routes.len();
		snapshot.routes.retain(|key, _| playback.iter().any(|p| p.key == *key));
		let mut changed = count != snapshot.routes.len();
		for playback in playback {
			if !snapshot.routes.contains_key(&playback.key) {
				let destination = sinks
					.iter()
					.find(|s| s.index == playback.sink && s.name != snapshot.sink)
					.map(|s| s.name.clone())
					.unwrap_or_else(|| snapshot.default_sink.clone());
				snapshot.routes.insert(
					playback.key,
					Route {
						index: playback.index,
						destination,
					},
				);
				changed = true;
			}
		}
		Ok(changed)
	}
	pub fn route(&mut self, snapshot: &AudioSnapshot) -> Result<()> {
		let sink = self
			.sinks()?
			.into_iter()
			.find(|s| s.name == snapshot.sink)
			.ok_or("Streaming audio sink disappeared")?;
		if self.default_sink()? != snapshot.sink {
			self.set_default(&snapshot.sink)?;
		}
		for playback in self.playback()? {
			if playback.sink != sink.index {
				self.move_stream(playback.index, &sink.name)?;
			}
		}
		if !self.playback_settles(|on| on == sink.index)? {
			return Err("Desktop playback is still routed locally".into());
		}
		self.connection.changed = false;
		Ok(())
	}
	pub fn take_changed(&mut self) -> Result<bool> {
		self.connection.pump()?;
		Ok(std::mem::take(&mut self.connection.changed))
	}
	pub fn changed(&mut self) -> Result<bool> {
		self.connection.pump()?;
		Ok(self.connection.changed)
	}
	/// PipeWire's Pulse emulation may not expose owner_module on a sink.
	/// Match the exact UUID-bearing argument we used at creation instead of
	/// guessing from the module index or unloading other null sinks.
	fn owned_sink_module(&mut self, sink: &str) -> Result<u32> {
		let argument = format!("sink_name={sink}");
		let modules: pulse::ModuleInfoList = self.connection.ask(&pulse::Command::GetModuleInfoList)?;
		let owned: Vec<u32> = modules
			.iter()
			.filter(|module| {
				module.name.as_c_str() == NULL_SINK
					&& module.argument.as_ref().is_some_and(|arguments| {
						arguments
							.to_string_lossy()
							.split_ascii_whitespace()
							.any(|arg| arg == argument)
					})
			})
			.map(|module| module.index)
			.collect();
		match owned.as_slice() {
			[module] => Ok(*module),
			_ => Err("Cannot uniquely identify the owned streaming sink's module".into()),
		}
	}

	pub fn restore(&mut self, snapshot: &AudioSnapshot) -> Result<()> {
		// The sound server can have been restarted during the stream.
		if self.connection.pump().is_err() {
			self.reconnect()?;
		}
		let sinks = self.sinks()?;
		let owned = sinks.iter().find(|s| s.name == snapshot.sink);
		let fallback = sinks
			.iter()
			.find(|s| s.name == snapshot.default_sink)
			.or_else(|| sinks.iter().find(|s| s.name != snapshot.sink))
			.ok_or("No desktop audio output is available for recovery")?;
		if self.default_sink()? == snapshot.sink {
			self.set_default(&fallback.name)?;
		}
		if let Some(owned) = owned {
			for playback in self.playback()?.into_iter().filter(|p| p.sink == owned.index) {
				let destination = snapshot
					.routes
					.get(&playback.key)
					.and_then(|r| sinks.iter().find(|s| s.name == r.destination))
					.unwrap_or(fallback);
				self.move_stream(playback.index, &destination.name)?;
			}
			if !self.playback_settles(|on| on != owned.index)? {
				return Err("Playback restoration is incomplete".into());
			}
			let module = match owned.module {
				Some(module) => module,
				None => self.owned_sink_module(&snapshot.sink)?,
			};
			if !self.connection.order(&pulse::Command::UnloadModule(module))? {
				return Err("Cannot remove the owned streaming sink".into());
			}
			let deadline = Instant::now() + Duration::from_secs(2);
			while self.sinks()?.iter().any(|sink| sink.name == snapshot.sink) {
				if Instant::now() >= deadline {
					return Err("The owned streaming sink remains after unloading its module".into());
				}
				std::thread::sleep(Duration::from_millis(20));
			}
		}
		Ok(())
	}
}
