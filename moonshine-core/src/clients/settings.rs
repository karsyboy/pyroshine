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
/// The name of `console` before Pyroshine had consoles.
const FORMER_CONSOLE: &str = "steam_profile";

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
	if current.contains_key(FORMER_CONSOLE) {
		// Writing the settings drops the former name, so an older version wrote this one later.
		current.remove("console");
	}
	current
		.try_into()
		.map_err(|error: toml::de::Error| error.to_string())
		.and_then(|settings| validate(&settings).map(|()| settings))
		.unwrap_or_else(|error| {
			tracing::warn!(error, "Ignoring the unreadable stream settings of a client");
			ClientSettings {
				console_only: stored.get("console_only").and_then(toml::Value::as_bool) == Some(true),
				..Default::default()
			}
		})
}

/// Put what `settings` say into `stored`: the ones at their default are left out. Names this
/// version does not know stay for the version that does.
pub(crate) fn write(stored: &mut toml::Table, settings: &ClientSettings) -> Result<(), toml::ser::Error> {
	for name in ClientSettings::NAMES.into_iter().chain([FORMER_CONSOLE]) {
		stored.remove(name);
	}
	let defaults = toml::Table::try_from(ClientSettings::default())?;
	let settings = toml::Table::try_from(settings)?;
	stored.extend(
		settings
			.into_iter()
			.filter(|(name, value)| defaults.get(name) != Some(value)),
	);
	Ok(())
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
		let mut expected = ClientSettings::NAMES.to_vec();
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
	fn the_former_name_of_the_console_is_read_and_replaced() {
		let mut stored = toml::from_str("steam_profile = 'alex'\nfuture = 1").unwrap();
		let settings = read(Some(&stored));
		assert_eq!(settings.console.as_deref(), Some("alex"));
		write(&mut stored, &settings).unwrap();
		assert_eq!(stored, toml::from_str("console = 'alex'\nfuture = 1").unwrap());

		// An older version changed it after this one.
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
