//! The stream settings of one paired client, which come before the configuration's.
//!
//! They apply from the client's next launch or resume. What the client itself asks for in that
//! request, and what it switches during a stream, still comes first; the bitrate limit always
//! holds.

use moonshine_management::dto::{ClientFrameLimit, ClientProfile, ClientSettings, HOST_PROFILE, NO_PROFILE};

use crate::session::auto_hdr::AutoHdrConfig;

use crate::profiles;
use crate::session::frame_limit;
use crate::session::stream::audio::ListeningChoice;

/// In kbit/s. Less is no picture, more no network.
const BITRATE_LIMITS: std::ops::RangeInclusive<u32> = 500..=4_000_000;
/// The most profiles that one client is assigned to.
const MAX_PROFILE_CHOICES: usize = 32;
const PROFILE: &str = "profile";
const CHOICES: &str = "profile_choices";
const DESKTOP_MODE: &str = "desktop_mode";
/// UPGRADE: from the nightlies of 0.27, remove in 0.28. The names under which they stored a client's
/// profiles. No stable release wrote them, and they are no longer read. A client whose settings
/// still have one is offered nothing until it is given a profile: without them it would read as a
/// client of the Main profile, which it may have been kept from.
const NIGHTLY_NAMES: [&str; 2] = ["steam_profile", "profile_only"];
/// Every name that says something about profiles.
const ABOUT_PROFILES: [&str; 5] = [PROFILE, CHOICES, DESKTOP_MODE, NIGHTLY_NAMES[0], NIGHTLY_NAMES[1]];

pub(crate) fn validate_profile(profile: &ClientProfile) -> Result<(), String> {
	if let Some(tuning) = profile.auto_hdr_tuning {
		AutoHdrConfig::from_tuning(tuning).validate_overrides("Client Auto HDR tuning")?;
	}
	Ok(())
}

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
	if let Some(profile) = &settings.stream_profile {
		validate_profile(profile)?;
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
	for name in [PROFILE, CHOICES].into_iter().chain(NIGHTLY_NAMES) {
		current.remove(name);
	}
	let stream_profile = current
		.remove("stream_profile")
		.or_else(|| stored.get(PROFILE).filter(|value| value.is_table()).cloned())
		.and_then(|value| {
			value
				.try_into::<ClientProfile>()
				.map_err(|error| error.to_string())
				.and_then(|profile| validate_profile(&profile).map(|()| profile))
				.map_err(|error| tracing::warn!(%error, "Ignoring an unreadable client profile"))
				.ok()
		});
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
	settings.stream_profile = stream_profile;
	settings
}

/// The profile that the client in `stored` used last, and those that it is assigned to. What cannot
/// be read never gives it the Main profile.
fn read_profiles(stored: &toml::Table) -> (Option<String>, Vec<String>) {
	if has_nightly_names(stored) {
		return (None, vec![NO_PROFILE.into()]);
	}
	let id = |value: &toml::Value| {
		let id = value
			.as_str()
			.filter(|id| *id == HOST_PROFILE || profiles::validate_id(id).is_ok());
		id.map(str::to_owned)
	};
	let last = stored.get(PROFILE);
	let choices = stored.get(CHOICES);
	let listed = || choices.and_then(toml::Value::as_array).into_iter().flatten();
	// Nothing at all. Whatever else is in the list, such a client never gets the Main profile.
	let nothing = listed().any(|choice| choice.as_str() == Some(NO_PROFILE));
	let mut assigned: Vec<_> = listed().filter_map(id).take(MAX_PROFILE_CHOICES).collect();
	if nothing {
		assigned.retain(|choice| choice != HOST_PROFILE);
	}
	let profile = last.and_then(id);
	let says_nothing = last.is_none() && choices.is_none_or(|choices| choices.as_array().is_some_and(Vec::is_empty));
	if profile.is_none() && assigned.is_empty() && (nothing || !says_nothing) {
		if !nothing {
			tracing::warn!("The profiles of a client cannot be read. It is offered nothing until it is given one");
		}
		assigned.push(NO_PROFILE.into());
	}
	(profile, assigned)
}

/// Whether `stored` still has a name under which the nightlies of 0.27 stored a client's profiles.
pub(crate) fn has_nightly_names(stored: &toml::Table) -> bool {
	NIGHTLY_NAMES.iter().any(|name| stored.contains_key(*name))
}

/// Put what `settings` say into `stored`: the ones at their default are left out. Names this
/// version does not know stay for the version that does.
pub(crate) fn write(stored: &mut toml::Table, settings: &ClientSettings) -> Result<(), toml::ser::Error> {
	for name in ClientSettings::NAMES.into_iter().chain(NIGHTLY_NAMES) {
		stored.remove(name);
	}
	let defaults = toml::Table::try_from(ClientSettings::default())?;
	let table = toml::Table::try_from(settings)?;
	stored.extend(
		table
			.into_iter()
			.filter(|(name, value)| defaults.get(name) != Some(value)),
	);
	Ok(())
}

/// The settings about profiles in `stored`, a table of the state file.
pub(crate) fn about_profiles(stored: &toml::Table) -> toml::Table {
	let settings = ABOUT_PROFILES.into_iter().filter_map(|name| stored.get_key_value(name));
	settings.map(|(name, value)| (name.clone(), value.clone())).collect()
}

/// Whether `stored` says anything about profiles. Versions before profiles know none of it.
pub(crate) fn is_new_to_older_versions(stored: &toml::Table) -> bool {
	ABOUT_PROFILES.iter().any(|name| stored.contains_key(*name))
}

/// Put back into `stored` what an older version dropped of `saved`, [`about_profiles`] from before.
/// What it kept stays as it is. Returns whether anything was missing.
pub(crate) fn recover(stored: &mut toml::Table, saved: toml::Table) -> bool {
	let before = stored.len();
	for (name, value) in saved {
		stored.entry(name).or_insert(value);
	}
	stored.len() > before
}

/// The paired client profile shared by Foundation live control and discovery.
pub(crate) fn mac_foundation(settings: &ClientSettings) -> bool {
	use moonshine_management::dto::{ClientCompatibility, ClientFamilyPreference};
	settings.stream_profile.is_some_and(|profile| {
		profile.family == ClientFamilyPreference::MacEnhanced
			&& profile.effective_compatibility() == ClientCompatibility::Foundation
	})
}

/// Qt's cursor extension requires Foundation and a client-side cursor.
pub(crate) fn qt_cursor_enabled(settings: &ClientSettings) -> bool {
	use moonshine_management::dto::{ClientCompatibility, ClientFamilyPreference};
	settings.stream_profile.is_some_and(|profile| {
		!profile.cursor_in_video
			&& profile.family == ClientFamilyPreference::QtVPlus
			&& profile.effective_compatibility() == ClientCompatibility::Foundation
	})
}

pub(crate) fn cursor_in_video(settings: &ClientSettings) -> bool {
	settings.stream_profile.is_some_and(|profile| profile.cursor_in_video)
}

pub(crate) fn moonlight_tvos_workaround(settings: &ClientSettings) -> Option<bool> {
	settings
		.stream_profile
		.and_then(|profile| profile.moonlight_tvos_workaround)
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
			stream_profile: Some(ClientProfile {
				auto_hdr_veto: true,
				cursor_in_video: true,
				moonlight_tvos_workaround: Some(false),
				..Default::default()
			}),
		}
	}

	#[test]
	fn every_setting_is_named_and_survives_the_state_file() {
		let mut stored = toml::Table::new();
		write(&mut stored, &all()).unwrap();
		let mut names: Vec<_> = stored.keys().map(String::as_str).collect();
		let mut expected = ClientSettings::NAMES;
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
	fn the_controller_workaround_choice_applies_without_an_apple_profile() {
		let mut settings = ClientSettings::default();
		assert_eq!(moonlight_tvos_workaround(&settings), None);
		for choice in [None, Some(true), Some(false)] {
			settings.stream_profile = Some(ClientProfile {
				moonlight_tvos_workaround: choice,
				..Default::default()
			});
			assert_eq!(moonlight_tvos_workaround(&settings), choice);
		}
	}

	#[test]
	fn an_old_stream_profile_does_not_replace_the_game_assignment() {
		let mut stored = toml::from_str("profile_choices = ['alex']\n[profile]\nauto_hdr_veto = true").unwrap();
		let settings = read(Some(&stored));
		assert_eq!(settings.profile.as_deref(), Some("alex"));
		assert!(settings.stream_profile.unwrap().auto_hdr_veto);
		write(&mut stored, &settings).unwrap();
		assert_eq!(stored[PROFILE].as_str(), Some("alex"));
		assert_eq!(stored["stream_profile"]["auto_hdr_veto"].as_bool(), Some(true));
		assert_eq!(read(Some(&stored)), settings);

		let unassigned = toml::from_str("[profile]\nauto_hdr_veto = true").unwrap();
		let unassigned = read(Some(&unassigned));
		assert!(unassigned.stream_profile.unwrap().auto_hdr_veto);
		assert!(!unassigned.has_main_profile());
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

	/// A client whose settings still have a name of the nightlies is offered nothing, whatever the
	/// names say and whatever stands beside them. Giving it a profile removes them.
	#[test]
	fn the_names_of_the_nightlies_give_nothing() {
		for text in [
			"steam_profile = 'alex'",
			"steam_profile = 'alex'\nprofile_choices = ['alex', '@host']",
			"profile_only = false",
			"profile_only = true",
			"profile = 'alex'\nprofile_choices = ['alex', '@host']\nprofile_only = false",
			"profile_choices = ['@host']\nsteam_profile = 5",
		] {
			assert_eq!(profiles_in(text), (None, vec![NO_PROFILE.to_owned()]), "{text}");
			let stored: toml::Table = toml::from_str(text).unwrap();
			assert!(
				has_nightly_names(&stored) && is_new_to_older_versions(&stored),
				"{text}"
			);
			// The copy for a version before profiles keeps them, so that going there and back
			// does not make the client one of the Main profile.
			assert!(has_nightly_names(&about_profiles(&stored)), "{text}");
		}
		let mut stored: toml::Table =
			toml::from_str("steam_profile = 'alex'\nprofile_only = false\nnight_mode = true\nfuture = 1").unwrap();
		let mut settings = read(Some(&stored));
		assert_eq!(settings.night_mode, Some(true), "the other settings are read");
		settings.assign("sam", true);
		write(&mut stored, &settings).unwrap();
		assert!(!has_nightly_names(&stored), "{stored}");
		let after = read(Some(&stored));
		assert_eq!(after.profile_choices, ["sam"]);
		assert_eq!((after.night_mode, stored.get("future")), (Some(true), Some(&1.into())));
	}

	/// The profile used last, and those that the client is assigned to, in the settings `text`.
	/// They are the same after the settings were written.
	fn profiles_in(text: &str) -> (Option<String>, Vec<String>) {
		let stored: toml::Table = toml::from_str(text).unwrap();
		let settings = read(Some(&stored));
		let mut written = stored.clone();
		write(&mut written, &settings).unwrap();
		assert_eq!(read(Some(&written)), settings, "{text} becomes {written}");
		(settings.profile, settings.profile_choices)
	}

	/// What this version writes for a client's profiles reads back as it was, also when nothing
	/// else is in the table.
	#[test]
	fn todays_names_are_read() {
		for (text, last, assigned) in [
			(
				"profile = 'alex'\nprofile_choices = ['alex']",
				Some("alex"),
				&["alex"][..],
			),
			(
				"profile = 'sam'\nprofile_choices = ['alex', 'sam']",
				Some("sam"),
				&["alex", "sam"],
			),
			(
				"profile = 'alex'\nprofile_choices = ['alex', '@host']",
				Some("alex"),
				&["alex", "@host"],
			),
			("profile_choices = ['@host', 'alex']", None, &["@host", "alex"]),
			("profile_choices = ['@none']", None, &["@none"]),
		] {
			let assigned: Vec<_> = assigned.iter().map(|id| id.to_string()).collect();
			assert_eq!(profiles_in(text), (last.map(Into::into), assigned.clone()), "{text}");
			let mut written = toml::Table::new();
			let settings = ClientSettings {
				profile: last.map(Into::into),
				profile_choices: assigned,
				..Default::default()
			};
			write(&mut written, &settings).unwrap();
			assert_eq!(written, toml::from_str(text).unwrap(), "{text}");
		}
	}

	/// A client that has nothing never gets the Main profile because of what else is in the list.
	#[test]
	fn nothing_beside_another_choice_never_adds_the_main_profile() {
		for (text, last, assigned) in [
			("profile_choices = ['@none', 'alex']", Some("alex"), &["alex"][..]),
			("profile_choices = ['@none', '@none']", None, &["@none"]),
			("profile_choices = ['@none', 5]", None, &["@none"]),
			("profile = 'alex'\nprofile_choices = ['@none']", Some("alex"), &["alex"]),
		] {
			let assigned: Vec<_> = assigned.iter().map(|id| id.to_string()).collect();
			assert_eq!(profiles_in(text), (last.map(Into::into), assigned), "{text}");
		}
	}

	/// A list without the profile used last, which only a file edited by hand has. The client is
	/// in the profiles that the list names and in no other.
	#[test]
	fn a_list_alone_names_every_profile_of_the_client() {
		for (text, last, assigned) in [
			("profile_choices = ['alex']", Some("alex"), &["alex"][..]),
			("profile_choices = ['alex', 'sam']", Some("alex"), &["alex", "sam"]),
			("profile_choices = ['alex', '@host']", None, &["alex", "@host"]),
			("profile_choices = ['@host']", None, &["@host"]),
			(
				"profile = 'robin'\nprofile_choices = ['alex']",
				Some("robin"),
				&["robin", "alex"],
			),
		] {
			let assigned = assigned.iter().map(|id| id.to_string()).collect();
			assert_eq!(profiles_in(text), (last.map(Into::into), assigned), "{text}");
		}
	}

	#[test]
	fn unreadable_profiles_do_not_give_a_client_the_main_profile() {
		for (text, last, assigned) in [
			("profile = '../alex'", None, &["@none"][..]),
			("profile = ''", None, &["@none"]),
			("profile = 5", None, &["@none"]),
			("profile_choices = ['../alex']", None, &["@none"]),
			("profile_choices = 'alex'", None, &["@none"]),
			(
				"profile = '../alex'\nprofile_choices = ['sam', 5]",
				Some("sam"),
				&["sam"],
			),
			("profile = 'alex'\nmax_bitrate_kbps = 'fast'", Some("alex"), &["alex"]),
		] {
			let assigned = assigned.iter().map(|id| id.to_string()).collect();
			assert_eq!(profiles_in(text), (last.map(Into::into), assigned), "{text}");
		}
		for text in ["desktop_mode = false\nmax_bitrate_kbps = 'fast'", "desktop_mode = 'no'"] {
			assert!(!read(Some(&toml::from_str(text).unwrap())).desktop_mode, "{text}");
		}
		assert!(read(Some(&toml::from_str("max_bitrate_kbps = 'fast'").unwrap())).desktop_mode);
	}

	#[test]
	fn recovering_adds_only_what_is_missing() {
		let table = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
		let saved = table("profile = 'alex'\nprofile_choices = ['alex']\ndesktop_mode = false");
		let mut dropped = toml::Table::new();
		assert!(recover(&mut dropped, saved.clone()));
		assert_eq!(dropped, saved);
		let mut kept = table("profile_choices = ['sam']\nnight_mode = true");
		assert!(recover(&mut kept, saved.clone()));
		let expected = "profile = 'alex'\nprofile_choices = ['sam']\ndesktop_mode = false\nnight_mode = true";
		assert_eq!(kept, table(expected));
		assert!(!recover(&mut kept, saved));
	}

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
		assert_eq!(
			stored(&["alex"]),
			toml::from_str("profile = 'alex'\nprofile_choices = ['alex']").unwrap()
		);
		assert_eq!(
			stored(&["alex", "sam"]),
			toml::from_str("profile = 'alex'\nprofile_choices = ['alex', 'sam']").unwrap()
		);
		assert_eq!(
			stored(&["@none"]),
			toml::from_str("profile_choices = ['@none']").unwrap()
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
