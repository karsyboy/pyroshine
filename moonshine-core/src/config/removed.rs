//! Settings that this version no longer has.
//!
//! A file that still names one loads as before: unknown keys are ignored, and a save from the web
//! interface leaves them in place. The log says so, because the setting has no effect any more.

use std::path::Path;

struct Removed {
	/// The tables and the key, separated by dots.
	setting: &'static str,
	/// The value earlier versions wrote into every new file. It asked for nothing, so it is no
	/// reason for a warning at each start.
	default: Option<&'static str>,
	/// The first version without it.
	since: &'static str,
	/// What applies now.
	now: &'static str,
}

// UPGRADE: from 0.26, remove in 0.29
const REMOVED: &[Removed] = &[
	Removed {
		setting: "compositor.virtual_connector_strategy",
		default: Some("\"single_application\""),
		since: "0.27.0",
		now: "compositor.steam_mode alone decides whether Steam chooses the focused window",
	},
	Removed {
		setting: "stream.video.log_frame_spikes",
		default: Some("false"),
		since: "0.27.0",
		now: "the summaries of stream.video.log_stats have the times of the frames",
	},
	Removed {
		setting: "management.web_root",
		default: None,
		since: "0.27.0",
		now: "the environment variable MOONSHINE_WEB_ROOT sets the directory of the web interface's files",
	},
];

/// A removed setting that a file names.
struct Found {
	removed: &'static Removed,
	/// It has another value than the one earlier versions wrote on their own.
	chosen: bool,
}

impl Found {
	fn message(&self) -> String {
		let Removed {
			setting, since, now, ..
		} = self.removed;
		format!("{setting} is no longer used (since Pyroshine {since}): {now}. You can delete it from the file")
	}
}

fn find(text: &str) -> Vec<Found> {
	let Ok(file) = text.parse::<toml::Table>() else {
		return Vec::new();
	};
	let value = |setting: &str| {
		let (first, rest) = setting.split_once('.')?;
		rest.split('.').try_fold(file.get(first)?, |table, key| table.get(key))
	};
	REMOVED
		.iter()
		.filter_map(|removed| {
			let written = value(removed.setting)?.to_string();
			Some(Found {
				removed,
				chosen: removed.default != Some(written.as_str()),
			})
		})
		.collect()
}

/// Log which settings in the configuration file `path`, with the content `text`, have no effect.
pub(super) fn report(path: &Path, text: &str) {
	for found in find(text) {
		if found.chosen {
			tracing::warn!(file = %path.display(), "{}", found.message());
		} else {
			tracing::info!(file = %path.display(), "{}", found.message());
		}
	}
}

#[cfg(test)]
pub(crate) mod tests {
	use std::sync::{Arc, Mutex};

	use super::*;
	use crate::config::Config;

	/// Keeps the level and the text of each event.
	#[derive(Clone, Default)]
	struct Log(Arc<Mutex<Vec<(tracing::Level, String)>>>);

	impl tracing::Subscriber for Log {
		fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
			true
		}
		fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
			tracing::span::Id::from_u64(1)
		}
		fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
		fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
		fn event(&self, event: &tracing::Event<'_>) {
			let mut text = String::new();
			event.record(&mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
				if field.name() == "message" {
					text = format!("{value:?}");
				}
			});
			self.0.lock().unwrap().push((*event.metadata().level(), text));
		}
		fn enter(&self, _: &tracing::span::Id) {}
		fn exit(&self, _: &tracing::span::Id) {}
	}

	/// Start with a file of this content. Returns what the log says.
	fn load(text: &str) -> Vec<(tracing::Level, String)> {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("config.toml");
		std::fs::write(&path, text).unwrap();
		let log = Log::default();
		let config = tracing::subscriber::with_default(log.clone(), || Config::load_or_create(&path)).unwrap();
		assert_eq!(config.name, "Den");
		let events = log.0.lock().unwrap();
		events.clone()
	}

	/// A file for each removed setting: its name, a value that somebody chose, and the text.
	pub(crate) fn files() -> Vec<(&'static str, String)> {
		let chosen = [
			("compositor.virtual_connector_strategy", "\"per_window\""),
			("stream.video.log_frame_spikes", "true"),
			("management.web_root", "\"/srv/web\""),
		];
		assert_eq!(
			chosen.map(|(setting, _)| setting).as_slice(),
			REMOVED.iter().map(|removed| removed.setting).collect::<Vec<_>>(),
			"every removed setting has a file here"
		);
		chosen.map(|(setting, value)| (setting, file(setting, value))).into()
	}

	fn file(setting: &str, value: &str) -> String {
		let (table, key) = setting.rsplit_once('.').unwrap();
		format!("name = \"Den\"\n\n[{table}]\n{key} = {value} # mine\n")
	}

	#[test]
	fn a_file_with_a_removed_setting_loads_with_one_warning() {
		for (setting, text) in files() {
			let events = load(&text);
			let [(level, message)] = events.as_slice() else {
				panic!("one event for {setting}: {events:?}");
			};
			assert_eq!(*level, tracing::Level::WARN, "{setting}");
			assert!(
				message.starts_with(&format!("{setting} is no longer used")),
				"{message}"
			);
		}
	}

	#[test]
	fn the_value_that_every_older_file_has_is_no_warning() {
		for removed in REMOVED {
			if let Some(default) = removed.default {
				let events = load(&file(removed.setting, default));
				assert_eq!(events.len(), 1, "{events:?}");
				assert_eq!(events[0].0, tracing::Level::INFO, "{}", removed.setting);
			}
		}
	}

	#[test]
	fn a_new_file_has_no_removed_setting() {
		let created = crate::config::created_text(&Config::default()).unwrap();
		assert!(find(&created).is_empty());
	}
}
