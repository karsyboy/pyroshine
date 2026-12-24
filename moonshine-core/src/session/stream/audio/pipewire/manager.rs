//! What WirePlumber, the graph's session manager, has set up.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use pipewire as pw;

/// How long an application's stream may be without a link before WirePlumber is
/// asked to look at it again, and how often.
const ORPHANED_AFTER: Duration = Duration::from_millis(250);
const RELINK_ATTEMPTS: u32 = 8;

/// The default devices, as JSON such as `{"name":"moonshine"}`.
#[derive(Debug, Default)]
struct Defaults {
	sink: Option<String>,
	source: Option<String>,
}

/// The objects that are followed, each with its listener.
#[derive(Default)]
struct Bound {
	metadata: Option<(pw::metadata::MetadataListener, pw::metadata::Metadata)>,
	client: Option<(pw::client::ClientListener, pw::client::Client)>,
}

/// The applications' streams, and what links them.
#[derive(Debug, Default)]
struct Streams {
	/// A stream's links, by the ids of the graph.
	nodes: HashMap<u32, Stream>,
	/// The nodes of each link.
	links: HashMap<u32, [u32; 2]>,
}

#[derive(Debug)]
struct Stream {
	links: usize,
	/// Without a link since then.
	since: Instant,
	attempts: u32,
}

impl Streams {
	fn appeared(&mut self, node: u32) {
		let links = self.links.values().filter(|ends| ends.contains(&node)).count();
		let stream = Stream {
			links,
			since: Instant::now(),
			attempts: 0,
		};
		self.nodes.insert(node, stream);
	}

	fn linked(&mut self, link: u32, ends: [u32; 2]) {
		self.links.insert(link, ends);
		for node in ends {
			if let Some(stream) = self.nodes.get_mut(&node) {
				stream.links += 1;
				stream.attempts = 0;
			}
		}
	}

	fn removed(&mut self, id: u32) {
		self.nodes.remove(&id);
		for node in self.links.remove(&id).into_iter().flatten() {
			if let Some(stream) = self.nodes.get_mut(&node) {
				stream.links -= 1;
				stream.since = Instant::now();
			}
		}
	}

	/// The streams to try again now, each with how often that happened before.
	fn orphans(&mut self) -> Vec<(u32, u32)> {
		let mut orphans = Vec::new();
		for (node, stream) in &mut self.nodes {
			if stream.links == 0 && stream.since.elapsed() > ORPHANED_AFTER && stream.attempts < RELINK_ATTEMPTS {
				orphans.push((*node, stream.attempts));
				stream.attempts += 1;
				stream.since = Instant::now();
			}
		}
		orphans
	}
}

pub(super) struct SessionManager {
	streams: Rc<RefCell<Streams>>,
	services: Rc<Cell<bool>>,
	defaults: Rc<RefCell<Defaults>>,
	/// The sink that was chosen to be the default one.
	chosen: Rc<Cell<Option<&'static str>>>,
	bound: Rc<RefCell<Bound>>,
	_listener: pw::registry::Listener,
	_registry: pw::registry::RegistryRc,
}

impl SessionManager {
	pub fn follow(core: &pw::core::CoreRc) -> Result<Self, pw::Error> {
		let registry = core.get_registry_rc()?;
		let streams: Rc<RefCell<Streams>> = Rc::default();
		let services: Rc<Cell<bool>> = Rc::default();
		let defaults: Rc<RefCell<Defaults>> = Rc::default();
		let chosen: Rc<Cell<Option<&'static str>>> = Rc::default();
		let bound: Rc<RefCell<Bound>> = Rc::default();
		let listener = registry
			.add_listener_local()
			.global({
				let registry = registry.downgrade();
				let (services, defaults) = (services.clone(), defaults.clone());
				let (chosen, bound, streams) = (chosen.clone(), bound.clone(), streams.clone());
				move |global| {
					let property = |key| global.props.and_then(|props| props.get(key));
					let Some(registry) = registry.upgrade() else { return };
					let is_stream = |class: &str| class.starts_with("Stream/") && class.ends_with("/Audio");
					if global.type_ == pw::types::ObjectType::Node && property("media.class").is_some_and(is_stream) {
						streams.borrow_mut().appeared(global.id);
					}
					let node = |key| property(key).and_then(|id| id.parse().ok());
					if global.type_ == pw::types::ObjectType::Link
						&& let (Some(output), Some(input)) = (node("link.output.node"), node("link.input.node"))
					{
						streams.borrow_mut().linked(global.id, [output, input]);
					}
					if global.type_ == pw::types::ObjectType::Client
						&& property("application.name") == Some("WirePlumber")
						&& let Ok(client) = registry.bind::<pw::client::Client, _>(global)
					{
						let services = services.clone();
						let listener = client
							.add_listener_local()
							.info(move |info| {
								services.set(
									info.props()
										.is_some_and(|props| props.get("session.services").is_some()),
								);
							})
							.register();
						bound.borrow_mut().client = Some((listener, client));
					}
					if global.type_ == pw::types::ObjectType::Metadata
						&& property("metadata.name") == Some("default")
						&& let Ok(metadata) = registry.bind::<pw::metadata::Metadata, _>(global)
					{
						let defaults = defaults.clone();
						let listener = metadata
							.add_listener_local()
							.property(move |_, key, _, value| {
								let value = value.map(str::to_owned);
								match key {
									Some("default.audio.sink") => defaults.borrow_mut().sink = value,
									Some("default.audio.source") => defaults.borrow_mut().source = value,
									_ => {},
								}
								0
							})
							.register();
						// A WirePlumber that was started again knows nothing of it.
						if let Some(name) = chosen.get() {
							choose(&metadata, name);
						}
						bound.borrow_mut().metadata = Some((listener, metadata));
					}
				}
			})
			.global_remove({
				let streams = streams.clone();
				move |id| streams.borrow_mut().removed(id)
			})
			.register();
		Ok(Self {
			streams,
			services,
			defaults,
			chosen,
			bound,
			_listener: listener,
			_registry: registry,
		})
	}

	/// It loaded all its parts. It can miss a device that appears before.
	pub fn is_ready(&self) -> bool {
		self.services.get()
	}

	/// Make this sink the default one, for what applications open from now on.
	pub fn set_default_sink(&self, name: &'static str) {
		self.chosen.set(Some(name));
		if let Some((_, metadata)) = &self.bound.borrow().metadata {
			choose(metadata, name);
		}
	}

	/// Ask WirePlumber again for the streams it left without a device. It does
	/// so when the default output changes while it links one, and an application
	/// that starts to play at that moment would stay silent.
	pub fn relink_orphans(&self) {
		let bound = self.bound.borrow();
		let Some((_, metadata)) = &bound.metadata else { return };
		for (node, attempts) in self.streams.borrow_mut().orphans() {
			tracing::debug!(node, "A stream has no device");
			// -1 is the default device. Only a change makes WirePlumber look.
			let target = attempts.is_multiple_of(2).then_some("-1");
			metadata.set_property(node, "target.object", target.map(|_| "Spa:Id"), target);
		}
	}

	/// Whether these nodes are the default devices, so that applications find them.
	pub fn defaults_are(&self, sink: &str, source: Option<&str>) -> bool {
		let defaults = self.defaults.borrow();
		let is = |value: &Option<String>, name: &str| {
			value
				.as_deref()
				.is_some_and(|value| value.contains(&format!("\"{name}\"")))
		};
		is(&defaults.sink, sink) && source.is_none_or(|source| is(&defaults.source, source))
	}
}

/// As `pactl set-default-sink` does.
fn choose(metadata: &pw::metadata::Metadata, sink: &str) {
	let value = format!("{{\"name\":\"{sink}\"}}");
	metadata.set_property(
		pw::core::PW_ID_CORE,
		"default.configured.audio.sink",
		Some("Spa:String:JSON"),
		Some(&value),
	);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_streams_without_a_link_are_tried_again() {
		let mut streams = Streams::default();
		streams.appeared(1);
		streams.appeared(2);
		streams.linked(10, [1, 50]);
		streams.linked(11, [1, 50]);
		assert!(streams.orphans().is_empty(), "WirePlumber gets its time");
		let age = |streams: &mut Streams| {
			for stream in streams.nodes.values_mut() {
				stream.since -= ORPHANED_AFTER * 2;
			}
		};
		for attempt in 0..RELINK_ATTEMPTS {
			age(&mut streams);
			assert_eq!(streams.orphans(), [(2, attempt)]);
		}
		age(&mut streams);
		assert!(streams.orphans().is_empty(), "some never get a device");
		streams.removed(10);
		age(&mut streams);
		assert!(streams.orphans().is_empty(), "one channel is still linked");
		streams.removed(11);
		assert!(streams.orphans().is_empty());
		age(&mut streams);
		assert_eq!(streams.orphans(), [(1, 0)]);
		streams.removed(1);
		assert!(!streams.nodes.contains_key(&1));
	}
}
