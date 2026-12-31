//! The stream settings of one paired client, which come before the configuration's.
//!
//! They apply from the client's next launch or resume. What the client itself asks for in that
//! request, and what it switches during a stream, still comes first; the bitrate limit always
//! holds.

use moonshine_management::dto::{ClientFrameLimit, ClientSettings, HOST_PROFILE, NO_PROFILE};

use crate::profiles;
use crate::session::frame_limit;
use crate::session::stream::audio::ListeningChoice;

/// In kbit/s. Less is no picture, more no network.
const BITRATE_LIMITS: std::ops::RangeInclusive<u32> = 500..=4_000_000;
/// The most profiles that one client is assigned to.
const MAX_PROFILE_CHOICES: usize = 32;
/// The name of `profile` in the state file: the one from before Pyroshine had profiles, so that an
/// older version still runs Steam there.
const STORED_PROFILE: &str = "steam_profile";
const PROFILE: &str = "profile";
const CHOICES: &str = "profile_choices";
const DESKTOP_MODE: &str = "desktop_mode";
/// True for a client that has no profile at all, not even the Main profile; the versions before the
/// profiles that a client is assigned to were one list limited a client to its profiles with it.
/// Written even if false when there is a copy of the profiles' settings. A version that knows
/// [`STORED_PROFILE`] keeps it, so without it a missing profile was not cleared but dropped.
const ONLY: &str = "profile_only";

/// Check what the settings say by themselves. Whether their profiles exist is up to
/// [`crate::profiles`]: a backup may name ones that this PC gets later.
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
	let validate_id = |id: &String| profiles::validate_id(id).map_err(|error| error.trim_end_matches('.').to_owned());
	settings.profile.iter().try_for_each(validate_id)?;
	let choices = &settings.profile_choices;
	if choices.len() > MAX_PROFILE_CHOICES {
		return Err(format!("A client can have at most {MAX_PROFILE_CHOICES} profiles"));
	}
	let named = choices
		.iter()
		.filter(|choice| *choice != HOST_PROFILE && *choice != NO_PROFILE);
	named.cloned().try_for_each(|choice| validate_id(&choice))
}

/// The settings in `stored`, a table of the state file. They are not trust: ones that cannot be
/// read leave the client with the configuration's instead of refusing it. But they never give it
/// the Main profile or Desktop Mode, which it may have been kept from.
pub(crate) fn read(stored: Option<&toml::Table>) -> ClientSettings {
	let Some(stored) = stored else {
		return ClientSettings::default();
	};
	let mut current = stored.clone();
	for name in [STORED_PROFILE, PROFILE, CHOICES, ONLY] {
		current.remove(name);
	}
	let settings = current
		.try_into()
		.map_err(|error: toml::de::Error| error.to_string())
		.and_then(|settings| validate(&settings).map(|()| settings))
		.unwrap_or_else(|error| {
			tracing::warn!(error, "Ignoring the unreadable stream settings of a client");
			let desktop_mode = stored.get(DESKTOP_MODE);
			ClientSettings {
				desktop_mode: desktop_mode.is_none_or(|allowed| allowed.as_bool() == Some(true)),
				..Default::default()
			}
		});
	let (profile, profile_choices) = read_profiles(stored);
	let mut settings = ClientSettings {
		profile,
		profile_choices,
		..settings
	};
	settings.settle();
	settings
}

/// The profile that the client in `stored` used last, and those that it is assigned to. Also
/// from before these were one list, when it could have the applications of the Main profile beside another
/// profile: it never gets more than it had, and does not keep those.
fn read_profiles(stored: &toml::Table) -> (Option<String>, Vec<String>) {
	let id = |value: &toml::Value| {
		let id = value
			.as_str()
			.filter(|id| *id == HOST_PROFILE || profiles::validate_id(id).is_ok());
		id.map(str::to_owned)
	};
	let last = stored.get(STORED_PROFILE).or_else(|| stored.get(PROFILE));
	let choices = stored.get(CHOICES);
	let limited = stored.get(ONLY).is_some_and(|only| only.as_bool() != Some(false));
	let mut assigned: Vec<_> = choices
		.and_then(toml::Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(id)
		.take(MAX_PROFILE_CHOICES)
		.collect();
	if limited {
		assigned.retain(|choice| choice != HOST_PROFILE);
	} else if last.is_none() && !assigned.is_empty() && !assigned.iter().any(|choice| choice == HOST_PROFILE) {
		// It was in the Main profile, before or because an older version put it there: with other
		// profiles alone, the last one is always named.
		assigned.push(HOST_PROFILE.into());
	}
	let profile = last.and_then(id);
	let says_nothing = last.is_none() && choices.is_none_or(|choices| choices.as_array().is_some_and(Vec::is_empty));
	if profile.is_none() && assigned.is_empty() && (limited || !says_nothing) {
		if !limited {
			tracing::warn!("The profiles of a client cannot be read. It is offered nothing until it is given one");
		}
		assigned.push(NO_PROFILE.into());
	}
	(profile, assigned)
}

/// Put what `settings` say into `stored`: the ones at their default are left out. Names this
/// version does not know stay for the version that does.
pub(crate) fn write(stored: &mut toml::Table, settings: &ClientSettings) -> Result<(), toml::ser::Error> {
	for name in ClientSettings::NAMES.into_iter().chain([STORED_PROFILE, ONLY]) {
		stored.remove(name);
	}
	let is_only = |profile: &str| settings.profile_choices == [profile];
	let defaults = toml::Table::try_from(ClientSettings::default())?;
	let mut table = toml::Table::try_from(settings)?;
	if is_only(NO_PROFILE) {
		table.remove(CHOICES);
		table.insert(ONLY.into(), true.into());
	}
	// An older version that gives such a client another profile, or none, changes all there is.
	if settings.profile.as_deref().is_some_and(is_only) {
		table.remove(CHOICES);
	}
	if let Some(profile) = table.remove(PROFILE) {
		table.insert(STORED_PROFILE.into(), profile);
	}
	stored.extend(
		table
			.into_iter()
			.filter(|(name, value)| defaults.get(name) != Some(value)),
	);
	Ok(())
}

/// The settings about profiles in `stored`, a table of the state file.
pub(crate) fn about_profiles(stored: &toml::Table) -> toml::Table {
	let names = [STORED_PROFILE, PROFILE, CHOICES, ONLY, DESKTOP_MODE];
	let settings = names.into_iter().filter_map(|name| stored.get_key_value(name));
	settings.map(|(name, value)| (name.clone(), value.clone())).collect()
}

/// Whether `stored` says anything about profiles that versions before them do not know.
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
	if in_full && !about_profiles(stored).is_empty() {
		stored.insert(ONLY.into(), false.into());
	}
}

/// Put back into `stored` what an older version dropped of `saved`, [`about_profiles`] from before.
/// Its own change of the profile counts. Returns whether anything was missing.
pub(crate) fn recover(stored: &mut toml::Table, saved: toml::Table) -> bool {
	if stored.contains_key(ONLY) {
		return false;
	}
	let changed = stored.contains_key(STORED_PROFILE) || stored.contains_key(PROFILE);
	let is_profile = |name: &str| name == STORED_PROFILE || name == PROFILE;
	let missing = saved.into_iter().filter(|(name, _)| !(changed && is_profile(name)));
	let before = stored.len();
	stored.extend(missing);
	stored.len() > before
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
			profile: Some("alex".into()),
			profile_choices: vec!["alex".into(), HOST_PROFILE.into()],
			desktop_mode: false,
		}
	}

	#[test]
	fn every_setting_is_named_and_survives_the_state_file() {
		let mut stored = toml::Table::new();
		write(&mut stored, &all()).unwrap();
		let mut names: Vec<_> = stored.keys().map(String::as_str).collect();
		let mut expected = ClientSettings::NAMES.map(|name| if name == PROFILE { STORED_PROFILE } else { name });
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
			"profile = '@host'",
			"profile_choices = []",
			"profile_only = false",
		] {
			let stored = toml::from_str(text).unwrap();
			assert_eq!(read(Some(&stored)), ClientSettings::default(), "{text}");
		}
		let choices: Vec<_> = (0..=MAX_PROFILE_CHOICES).map(|index| format!("c{index}")).collect();
		let many = ClientSettings {
			profile_choices: choices,
			..Default::default()
		};
		assert!(validate(&many).is_err());
		let unknown_word = ClientSettings {
			profile_choices: vec!["@other".into()],
			..Default::default()
		};
		assert!(validate(&unknown_word).is_err());
		let stored = toml::from_str("frame_limit = 'stream'\nfuture = 1").unwrap();
		assert_eq!(read(Some(&stored)).frame_limit, Some(ClientFrameLimit::Stream));
	}

	#[test]
	fn the_profile_is_stored_by_the_name_that_older_versions_read() {
		for name in ["steam_profile", "profile"] {
			let mut stored = toml::from_str(&format!("{name} = 'alex'\nfuture = 1")).unwrap();
			let settings = read(Some(&stored));
			assert_eq!(settings.profile.as_deref(), Some("alex"));
			write(&mut stored, &settings).unwrap();
			assert_eq!(stored, toml::from_str("steam_profile = 'alex'\nfuture = 1").unwrap());
		}
		let both = toml::from_str("profile = 'alex'\nsteam_profile = 'sam'").unwrap();
		assert_eq!(read(Some(&both)).profile.as_deref(), Some("sam"));
	}

	/// The profile used last, and those that the client is assigned to, in the settings `text`.
	fn profiles_in(text: &str) -> (Option<String>, Vec<String>) {
		let stored = toml::from_str(text).unwrap();
		let settings = read(Some(&stored));
		let mut written = stored;
		write(&mut written, &settings).unwrap();
		assert_eq!(read(Some(&written)), settings, "{text} becomes {written}");
		(settings.profile, settings.profile_choices)
	}

	/// Every form that the versions before wrote. No client gets more of this PC than it had there.
	#[test]
	fn the_profiles_of_older_versions_are_read() {
		for (text, last, assigned) in [
			("steam_profile = 'alex'", Some("alex"), &["alex"][..]),
			("steam_profile = 'alex'\nprofile_only = false", Some("alex"), &["alex"]),
			("steam_profile = 'alex'\nprofile_only = true", Some("alex"), &["alex"]),
			(
				"steam_profile = 'alex'\nprofile_choices = ['alex', 'sam']",
				Some("alex"),
				&["alex", "sam"],
			),
			(
				"steam_profile = 'robin'\nprofile_choices = ['alex']",
				Some("robin"),
				&["robin", "alex"],
			),
			(
				"steam_profile = 'alex'\nprofile_choices = ['alex', '@host']",
				Some("alex"),
				&["alex", "@host"],
			),
			// Its entry for this PC was Steam alone.
			(
				"steam_profile = 'alex'\nprofile_choices = ['alex', '@host']\nprofile_only = true",
				Some("alex"),
				&["alex"],
			),
			// It was in this PC, with or without an entry that went back there.
			("profile_choices = ['alex', '@host']", None, &["alex", "@host"]),
			("profile_choices = ['alex']", None, &["alex", "@host"]),
			(
				"profile_choices = ['alex']\nprofile_only = true",
				Some("alex"),
				&["alex"],
			),
			("profile_choices = ['@host']", None, &["@host"]),
			// It was offered nothing, or only this PC's Steam.
			("profile_only = true", None, &["@none"]),
			("profile_choices = ['@host']\nprofile_only = true", None, &["@none"]),
		] {
			let assigned = assigned.iter().map(|id| id.to_string()).collect();
			assert_eq!(profiles_in(text), (last.map(Into::into), assigned), "{text}");
		}
	}

	#[test]
	fn unreadable_profiles_do_not_give_a_client_the_main_profile() {
		for (text, last, assigned) in [
			("steam_profile = '../alex'", None, &["@none"][..]),
			("steam_profile = ''", None, &["@none"]),
			("steam_profile = 5", None, &["@none"]),
			("profile_choices = ['../alex']", None, &["@none"]),
			("profile_choices = 'alex'", None, &["@none"]),
			(
				"steam_profile = '../alex'\nprofile_choices = ['sam', 5]",
				Some("sam"),
				&["sam"],
			),
			(
				"steam_profile = 'alex'\nmax_bitrate_kbps = 'fast'",
				Some("alex"),
				&["alex"],
			),
			("steam_profile = 'alex'\nprofile_only = 'yes'", Some("alex"), &["alex"]),
			("profile_only = 'yes'", None, &["@none"]),
		] {
			let assigned = assigned.iter().map(|id| id.to_string()).collect();
			assert_eq!(profiles_in(text), (last.map(Into::into), assigned), "{text}");
		}
		for text in ["desktop_mode = false\nmax_bitrate_kbps = 'fast'", "desktop_mode = 'no'"] {
			assert!(!read(Some(&toml::from_str(text).unwrap())).desktop_mode, "{text}");
		}
		assert!(read(Some(&toml::from_str("max_bitrate_kbps = 'fast'").unwrap())).desktop_mode);
	}

	/// One profile is stored as the versions know it that had one Steam profile for each client.
	#[test]
	fn only_what_differs_is_stored() {
		let stored = |assigned: &[&str]| {
			let mut settings = ClientSettings::default();
			assigned.iter().for_each(|id| settings.assign(id, true));
			let mut stored = toml::Table::new();
			write(&mut stored, &settings).unwrap();
			stored
		};
		assert_eq!(stored(&[]), toml::Table::new());
		assert_eq!(stored(&["alex"]), toml::from_str("steam_profile = 'alex'").unwrap());
		assert_eq!(
			stored(&["alex", "sam"]),
			toml::from_str("steam_profile = 'alex'\nprofile_choices = ['alex', 'sam']").unwrap()
		);
		assert_eq!(
			stored(&["@host"]),
			toml::from_str("profile_choices = ['@host']").unwrap()
		);
		assert_eq!(
			stored(&["@host", "alex"]),
			toml::from_str("profile_choices = ['@host', 'alex']").unwrap()
		);
	}
}
