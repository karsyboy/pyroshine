//! The stream settings of one paired client, which come before the configuration's.
//!
//! They apply from the client's next launch or resume. What the client itself asks for in that
//! request, and what it switches during a stream, still comes first; the bitrate limit always
//! holds.

use moonshine_management::dto::{ClientFrameLimit, ClientSettings, HOST_CONSOLE};

use crate::consoles;
use crate::session::frame_limit;
use crate::session::stream::audio::ListeningChoice;

/// In kbit/s. Less is no picture, more no network.
const BITRATE_LIMITS: std::ops::RangeInclusive<u32> = 500..=4_000_000;
/// The most consoles that one client switches between.
const MAX_CONSOLE_CHOICES: usize = 32;
/// The name of `console` in the state file: the one from before Pyroshine had consoles, so that an
/// older version still runs Steam there.
const STORED_CONSOLE: &str = "steam_profile";
const CONSOLE: &str = "console";
const CHOICES: &str = "console_choices";
/// Written even if false when there is a copy of the consoles' settings. A version that knows
/// [`STORED_CONSOLE`] keeps it, so without it a missing console was not cleared but dropped.
const ONLY: &str = "console_only";

/// Check what the settings say by themselves. Whether their consoles exist is up to
/// [`crate::consoles`]: a backup may name ones that this PC gets later.
pub(crate) fn validate(settings: &ClientSettings) -> Result<(), String> {
	if settings
		.max_bitrate_kbps
		.is_some_and(|limit| !BITRATE_LIMITS.contains(&limit))
	{
		return Err(format!(
			"The highest bitrate must be {}–{} kbit/s",
			BITRATE_LIMITS.start(),
			BITRATE_LIMITS.end()
		));
	}
	if let Some(ClientFrameLimit::Fps(fps)) = settings.frame_limit {
		frame_limit::validate_fps("The frame limit", fps)?;
	}
	// Whoever shows this ends the sentence.
	let validate_id = |id: &String| consoles::validate_id(id).map_err(|error| error.trim_end_matches('.').to_owned());
	settings.console.iter().try_for_each(validate_id)?;
	let choices = &settings.console_choices;
	if choices.len() > MAX_CONSOLE_CHOICES {
		return Err(format!(
			"A client can switch between at most {MAX_CONSOLE_CHOICES} consoles"
		));
	}
	for (index, choice) in choices.iter().enumerate() {
		if choice != HOST_CONSOLE {
			validate_id(choice)?;
		}
		if choices[..index].contains(choice) {
			return Err(format!("The console {choice:?} is listed twice"));
		}
	}
	Ok(())
}

/// The settings in `stored`, a table of the state file. They are not trust: ones that cannot be
/// read leave the client with the configuration's instead of refusing it. Only `console_only`
/// stays, so that a client limited to a console does not get everything else by that.
pub(crate) fn read(stored: Option<&toml::Table>) -> ClientSettings {
	let Some(stored) = stored else {
		return ClientSettings::default();
	};
	let mut current = stored.clone();
	if current.contains_key(STORED_CONSOLE) {
		current.remove(CONSOLE);
	}
	current
		.try_into()
		.map_err(|error: toml::de::Error| error.to_string())
		.and_then(|settings| validate(&settings).map(|()| settings))
		.unwrap_or_else(|error| {
			tracing::warn!(error, "Ignoring the unreadable stream settings of a client");
			ClientSettings {
				console_only: stored.get(ONLY).and_then(toml::Value::as_bool) == Some(true),
				..Default::default()
			}
		})
}

/// Put what `settings` say into `stored`: the ones at their default are left out. Names this
/// version does not know stay for the version that does.
pub(crate) fn write(stored: &mut toml::Table, settings: &ClientSettings) -> Result<(), toml::ser::Error> {
	for name in ClientSettings::NAMES.into_iter().chain([STORED_CONSOLE]) {
		stored.remove(name);
	}
	let defaults = toml::Table::try_from(ClientSettings::default())?;
	let mut settings = toml::Table::try_from(settings)?;
	if let Some(console) = settings.remove(CONSOLE) {
		settings.insert(STORED_CONSOLE.into(), console);
	}
	stored.extend(
		settings
			.into_iter()
			.filter(|(name, value)| defaults.get(name) != Some(value)),
	);
	Ok(())
}

/// The settings about consoles in `stored`, a table of the state file.
pub(crate) fn about_consoles(stored: &toml::Table) -> toml::Table {
	let names = [STORED_CONSOLE, CONSOLE, CHOICES, ONLY];
	let settings = names.into_iter().filter_map(|name| stored.get_key_value(name));
	settings.map(|(name, value)| (name.clone(), value.clone())).collect()
}

/// Whether `stored` says anything about consoles that versions before them do not know.
pub(crate) fn is_new_to_older_versions(stored: &toml::Table) -> bool {
	stored.contains_key(CHOICES) || stored.get(ONLY).and_then(toml::Value::as_bool) == Some(true)
}

/// Write [`ONLY`] in full or, unless `in_full`, only if it is true.
pub(crate) fn mark(stored: &mut toml::Table, in_full: bool) {
	let limited = stored.get(ONLY).is_some_and(|only| only.as_bool() != Some(false));
	if limited {
		return;
	}
	stored.remove(ONLY);
	if in_full && !about_consoles(stored).is_empty() {
		stored.insert(ONLY.into(), false.into());
	}
}

/// Put back into `stored` what an older version dropped of `saved`, [`about_consoles`] from before.
/// Its own change of the console counts. Returns whether anything was missing.
pub(crate) fn recover(stored: &mut toml::Table, saved: toml::Table) -> bool {
	if stored.contains_key(ONLY) {
		return false;
	}
	let changed = stored.contains_key(STORED_CONSOLE) || stored.contains_key(CONSOLE);
	let is_console = |name: &str| name == STORED_CONSOLE || name == CONSOLE;
	let missing = saved.into_iter().filter(|(name, _)| !(changed && is_console(name)));
	let before = stored.len();
	stored.extend(missing);
	stored.len() > before
}

/// Whether the client uses the console `id` or may switch to it.
pub(crate) fn names_console(settings: &ClientSettings, id: &str) -> bool {
	settings.console.as_deref() == Some(id) || settings.console_choices.iter().any(|choice| choice == id)
}

/// As much of `bitrate`, in bit/s, as the client may get.
pub(crate) fn within_limit(settings: &ClientSettings, bitrate: usize) -> usize {
	settings
		.max_bitrate_kbps
		.map_or(bitrate, |limit| bitrate.min(limit as usize * 1000))
}

pub(crate) fn listening(settings: &ClientSettings) -> ListeningChoice {
	ListeningChoice {
		night_mode: settings.night_mode,
		headphone_surround: settings.headphone_surround,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn all() -> ClientSettings {
		ClientSettings {
			max_bitrate_kbps: Some(20_000),
			adaptive_bitrate: Some(true),
			frame_limit: Some(ClientFrameLimit::Fps(60)),
			night_mode: Some(true),
			headphone_surround: Some(false),
			console: Some("alex".into()),
			console_choices: vec!["alex".into(), HOST_CONSOLE.into()],
			console_only: true,
		}
	}

	#[test]
	fn every_setting_is_named_and_survives_the_state_file() {
		let mut stored = toml::Table::new();
		write(&mut stored, &all()).unwrap();
		let mut names: Vec<_> = stored.keys().map(String::as_str).collect();
		let mut expected = ClientSettings::NAMES.map(|name| if name == CONSOLE { STORED_CONSOLE } else { name });
		names.sort_unstable();
		expected.sort_unstable();
		assert_eq!(names, expected);
		let text = toml::to_string(&stored).unwrap();
		assert_eq!(read(Some(&toml::from_str(&text).unwrap())), all());

		stored.insert("future".into(), true.into());
		write(&mut stored, &ClientSettings::default()).unwrap();
		assert_eq!(stored.keys().collect::<Vec<_>>(), ["future"]);
	}

	#[test]
	fn the_bitrate_limit_only_lowers() {
		assert_eq!(within_limit(&all(), 50_000_000), 20_000_000);
		assert_eq!(within_limit(&all(), 8_000_000), 8_000_000);
		assert_eq!(within_limit(&ClientSettings::default(), 50_000_000), 50_000_000);
	}

	#[test]
	fn unreadable_settings_are_the_configurations() {
		for text in [
			"max_bitrate_kbps = 0",
			"max_bitrate_kbps = 'fast'",
			"frame_limit = 'sometimes'",
			"frame_limit = { fps = 1 }",
			"steam_profile = '../alex'",
			"steam_profile = ''",
			"console = '@host'",
			"console_choices = ['../alex']",
			"console_choices = ['alex', 'alex']",
		] {
			let stored = toml::from_str(text).unwrap();
			assert_eq!(read(Some(&stored)), ClientSettings::default(), "{text}");
		}
		let choices: Vec<_> = (0..=MAX_CONSOLE_CHOICES).map(|index| format!("c{index}")).collect();
		let many = ClientSettings {
			console_choices: choices,
			..Default::default()
		};
		assert!(validate(&many).is_err());
		let stored = toml::from_str("frame_limit = 'stream'\nfuture = 1").unwrap();
		assert_eq!(read(Some(&stored)).frame_limit, Some(ClientFrameLimit::Stream));
	}

	#[test]
	fn the_console_is_stored_by_the_name_that_older_versions_read() {
		for name in ["steam_profile", "console"] {
			let mut stored = toml::from_str(&format!("{name} = 'alex'\nfuture = 1")).unwrap();
			let settings = read(Some(&stored));
			assert_eq!(settings.console.as_deref(), Some("alex"));
			write(&mut stored, &settings).unwrap();
			assert_eq!(stored, toml::from_str("steam_profile = 'alex'\nfuture = 1").unwrap());
		}
		let both = toml::from_str("console = 'alex'\nsteam_profile = 'sam'").unwrap();
		assert_eq!(read(Some(&both)).console.as_deref(), Some("sam"));
	}

	#[test]
	fn an_unreadable_setting_does_not_free_a_limited_client() {
		let stored = toml::from_str("console = 'alex'\nconsole_only = true\nmax_bitrate_kbps = 'fast'").unwrap();
		let expected = ClientSettings {
			console_only: true,
			..Default::default()
		};
		assert_eq!(read(Some(&stored)), expected);
	}
}
