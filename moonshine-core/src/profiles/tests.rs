use moonshine_management::dto::HOST_PROFILE;

use super::*;

struct Fixture {
	profiles: Profiles,
	state: PersistentState,
	folder: tempfile::TempDir,
}

fn fixture(state: &str, config: &str) -> Fixture {
	fixture_in(tempfile::tempdir().unwrap(), state, config)
}

fn fixture_in(folder: tempfile::TempDir, state: &str, config: &str) -> Fixture {
	let path = folder.path().join("state.toml");
	std::fs::write(&path, format!("unique_id = 'u'\npaired_certs = ['a', 'b']\n{state}")).unwrap();
	let state = PersistentState::load(path).unwrap();
	let config: Config = toml::from_str(config).unwrap();
	Fixture {
		profiles: Profiles::open(&state, &config),
		state,
		folder,
	}
}

impl Fixture {
	fn folder(&self, path: &str) -> PathBuf {
		let path = self.folder.path().join(path);
		std::fs::create_dir_all(&path).unwrap();
		path
	}

	fn text(&self) -> String {
		std::fs::read_to_string(self.state.path()).unwrap()
	}

	fn ids(&self) -> Vec<String> {
		let profiles = self.profiles.list().unwrap();
		profiles.into_iter().map(|profile| profile.id).collect()
	}
}

fn named(name: &str) -> NewProfile {
	serde_json::from_value(serde_json::json!({ "name": name })).unwrap()
}

fn uses(profile: &str) -> ClientSettings {
	let mut settings = ClientSettings::default();
	settings.assign(profile, true);
	settings
}

#[test]
fn a_pc_without_profiles_has_none_and_writes_nothing() {
	let fixture = fixture("", "");
	let before = fixture.text();
	assert_eq!(fixture.ids(), Vec::<String>::new());
	assert_eq!(fixture.profiles.get("alex").unwrap(), None);
	assert!(fixture.profiles.leftovers().is_empty());
	assert_eq!(fixture.text(), before);
	assert!(!before.contains("profile"), "{before}");
}

#[test]
fn the_sandbox_profiles_of_earlier_versions_work_as_before() {
	let fixture = fixture(
		"[client_settings.a]\nprofile = 'sam'\nprofile_choices = ['sam']\n",
		"[[application]]\ntitle = 'Family'\ncommand = ['steam']\nprofile = 'family'\n",
	);
	let before = fixture.text();
	fixture.folder("profiles/alex");
	fixture.folder("profiles/.cache");
	std::fs::write(fixture.folder.path().join("profiles/file"), "").unwrap();
	// Named by a client or the configuration, they get their folder at the first launch.
	assert_eq!(fixture.ids(), ["alex", "family", "sam"]);
	let alex = fixture.profiles.get("alex").unwrap().unwrap();
	assert_eq!(alex, fixture.profiles.record("alex").unwrap());
	assert_eq!(
		(
			alex.settings.name.as_str(),
			alex.settings.view,
			&alex.settings.shared_games
		),
		("alex", ProfileView::Whole, &SharedGames::None)
	);
	assert_eq!(fixture.text(), before);
	assert_eq!(
		fixture
			.profiles
			.home("alex")
			.strip_prefix(fixture.folder.path())
			.unwrap(),
		Path::new("profiles/alex")
	);

	// It gets a record with its first change.
	let mut settings = alex.settings;
	settings.name = "Alex".into();
	fixture.profiles.change("alex", settings.clone()).unwrap();
	let changed = fixture.profiles.get("alex").unwrap().unwrap();
	assert_eq!((&changed.settings, changed.created_at), (&settings, None));

	// It keeps what a sandbox profile from before 0.27 sees of the PC until it is changed to what only
	// today's profiles have.
	assert!(!changed.is_kept_apart());
	settings.view = ProfileView::Short;
	assert!(fixture.profiles.change("alex", settings).unwrap().is_kept_apart());
	// The other two have no folder yet, so they are new.
	let family = fixture.profiles.get("family").unwrap().unwrap();
	assert!(
		fixture
			.profiles
			.change("family", family.settings)
			.unwrap()
			.is_kept_apart()
	);
	let mut made = named("Robin");
	made.view = ProfileView::Whole;
	assert!(fixture.profiles.create(made).unwrap().is_kept_apart());
}

/// The launch and the scanners find a home by its profile, not through the registry.
#[test]
fn homes_are_the_sandbox_profiles() {
	let state = PersistentState::isolated(crate::state::state_path().unwrap());
	let profiles = Profiles::open(&state, &Config::default());
	assert_eq!(
		profiles.home("alex"),
		crate::sandbox::profiles::profile_dir("alex").unwrap()
	);
}

#[test]
fn new_profiles_get_an_id_from_their_name() {
	let fixture = fixture("", "");
	let alex = fixture.profiles.create(named(" Alex ")).unwrap();
	assert_eq!((alex.id.as_str(), alex.settings.name.as_str()), ("alex", "Alex"));
	assert_eq!(
		(alex.settings.view, &alex.settings.shared_games),
		(ProfileView::Short, &SharedGames::All)
	);
	assert!(alex.created_at.is_some());
	assert_eq!(fixture.profiles.get("alex").unwrap().unwrap(), alex);
	assert!(!fixture.profiles.home("alex").exists(), "its first launch makes it");

	assert!(matches!(
		fixture.profiles.create(named("ALEX")),
		Err(ProfileError::NameTaken(_))
	));
	fixture.folder("profiles/Sam");
	fixture.folder("profile-layers/guest");
	for (name, id) in [
		("Sam!", "sam-2"),
		("Guest", "guest-2"),
		("Alex & Sam", "alex-sam"),
		("Zoë", "zo"),
		("日本", "profile"),
		("東京", "profile-2"),
		(&"x".repeat(40), &"x".repeat(32)),
	] {
		assert_eq!(fixture.profiles.create(named(name)).unwrap().id, id, "{name}");
	}
}

#[test]
fn unusable_settings_are_refused() {
	let fixture = fixture("", "");
	fixture.profiles.create(named("Alex")).unwrap();
	let sam = fixture.profiles.create(named("Sam")).unwrap();
	let with = |change: &dyn Fn(&mut ProfileSettings)| {
		let mut settings = sam.settings.clone();
		change(&mut settings);
		fixture.profiles.change("sam", settings)
	};
	for name in ["", "  ", "a\nb", &"x".repeat(41)] {
		let refused = with(&|settings| settings.name = name.into());
		assert!(matches!(refused, Err(ProfileError::Invalid(_))), "{name:?}");
	}
	for color in ["", "blue", "#fff", "#3f7fdg", "3f7fd0", "#3f7fd01"] {
		let refused = with(&|settings| settings.color = Some(color.into()));
		assert!(matches!(refused, Err(ProfileError::Invalid(_))), "{color:?}");
	}
	let refused = with(&|settings| settings.shared_games = SharedGames::Only((0..=10_000).collect()));
	assert!(matches!(refused, Err(ProfileError::Invalid(_))));
	assert!(matches!(
		with(&|settings| settings.name = "alex".into()),
		Err(ProfileError::NameTaken(_))
	));
	assert!(matches!(
		fixture.profiles.change("nobody", sam.settings.clone()),
		Err(ProfileError::Unknown(_))
	));
	assert_eq!(fixture.profiles.get("sam").unwrap().unwrap(), sam, "unchanged");

	let changed = with(&|settings| {
		settings.name = "SAM".into();
		settings.color = Some("#3F7FD0".into());
		settings.shared_games = SharedGames::Only(vec![20, 10, 20]);
	})
	.unwrap();
	assert_eq!(changed.settings.color.as_deref(), Some("#3f7fd0"));
	assert_eq!(changed.settings.shared_games, SharedGames::Only(vec![10, 20]));
	assert_eq!(fixture.profiles.get("sam").unwrap().unwrap(), changed);
	let cleared = with(&|settings| settings.color = None).unwrap();
	assert_eq!(cleared.settings.color, None);
	assert_eq!(fixture.profiles.get("sam").unwrap().unwrap(), cleared);
}

#[test]
fn a_record_keeps_what_this_version_does_not_know() {
	let fixture = fixture(
		"[profiles.alex]\nname = 'Alex'\nview = 'sideways'\nshared_games = [10]\ncreated_at = 5\npin = '1234'\n",
		"",
	);
	let alex = fixture.profiles.get("alex").unwrap().unwrap();
	assert_eq!(alex.settings.view, ProfileView::Whole, "as if it were missing");
	assert_eq!(alex.settings.shared_games, SharedGames::Only(vec![10]));
	assert_eq!(alex.created_at, Some(5));
	fixture.profiles.change("alex", alex.settings).unwrap();
	let record = fixture.state.profile("alex").unwrap().unwrap();
	assert_eq!(record["pin"].as_str(), Some("1234"));
	assert_eq!(record["created_at"].as_integer(), Some(5));
	assert_eq!(record["shared_games"], toml::Value::Array(vec![10.into()]));
	let restarted = PersistentState::load(fixture.state.path().to_path_buf()).unwrap();
	assert_eq!(restarted.profile("alex").unwrap(), Some(record));
}

/// Profiles that do not empty themselves are recorded, in the state file and its copy, as before that
/// could be set.
#[test]
fn only_a_profile_that_empties_itself_has_a_word_about_it() {
	let fixture = fixture(
		"[profiles.alex]\nname = 'Alex'\nview = 'short'\nshared_games = 'all'\ncreated_at = 5\n",
		"",
	);
	let texts = || {
		let copy = fixture.state.path().with_file_name("profiles.toml");
		(fixture.text(), std::fs::read_to_string(copy).unwrap())
	};
	let mut settings = fixture.profiles.record("alex").unwrap().settings;
	settings.color = Some("#3f7fd0".into());
	fixture.profiles.change("alex", settings.clone()).unwrap();
	let record = "[profiles.alex]\ncolor = \"#3f7fd0\"\ncreated_at = 5\nname = \"Alex\"\nshared_games = \"all\"\n\
	              view = \"short\"\n";
	let before = texts();
	assert!(before.0.contains(record) && before.1.ends_with(record), "{before:?}");
	assert!(fixture.profiles.to_empty().unwrap().is_empty());

	settings.empties_itself = true;
	let changed = fixture.profiles.change("alex", settings.clone()).unwrap();
	assert!(changed.settings.empties_itself);
	assert_eq!(fixture.profiles.get("alex").unwrap().unwrap(), changed);
	assert!(
		fixture.profiles.to_empty().unwrap().is_empty(),
		"what is in it stays until it is used"
	);
	fixture.profiles.note_use("alex").unwrap();
	assert_eq!(fixture.profiles.to_empty().unwrap(), ["alex"]);

	// Other changes keep that in mind. Turning it off keeps the files, also later.
	settings.name = "Guest".into();
	fixture.profiles.change("alex", settings.clone()).unwrap();
	assert_eq!(fixture.profiles.to_empty().unwrap(), ["alex"]);
	settings.name = "Alex".into();
	settings.empties_itself = false;
	fixture.profiles.change("alex", settings.clone()).unwrap();
	assert_eq!(texts(), before);
	settings.empties_itself = true;
	fixture.profiles.change("alex", settings).unwrap();
	assert!(fixture.profiles.to_empty().unwrap().is_empty());
}

#[test]
fn a_profile_that_empties_itself_still_does_after_an_older_version_ran() {
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\nempties_itself = true\n", "");
	fixture.profiles.note_use("alex").unwrap();
	let mut state: toml::Table = fixture.text().parse().unwrap();
	for name in ["profiles", "profiles_saved"] {
		state.remove(name).unwrap();
	}
	std::fs::write(fixture.state.path(), state.to_string()).unwrap();
	let state = PersistentState::load(fixture.state.path().to_path_buf()).unwrap();
	let profiles = Profiles::open(&state, &Config::default());
	assert!(profiles.record("alex").unwrap().settings.empties_itself);
	assert_eq!(profiles.to_empty().unwrap(), ["alex"]);
}

/// What a visitor leaves elsewhere on the PC, no reset takes away.
#[test]
fn a_profile_that_empties_itself_sees_only_its_own_files() {
	let fixture = fixture("", "");
	let mut new = named("Guest");
	new.empties_itself = true;
	new.view = ProfileView::Whole;
	let refused = |result: Result<ProfileRecord, ProfileError>| match result {
		Err(ProfileError::Invalid(reason)) => assert!(reason.contains("only its own files"), "{reason}"),
		other => panic!("{other:?}"),
	};
	refused(fixture.profiles.create(new.clone()));
	new.view = ProfileView::Short;
	let guest = fixture.profiles.create(new).unwrap();
	let mut whole = guest.settings.clone();
	whole.view = ProfileView::Whole;
	refused(fixture.profiles.change("guest", whole.clone()));
	let restored = fixture.profiles.restore("guest", &whole, None);
	assert!(matches!(restored, Err(ProfileError::Invalid(_))));
	assert_eq!(fixture.profiles.get("guest").unwrap().unwrap(), guest);
	whole.empties_itself = false;
	fixture.profiles.change("guest", whole).unwrap();

	// A record that somebody wrote by hand.
	let by_hand = "empties_itself = true\nview = 'whole'".parse().unwrap();
	assert_eq!(read("guest", Some(&by_hand)).settings.view, ProfileView::Short);
}

/// What it does is a reset with the games, and nothing where there was no use.
#[test]
fn a_used_profile_is_emptied_once_with_its_games() {
	let fixture = fixture(
		"[profiles.alex]\nempties_itself = true\n[profiles.sam]\nto_empty = true\n",
		"",
	);
	let save = fixture.folder("profiles/alex/.config").join("save");
	let game = fixture
		.folder("profiles/alex/.local/share/Steam/steamapps/common/Harbor")
		.join("game");
	let other = fixture.folder("profiles/sam").join("save");
	let write = || [&save, &game, &other].map(|path| std::fs::write(path, "x").unwrap());
	write();
	for id in ["alex", "sam", "nobody"] {
		assert!(fixture.profiles.empty_after_use(id).unwrap().is_none(), "{id}");
	}
	fixture.profiles.note_use("alex").unwrap();
	fixture.profiles.empty_after_use("alex").unwrap().unwrap().delete();
	assert_eq!([&save, &game, &other].map(|path| path.exists()), [false, false, true]);
	assert!(fixture.profiles.empty_after_use("alex").unwrap().is_none());
	let settings = fixture.profiles.record("alex").unwrap().settings;
	assert!(settings.empties_itself, "also after the next use");
}

#[test]
fn a_profile_is_given_to_clients_and_taken_from_the_others() {
	let fixture = fixture("", "");
	for name in ["Alex", "Sam"] {
		fixture.profiles.create(named(name)).unwrap();
	}
	let assigned = || ["a", "b"].map(|client| fixture.state.client_settings(client).unwrap().profile_choices);
	let set = |id: &str, clients: &[&str]| {
		let clients = clients.iter().map(|client| client.to_string()).collect();
		fixture.profiles.set_clients(id, &clients)
	};
	let none = Vec::<String>::new;
	assert!(set("alex", &["a", "b"]).unwrap());
	assert_eq!(assigned(), [["alex"], ["alex"]]);
	assert!(!set("alex", &["b", "a"]).unwrap(), "no change");
	assert!(set("sam", &["b"]).unwrap());
	assert!(set("alex", &["a"]).unwrap());
	assert_eq!(assigned(), [["alex"], ["sam"]]);
	assert!(set(HOST_PROFILE, &["a"]).unwrap());
	assert_eq!(
		assigned(),
		[vec!["alex".to_string(), HOST_PROFILE.into()], vec!["sam".into()]]
	);
	assert!(set("alex", &[]).unwrap());
	assert!(set("sam", &[]).unwrap());
	assert_eq!(assigned(), [vec![HOST_PROFILE.to_string()], none()]);

	assert!(matches!(set("nobody", &["a"]), Err(ProfileError::Unknown(_))));
	let unknown = set("alex", &["b", "stranger"]).unwrap_err();
	assert!(matches!(unknown, ProfileError::State(StateError::UnknownClient)));
	let many = ClientSettings {
		profile_choices: (0..32).map(|index| format!("c{index}")).collect(),
		..Default::default()
	};
	fixture.state.set_client_settings("a", &many).unwrap();
	let refused = set("alex", &["a", "b"]).unwrap_err();
	assert!(matches!(refused, ProfileError::State(StateError::Settings(_))));
	assert_eq!(assigned()[1], none(), "all or nothing");
}

#[test]
fn clients_get_only_profiles_that_exist() {
	let fixture = fixture("", "");
	fixture.profiles.create(named("Alex")).unwrap();
	let check = |new: &ClientSettings, current: &ClientSettings| fixture.profiles.check_client_settings(new, current);
	let host = ClientSettings::default();
	check(&host, &host).unwrap();
	check(&uses("alex"), &host).unwrap();
	let nothing: ClientSettings = toml::from_str("profile_choices = ['@none']").unwrap();
	check(&nothing, &host).unwrap();
	let choices = |ids: &[&str]| ClientSettings {
		profile_choices: ids.iter().map(|id| id.to_string()).collect(),
		..Default::default()
	};
	check(&choices(&["alex", HOST_PROFILE]), &host).unwrap();
	for unknown in [uses("Alex"), uses("nobody"), choices(&["alex", "nobody"])] {
		assert!(matches!(check(&unknown, &host), Err(ProfileError::Unknown(_))));
	}
	// One that is gone does not keep the other settings from changing.
	let mut current = choices(&["gone"]);
	let new = ClientSettings {
		night_mode: Some(true),
		..current.clone()
	};
	check(&new, &current).unwrap();
	current.profile_choices.clear();
	assert!(check(&new, &current).is_err());
}

#[test]
fn a_reset_empties_the_home_and_keeps_the_games_unless_told() {
	let fixture = fixture("", "");
	fixture.profiles.create(named("Alex")).unwrap();
	let stored = pin::stored(pin("1234")).unwrap();
	fixture.profiles.set_pin(Some("alex"), Some(stored)).unwrap();
	fixture.profiles.reset("alex", false).unwrap().delete();
	assert!(!fixture.profiles.home("alex").exists(), "there was nothing to empty");
	assert!(
		fixture.profiles.has_pin(Some("alex")),
		"a reset is no way around the PIN"
	);

	let save = fixture.folder("profiles/alex/.config").join("save");
	let game = fixture
		.folder("profiles/alex/.local/share/Steam/steamapps/common")
		.join("game");
	// In a shared library outside the home: a game that the profile installed, and a save.
	let library = "profile-layers/alex/layers/games-1/steamapps";
	let layer = fixture.folder(&format!("{library}/common/Harbor")).join("game");
	let manifest = "\"AppState\" { \"installdir\" \"Harbor\" \"StateFlags\" \"4\" }";
	std::fs::write(fixture.folder(library).join("appmanifest_30.acf"), manifest).unwrap();
	let other_save = fixture.folder(&format!("{library}/compatdata/30")).join("save");
	let sync = fixture.profiles.sync_record("alex");
	let write = || [&save, &other_save, &game, &layer, &sync].map(|path| std::fs::write(path, "x").unwrap());
	write();
	fixture.profiles.reset("alex", false).unwrap().delete();
	assert_eq!(
		[&save, &other_save, &game, &layer, &sync].map(|path| path.exists()),
		[false, false, true, true, true]
	);

	fixture.profiles.reset("alex", true).unwrap().delete();
	assert_eq!([&save, &game, &layer, &sync].map(|path| path.exists()), [false; 4]);
	assert!(fixture.profiles.home("alex").is_dir());
	assert!(!fixture.folder.path().join("profile-layers/alex").exists());
	assert!(fixture.profiles.get("alex").unwrap().is_some());
	assert!(matches!(
		fixture.profiles.reset("nobody", false),
		Err(ProfileError::Unknown(_))
	));
}

/// A shared game's folder that is the profile's, in its library in the home.
fn with_shared_game(fixture: &Fixture) -> PathBuf {
	let host = dirs::home_dir().unwrap().join(".local/share/Steam");
	let record = format!(
		"[folders.'{}']\nShared = {{ app = 1, shared = true }}\n",
		host.display()
	);
	fixture.folder("profile-layers/alex/layers");
	std::fs::write(fixture.profiles.sync_record("alex"), record).unwrap();
	let common = fixture.folder("profiles/alex/.local/share/Steam/steamapps/common");
	std::fs::create_dir_all(common.join("Own")).unwrap();
	std::fs::write(common.join("Own/game"), "x").unwrap();
	common
}

/// The folders that a program took its own rights to away are no hiding place, and the profile has
/// them back.
#[test]
fn a_reset_looks_into_folders_that_the_profile_locked() {
	use std::os::unix::fs::PermissionsExt;
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\n", "");
	for locked in ["steamapps/common", "steamapps", "", "../../.."] {
		let common = with_shared_game(&fixture);
		std::fs::create_dir_all(common.join("Shared")).unwrap();
		std::fs::write(common.join("Shared/save"), "x").unwrap();
		let path = common.parent().unwrap().parent().unwrap().join(locked);
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
		fixture.profiles.reset("alex", false).unwrap().delete();
		assert!(common.join("Own/game").exists(), "{locked:?}");
		assert!(!common.join("Shared").exists(), "{locked:?}");
		std::fs::write(common.join("new"), "x").unwrap();
		assert_eq!(std::fs::read_dir(fixture.folder("profiles")).unwrap().count(), 1);
		let home = std::fs::metadata(fixture.profiles.home("alex")).unwrap();
		assert_eq!(home.permissions().mode() & 0o777, 0o700);
	}
}

/// What an interrupted attempt left goes with the next one, unless a game to keep is in it.
#[test]
fn a_later_reset_and_the_next_start_clean_up_after_an_earlier_one() {
	let fixture = fixture(
		"[profiles.alex]\nname = 'Alex'\n[profiles.sam]\nempties_itself = true\n",
		"",
	);
	let id = "0123456789abcdef0123456789abcdef";
	let left = |kind: &str, of: &str, file: &str| {
		let path = fixture
			.folder
			.path()
			.join("profiles")
			.join(format!(".pyroshine-{kind}-{of}-{id}"));
		let file = path.join(file);
		std::fs::create_dir_all(file.parent().unwrap()).unwrap();
		std::fs::write(file, "x").unwrap();
		path
	};
	const GAME: &str = ".local/share/Steam/steamapps/common/Own/game";
	let make = || {
		fixture.folder("profiles/alex");
		[
			left("removed", "alex", "save"),
			left("removed", &format!("sam-{id}"), "save"),
			left("emptied", "sam", GAME),
			left("emptied", "gone", GAME),
			left("emptied", "alex-2", "save"),
			left("emptied", "alex", GAME),
		]
	};
	let exist = |paths: &[PathBuf; 6]| paths.each_ref().map(|path| path.exists());

	let paths = make();
	fixture.profiles.reset("alex", false).unwrap().delete();
	assert_eq!(exist(&paths), [false, true, true, true, true, true]);
	fixture.profiles.reset("alex", true).unwrap().delete();
	assert_eq!(exist(&paths), [false, true, true, true, true, false]);
	make();
	let mut told = Vec::new();
	for mut removed in fixture.profiles.leftovers() {
		told.extend(removed.delete_inside());
		removed.delete();
	}
	let told_of = |of: &str| {
		told.iter()
			.find(|left| left.contains(&format!("-emptied-{of}-")))
			.unwrap()
	};
	assert!(told_of("alex").contains("deleting the profile"), "{told:?}");
	assert!(told_of("gone").contains("rename the folder to"), "{told:?}");
	assert_eq!(
		exist(&paths),
		[false, false, false, true, false, true],
		"games of Alex, and of a profile that only a home folder told of"
	);
	std::fs::remove_file(paths[5].join(GAME)).unwrap();
	std::fs::remove_dir(paths[5].join(GAME).parent().unwrap()).unwrap();
	std::fs::write(paths[5].join("save"), "x").unwrap();
	for removed in fixture.profiles.leftovers() {
		removed.delete();
	}
	assert_eq!(exist(&paths), [false, false, false, true, false, false]);
}

/// Folders for layers that other programs see can have any names in them.
#[test]
fn a_look_at_leftovers_follows_no_link_beside_them() {
	use std::os::unix::fs::PermissionsExt;
	let host = tempfile::tempdir().unwrap();
	let config = format!("[profiles]\nlayers_dir = '{}/profile-layers'\n", host.path().display());
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\n", &config);
	let victim = host.path().join("victim");
	std::fs::create_dir_all(victim.join(".local/share/Steam/steamapps/common")).unwrap();
	let locked = std::fs::Permissions::from_mode(0o500);
	std::fs::set_permissions(&victim, locked.clone()).unwrap();
	let own = host.path().join("profile-layers/alex");
	std::fs::create_dir_all(own.join("layers")).unwrap();
	for name in ["none", "home", "layers/none"] {
		std::os::unix::fs::symlink(&victim, own.join(name)).unwrap();
	}
	let id = "0123456789abcdef0123456789abcdef";
	fixture.folder(&format!(
		"profiles/.pyroshine-emptied-alex-{id}/.local/share/Steam/steamapps/common/Own"
	));
	std::fs::create_dir_all(own.join(format!(".pyroshine-emptied-layers-{id}/games/steamapps/common/Own"))).unwrap();
	let left: usize = fixture
		.profiles
		.leftovers()
		.iter_mut()
		.map(|left| left.delete_inside().len())
		.sum();
	assert_eq!(left, 2);
	let mut removed = fixture.profiles.reset("alex", false).unwrap();
	assert_eq!(removed.delete_inside().len(), 2);
	removed.delete();
	assert_eq!(std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777, 0o500);
	std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_reset_does_not_move_manifests_without_an_end() {
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\n", "");
	let steamapps = fixture.folder("profiles/alex/.local/share/Steam/steamapps");
	for app in 0..steam_files::MOST_APPS + 10 {
		std::fs::write(steamapps.join(format!("appmanifest_{app}.acf")), "").unwrap();
	}
	fixture.profiles.reset("alex", false).unwrap().delete();
	assert_eq!(std::fs::read_dir(steamapps).unwrap().count(), steam_files::MOST_APPS);
}

/// On btrfs a program can make a folder in which its owner may not change anything, and which does
/// not move to another folder. One in the place of a shared game must not stop a reset.
#[test]
#[ignore = "needs MOONSHINE_TEST_BTRFS naming a folder on btrfs, and the btrfs program"]
fn read_only_subvolumes_go_and_stay_like_folders() {
	use std::os::fd::AsRawFd;
	use std::os::unix::fs::PermissionsExt;
	let place = std::env::var_os("MOONSHINE_TEST_BTRFS").expect("set MOONSHINE_TEST_BTRFS");
	let folder = tempfile::tempdir_in(place).unwrap();
	let fixture = fixture_in(folder, "[profiles.alex]\nname = 'Alex'\n", "");
	let btrfs = |arguments: &[&str], path: &Path| {
		let done = std::process::Command::new("btrfs").args(arguments).arg(path).output();
		assert!(done.unwrap().status.success(), "{arguments:?} {}", path.display());
	};
	let read_only = |path: &Path| {
		btrfs(&["subvolume", "create"], path);
		std::fs::create_dir(path.join("folder")).unwrap();
		std::fs::write(path.join("folder/save"), "x").unwrap();
		let done = std::process::Command::new("btrfs")
			.args(["property", "set", "-ts"])
			.arg(path)
			.args(["ro", "true"])
			.output();
		assert!(done.unwrap().status.success());
		assert!(std::fs::write(path.join("new"), "x").is_err(), "it is read-only");
	};
	for remove_games in [false, true] {
		let common = with_shared_game(&fixture);
		let steamapps = common.parent().unwrap().to_path_buf();
		std::fs::rename(&steamapps, steamapps.with_file_name("aside")).unwrap();
		std::fs::create_dir_all(&common).unwrap();
		for path in [
			common.join("Shared"),
			common.join("Another"),
			fixture.profiles.home("alex").join("saves"),
		] {
			read_only(&path);
		}
		fixture.profiles.reset("alex", remove_games).unwrap().delete();
		assert!(!common.join("Shared").exists());
		assert_eq!(common.join("Another/folder/save").exists(), !remove_games);
		let left = std::fs::read_dir(fixture.folder("profiles")).unwrap();
		assert_eq!(left.count(), 1, "nothing is left beside the home");
	}

	// Nothing moves out of a subvolume. What should go is deleted in it, and what stays in there does.
	let common = with_shared_game(&fixture);
	std::fs::remove_dir_all(&common).unwrap();
	btrfs(&["subvolume", "create"], &common);
	let record = fixture.profiles.sync_record("alex");
	let games = std::fs::read_to_string(&record).unwrap() + "'Shared/Inner' = { app = 2, shared = false }\n";
	std::fs::write(record, games).unwrap();
	for file in ["Own/game", "Shared/save", "Shared/Inner/game"] {
		std::fs::create_dir_all(common.join(file).parent().unwrap()).unwrap();
		std::fs::write(common.join(file), "x").unwrap();
	}
	let mut removed = fixture.profiles.reset("alex", false).unwrap();
	let count = || std::fs::read_dir(&common).unwrap().count();
	assert_eq!(count(), 3, "nobody waited for the files to be deleted");
	assert_eq!(removed.delete_inside(), Vec::<String>::new());
	assert_eq!(count(), 2);
	let left = walkdir::WalkDir::new(&common)
		.min_depth(1)
		.sort_by_file_name()
		.into_iter();
	let left: Vec<_> = left
		.map(|entry| {
			entry
				.unwrap()
				.path()
				.strip_prefix(&common)
				.unwrap()
				.display()
				.to_string()
		})
		.collect();
	assert_eq!(left, ["Own", "Own/game", "Shared", "Shared/Inner", "Shared/Inner/game"]);
	removed.delete();
	fixture.profiles.reset("alex", true).unwrap().delete();

	// One that its owner cannot even open: it cannot be deleted, but is nobody's game.
	let common = with_shared_game(&fixture);
	let shared = common.join("Shared");
	btrfs(&["subvolume", "create"], &shared);
	let open = std::fs::File::open(&shared).unwrap();
	std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o000)).unwrap();
	let set_flags = |flags: u64| {
		// SAFETY: `BTRFS_IOC_SUBVOL_SETFLAGS` with a valid descriptor and the 8 bytes that it reads.
		let done = unsafe { libc::ioctl(open.as_raw_fd(), 0x4008_941a_u32 as _, &raw const flags) };
		assert_eq!(done, 0);
	};
	set_flags(2);
	for _ in 0..2 {
		let mut removed = fixture.profiles.reset("alex", false).unwrap();
		let left = removed.delete_inside();
		assert!(
			matches!(&left[..], [left] if left.contains("An administrator")),
			"{left:?}"
		);
		removed.delete();
		assert!(!shared.exists() && common.join("Own/game").exists());
		assert_eq!(std::fs::read_dir(fixture.folder("profiles")).unwrap().count(), 1);
		assert_eq!(std::fs::read_dir(&common).unwrap().count(), 2, "it, and the game");
	}
	set_flags(0);
	open.set_permissions(std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_profile_in_use_is_not_deleted_by_accident() {
	let fixture = fixture(
		"[client_metadata.a]\nlabel = 'TV'\n",
		"[[application]]\ntitle = 'Family'\ncommand = ['steam']\nprofile = 'family'\n",
	);
	fixture.profiles.create(named("Alex")).unwrap();
	let other = fixture.folder("profile-layers/alex/other");
	fixture.folder("profile-layers/alex/layers");
	fixture.folder("profiles/alex/.config");
	let limited = ClientSettings {
		profile_choices: vec!["alex".into(), HOST_PROFILE.into()],
		desktop_mode: false,
		night_mode: Some(true),
		..uses("alex")
	};
	fixture.state.set_client_settings("a", &limited).unwrap();
	fixture.state.set_client_settings("b", &uses("sam")).unwrap();

	let refused = fixture.profiles.remove("alex", false).unwrap_err();
	assert_eq!(refused.to_string(), "TV still uses this profile.");
	let refused = fixture.profiles.remove("family", true).unwrap_err();
	assert!(matches!(refused, ProfileError::UsedByConfiguration(_)), "{refused}");
	assert!(matches!(
		fixture.profiles.remove("nobody", true),
		Err(ProfileError::Unknown(_))
	));
	assert!(fixture.profiles.home("alex").exists());

	let removed = fixture.profiles.remove("alex", true).unwrap();
	assert_eq!(fixture.ids(), ["family", "sam"], "gone before its files are");
	assert!(!fixture.profiles.leftovers().is_empty());
	removed.delete();
	assert!(fixture.profiles.leftovers().is_empty());
	assert!(other.exists(), "not a profile's file");
	let expected = ClientSettings {
		profile: None,
		profile_choices: vec![HOST_PROFILE.into()],
		..limited
	};
	assert_eq!(fixture.state.client_settings("a").unwrap(), expected);
	assert_eq!(fixture.state.client_settings("b").unwrap(), uses("sam"));
	assert!(!fixture.text().contains("alex"));
	fixture.profiles.remove("sam", true).unwrap().delete();
	let left = fixture.state.client_settings("b").unwrap();
	assert_eq!(
		left,
		ClientSettings::default(),
		"without its last profile it has the Main profile"
	);
}

#[test]
fn a_linked_home_is_a_profile_whose_files_are_left_alone() {
	let fixture = fixture("", "");
	let elsewhere = fixture.folder("elsewhere");
	std::fs::write(elsewhere.join("save"), "x").unwrap();
	fixture.folder("profiles");
	std::os::unix::fs::symlink(&elsewhere, fixture.profiles.home("alex")).unwrap();
	assert_eq!(fixture.ids(), ["alex"]);
	let (home, games) = fixture.profiles.measure("alex", &|| false).unwrap();
	assert!(home > 0 && games == 0, "{home} {games}");
	assert!(matches!(
		fixture.profiles.reset("alex", true),
		Err(ProfileError::Linked(_))
	));
	assert!(matches!(
		fixture.profiles.remove("alex", true),
		Err(ProfileError::Linked(_))
	));
	assert!(elsewhere.join("save").exists());
}

#[test]
fn sizes_tell_the_home_from_the_games() {
	let fixture = fixture("", "");
	std::fs::write(fixture.folder("profiles/alex/.config").join("save"), vec![1; 10_000]).unwrap();
	let common = fixture.folder("profiles/alex/.local/share/Steam/steamapps/common");
	std::fs::write(common.join("game"), vec![1; 100_000]).unwrap();
	// What a reset deletes counts as the home's, wherever it is.
	let saves = fixture.folder("profile-layers/alex/layers/games-1/steamapps/compatdata");
	std::fs::write(saves.join("save"), vec![1; 50_000]).unwrap();
	let (home, games) = fixture.profiles.measure("alex", &|| false).unwrap();
	assert!((60_000..100_000).contains(&home) && games >= 100_000, "{home} {games}");

	// Whether a manifest names a game, or can be read, makes no difference; that it is a shared
	// one does, but for a game of the profile's own in its folder.
	let library = fixture.folder("profile-layers/alex/layers/games-1/steamapps/common");
	let steamapps = common.parent().unwrap();
	std::fs::write(steamapps.join("appmanifest_900.acf"), "").unwrap();
	for (path, size) in [("Unknown", 200_000), ("Shared", 400_000), ("Shared/Own", 800_000)] {
		std::fs::create_dir_all(common.join(path)).unwrap();
		std::fs::write(common.join(path).join("data"), vec![1; size]).unwrap();
	}
	std::fs::write(library.join("data"), vec![1; 1_600_000]).unwrap();
	let host = dirs::home_dir().unwrap().join(".local/share/Steam");
	let record = format!(
		"[folders.'{}']\nShared = {{ app = 1, shared = true }}\n'Shared/Own' = {{ app = 2, shared = false }}\n",
		host.display()
	);
	std::fs::write(fixture.profiles.sync_record("alex"), record).unwrap();
	let sizes = fixture.profiles.measure("alex", &|| false).unwrap();
	let (more_home, more_games) = (sizes.0 - home, sizes.1 - games);
	assert!((390_000..450_000).contains(&more_home), "{more_home}");
	assert!((2_600_000..2_700_000).contains(&more_games), "{more_games}");
	fixture.profiles.reset("alex", false).unwrap().delete();
	assert_eq!(fixture.profiles.measure("alex", &|| false).unwrap(), (0, sizes.1));
	assert_eq!(fixture.profiles.measure("alex", &|| true), None);
}

#[test]
fn layers_go_where_the_configuration_says() {
	let fixture = fixture("", "[profiles]\nlayers_dir = '/srv/layers'\n");
	assert_eq!(fixture.profiles.layers("alex"), Path::new("/srv/layers/alex/layers"));
	assert_eq!(
		fixture.profiles.sync_record("alex"),
		Path::new("/srv/layers/alex/shared.toml")
	);
}

#[test]
fn the_reason_that_games_cannot_be_shared_is_for_everybody() {
	for obstacle in [
		Obstacle::Folder,
		Obstacle::FileSystem,
		Obstacle::Permission,
		Obstacle::Kernel,
		Obstacle::Other,
	] {
		for own in [true, false] {
			let text = explain(obstacle, Path::new("/srv/games"), own);
			assert!(text.starts_with("Profiles cannot use the games"), "{text}");
			for word in ["overlay", "layer", "mount", "namespace", "kernel", "sandbox"] {
				assert!(!text.to_lowercase().contains(word), "{word}: {text}");
			}
		}
	}
	// What was tried is not named, but the folder that is wrong is.
	let folder = tempfile::tempdir().unwrap();
	let file = folder.path().join("file");
	std::fs::write(&file, "").unwrap();
	let reason = try_layers(folder.path(), &file.join("changed")).unwrap_err();
	assert!(reason.contains("the folder for changed games"), "{reason}");
	assert!(reason.contains(&file.join("changed").display().to_string()), "{reason}");
	assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
}

#[test]
fn the_health_check_tries_layers_only_for_a_profile_with_shared_games() {
	let config = ProfilesConfig::default();
	for (state, tried) in [
		("", false),
		("[profiles.alex]\nname = 'Alex'\n", false),
		("[profiles.alex]\nshared_games = 'none'\n", false),
		(
			"[profiles.alex]\nshared_games = 'none'\n[profiles.sam]\nshared_games = [10]\n",
			true,
		),
	] {
		let fixture = fixture(state, "");
		assert_eq!(check_layers(fixture.state.path(), &config).is_some(), tried, "{state}");
	}
	assert!(check_layers(Path::new("/missing/state.toml"), &config).is_none());
}

/// Where the layers are not in the home folder, a program that sees the whole disk can put a link
/// in the place of the profile's folder, or of the one in it.
#[test]
fn what_links_in_the_place_of_layers_lead_to_stays() {
	let host = tempfile::tempdir().unwrap();
	let files = [
		"layers/games/save",
		"layers/changes.toml",
		"shared.toml",
		"layers/.pyroshine-removed-x/file",
	];
	let fixture = fixture(
		"",
		&format!("[profiles]\nlayers_dir = '{}/profile-layers'\n", host.path().display()),
	);
	let victim = host.path().join("victim");
	for file in files {
		let file = victim.join(file);
		std::fs::create_dir_all(file.parent().unwrap()).unwrap();
		std::fs::write(file, "the host's").unwrap();
	}
	let untouched = || files.iter().all(|file| victim.join(file).exists());
	let own = host.path().join("profile-layers/alex");
	for link in [own.clone(), own.join("layers")] {
		let target = if link == own {
			victim.clone()
		} else {
			victim.join("layers")
		};
		fixture.profiles.create(named("Alex")).unwrap();
		let save = fixture.folder("profiles/alex").join("save");
		std::fs::write(&save, "x").unwrap();
		std::fs::create_dir_all(link.parent().unwrap()).unwrap();
		std::os::unix::fs::symlink(&target, &link).unwrap();

		for remove_games in [false, true] {
			let refused = fixture.profiles.reset("alex", remove_games);
			assert!(matches!(refused, Err(ProfileError::Linked(found)) if found == link));
		}
		assert!(save.exists(), "nothing happens halfway");
		assert_eq!(fixture.profiles.measure("alex", &|| false).unwrap().1, 0);
		for removed in fixture.profiles.leftovers() {
			removed.delete();
		}
		assert!(untouched());

		// The profile can go, with the link.
		fixture.profiles.remove("alex", true).unwrap().delete();
		assert!(untouched());
		assert!(!link.is_symlink() && !save.exists() && !own.exists());
		assert_eq!(fixture.profiles.get("alex").unwrap(), None);
	}
}

fn pin(text: &str) -> pin::Pin {
	pin::Pin::parse(text).unwrap()
}

#[test]
fn a_pin_is_asked_for_tried_and_taken_away() {
	use pin::Tried;
	let fixture = fixture("", "");
	fixture.profiles.create(named("Alex")).unwrap();
	let profiles = &fixture.profiles;
	assert!(!profiles.has_pin(Some("alex")) && !profiles.has_pin(None));
	assert_eq!(profiles.try_pin(Some("alex"), None).unwrap(), Tried::Open);
	assert_eq!(profiles.try_pin(Some("alex"), Some(pin("1234"))).unwrap(), Tried::Open);

	let stored = || Some(pin::stored(pin("1234")).unwrap());
	assert!(profiles.set_pin(Some("alex"), stored()).unwrap());
	assert!(profiles.set_pin(None, stored()).unwrap());
	for profile in [Some("alex"), None] {
		assert!(profiles.has_pin(profile));
		assert_eq!(profiles.try_pin(profile, None).unwrap(), Tried::Needed);
		assert_eq!(
			profiles.try_pin(profile, Some(pin("4321"))).unwrap(),
			Tried::Wrong(None)
		);
		assert_eq!(profiles.try_pin(profile, Some(pin("1234"))).unwrap(), Tried::Right);
	}
	let text = fixture.text();
	// No value of the file is the PIN. Its digits in a row may be part of the random salt or of the hash.
	let has_pin = text
		.split(|c: char| !c.is_ascii_alphanumeric())
		.any(|value| value == "1234");
	assert!(text.contains("pbkdf2-sha256$") && !has_pin, "{text}");

	// A change of its settings keeps it, and so does a restart.
	let settings = profiles.get("alex").unwrap().unwrap().settings;
	profiles.change("alex", settings).unwrap();
	let again = Profiles::open(
		&PersistentState::load(fixture.state.path().to_path_buf()).unwrap(),
		&Config::default(),
	);
	assert!(again.has_pin(Some("alex")) && again.has_pin(None));

	assert!(profiles.set_pin(Some("alex"), None).unwrap());
	assert!(!profiles.set_pin(Some("alex"), None).unwrap(), "nothing changed");
	assert!(!profiles.has_pin(Some("alex")) && profiles.has_pin(None));
	assert!(!fixture.text().contains("[profiles.alex]\npin"));

	let refused = profiles.set_pin(Some("alex"), Some("1234".into()));
	assert!(
		matches!(refused, Err(ProfileError::Invalid(_))),
		"never the digits themselves"
	);
	assert!(matches!(
		profiles.set_pin(Some("robin"), stored()),
		Err(ProfileError::Unknown(_))
	));
}

/// Without another profile, nothing shows the Main profile, so nothing could take its PIN away.
#[test]
fn the_main_profiles_pin_counts_only_while_there_are_other_profiles() {
	let fixture = fixture("", "");
	let stored = || Some(pin::stored(pin("1234")).unwrap());
	let refused = fixture.profiles.set_pin(None, stored());
	assert!(matches!(refused, Err(ProfileError::Invalid(_))));
	fixture.profiles.create(named("Alex")).unwrap();
	fixture.profiles.set_pin(None, stored()).unwrap();
	assert!(fixture.profiles.has_pin(None));
	fixture.profiles.remove("alex", false).unwrap().delete();
	assert!(!fixture.profiles.has_pin(None));
	assert_eq!(fixture.profiles.try_pin(None, None).unwrap(), pin::Tried::Open);
	// Nobody would remember it when there is a profile again, maybe months later.
	fixture.profiles.create(named("Sam")).unwrap();
	assert!(!fixture.profiles.has_pin(None), "it went with the last profile");
	assert_eq!(fixture.state.main_profile_pin().unwrap(), None);
}

/// A profile may have no record: only a folder, the configuration or a client names it.
#[test]
fn the_main_profiles_pin_stays_while_a_profile_without_a_record_does() {
	let fixture = fixture("", "");
	std::fs::create_dir_all(fixture.profiles.home("robin")).unwrap();
	fixture.profiles.create(named("Alex")).unwrap();
	let stored = pin::stored(pin("1234")).unwrap();
	fixture.profiles.set_pin(None, Some(stored)).unwrap();
	fixture.profiles.remove("alex", false).unwrap().delete();
	assert!(fixture.profiles.has_pin(None));
	fixture.profiles.remove("robin", false).unwrap().delete();
	assert_eq!(fixture.state.main_profile_pin().unwrap(), None);
}

/// A PIN that cannot be read opens nothing: the profile stays closed until the operator sets it again.
#[test]
fn a_damaged_pin_matches_nothing_and_a_new_id_with_a_pin_is_a_new_profile() {
	let fixture = fixture(
		"main_profile_pin = ''\n[profiles.alex]\nname = 'Alex'\npin = 'abc'\n[profiles.robin]\npin = 7\n",
		"",
	);
	for profile in [Some("alex"), Some("robin"), None] {
		assert!(fixture.profiles.has_pin(profile));
		let tried = fixture.profiles.try_pin(profile, Some(pin("1234"))).unwrap();
		assert_eq!(tried, pin::Tried::Wrong(None), "{profile:?}");
	}
	// Only a client names it so far.
	fixture.state.set_client_settings("a", &uses("sam")).unwrap();
	let stored = pin::stored(pin("1234")).unwrap();
	fixture.profiles.set_pin(Some("sam"), Some(stored)).unwrap();
	assert!(fixture.profiles.record_for_launch("sam").unwrap().is_kept_apart());
}

/// Its launch is refused, but nobody loses the trust of the PC.
#[test]
fn a_use_that_cannot_be_noted_on_a_full_disk_locks_nobody_out() {
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\nempties_itself = true\n", "");
	crate::durable::set_disk_full(true);
	let noted = fixture.profiles.note_use("alex");
	crate::durable::set_disk_full(false);
	assert!(noted.is_err());
	assert!(fixture.state.has_paired_cert("a".into()).unwrap());
	assert!(fixture.profiles.to_empty().unwrap().is_empty());
	assert!(fixture.state.revoke("b").unwrap());
}

/// After a power cut, files that are back in their place must not belong to a profile that counts as
/// emptied, or to one that has no record any more.
#[test]
fn the_state_changes_only_after_the_renames_are_on_the_disk() {
	let folder = tempfile::tempdir().unwrap();
	// As on another disk: the home and the layers are in folders of their own.
	let config = format!("[profiles]\nlayers_dir = {:?}\n", folder.path());
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\nempties_itself = true\n", &config);
	let write = || {
		let folders = [fixture.profiles.home("alex"), fixture.profiles.layers("alex")];
		folders.map(|folder| {
			std::fs::create_dir_all(&folder).unwrap();
			std::fs::write(folder.join("save"), "x").unwrap();
			folder.join("save")
		})
	};
	fixture.profiles.note_use("alex").unwrap();
	let before = fixture.text();
	for synced in [0, 1] {
		write();
		crate::durable::fail_after("dir_sync", synced, libc::EIO);
		let emptied = fixture.profiles.empty_after_use("alex");
		assert!(
			matches!(emptied, Err(ProfileError::Files { .. })),
			"{synced}: {emptied:?}"
		);
		assert_eq!(fixture.text(), before, "it is still to be emptied");
		write();
		crate::durable::fail_after("dir_sync", synced, libc::EIO);
		let removed = fixture.profiles.remove("alex", false);
		assert!(
			matches!(removed, Err(ProfileError::Files { .. })),
			"{synced}: {removed:?}"
		);
		assert_eq!(fixture.text(), before, "it is still there");
	}
	assert!(fixture.state.has_paired_cert("a".into()).unwrap());
	let files = write();
	fixture.profiles.empty_after_use("alex").unwrap().unwrap().delete();
	assert!(fixture.profiles.to_empty().unwrap().is_empty());
	assert_eq!(files.map(|file| file.exists()), [false, false]);
	fixture.profiles.remove("alex", false).unwrap().delete();
	assert!(fixture.ids().is_empty());
}

/// Steam's own list of libraries is all that tells of a second one in the home.
#[test]
fn a_reset_that_cannot_read_the_list_of_libraries_deletes_nothing() {
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\n", "");
	let host = dirs::home_dir().unwrap();
	let steamapps = fixture.folder("profiles/alex/.local/share/Steam/steamapps");
	let list = steamapps.join("libraryfolders.vdf");
	let game = fixture
		.folder("profiles/alex/Games/steamapps/common/Harbor")
		.join("game");
	let save = fixture.folder("profiles/alex/.config").join("save");
	let whole = format!(
		"\"libraryfolders\"\n{{\n\"0\"\n{{\n\"path\" \"{}\"\n}}\n}}\n",
		host.join("Games").display()
	);
	let make = |content: &[u8]| {
		std::fs::create_dir_all(steamapps.parent().unwrap()).unwrap();
		std::fs::create_dir_all(&steamapps).unwrap();
		std::fs::create_dir_all(save.parent().unwrap()).unwrap();
		std::fs::write(&list, content).unwrap();
		for file in [&game, &save] {
			std::fs::write(file, "x").unwrap();
		}
	};
	let zeros = vec![0; whole.len()];
	for damaged in [&b""[..], &whole.as_bytes()[..whole.len() - 4], &zeros, b"\xff\xfe"] {
		make(damaged);
		let refused = fixture.profiles.reset("alex", false).unwrap_err().to_string();
		assert!(refused.contains(list.to_str().unwrap()), "{refused}");
		assert!(refused.contains("together with the games"), "{refused}");
		assert!(
			game.exists() && save.exists() && list.exists(),
			"nothing happens halfway"
		);
		assert_eq!(std::fs::read_dir(fixture.folder("profiles")).unwrap().count(), 1);
	}
	fixture.profiles.reset("alex", true).unwrap().delete();
	assert!(!game.exists() && !save.exists());

	// One in a folder that a program locked can be read, and keeps the games.
	use std::os::unix::fs::PermissionsExt;
	std::fs::create_dir_all(game.parent().unwrap()).unwrap();
	make(whole.as_bytes());
	std::fs::set_permissions(&steamapps, std::fs::Permissions::from_mode(0o000)).unwrap();
	fixture.profiles.reset("alex", false).unwrap().delete();
	assert!(game.exists() && !save.exists());
}

#[test]
fn a_reset_keeps_the_games_in_layers_that_the_profile_locked() {
	use std::os::unix::fs::PermissionsExt;
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\n", "");
	fixture.folder("profiles/alex");
	let game = fixture.folder("profile-layers/alex/layers/games-1/steamapps/common/Harbor");
	let layers = fixture.profiles.layers("alex");
	std::fs::set_permissions(&layers, std::fs::Permissions::from_mode(0o000)).unwrap();
	fixture.profiles.reset("alex", false).unwrap().delete();
	assert!(game.exists());
}

/// The same for what an interrupted reset left.
#[test]
fn leftovers_whose_list_of_libraries_cannot_be_read_stay() {
	let fixture = fixture("[profiles.alex]\nname = 'Alex'\n", "");
	fixture.folder("profiles/alex");
	let old = "profiles/.pyroshine-emptied-alex-0123456789abcdef0123456789abcdef";
	let game = fixture.folder(&format!("{old}/Games/steamapps/common/Harbor"));
	let steamapps = fixture.folder(&format!("{old}/.local/share/Steam/steamapps"));
	std::fs::write(steamapps.join("libraryfolders.vdf"), "\"libraryfolders\" {").unwrap();
	fixture.profiles.leftovers().into_iter().for_each(Removed::delete);
	assert!(game.exists());
	std::fs::remove_dir_all(fixture.folder.path().join(old).join("Games")).unwrap();
	std::fs::write(steamapps.join("libraryfolders.vdf"), "\"libraryfolders\" { }").unwrap();
	fixture.profiles.leftovers().into_iter().for_each(Removed::delete);
	assert!(!fixture.folder.path().join(old).exists());
}

/// While a reset or delete runs, a program in another profile that sees the whole disk puts a link to
/// files of the host in the place of the profile's folder, or of the layers in it.
#[test]
fn what_replaces_a_profiles_folder_during_a_reset_is_never_followed() {
	const FILES: [&str; 3] = [
		"layers/games-1/steamapps/common/Harbor/game",
		"layers/save",
		"shared.toml",
	];
	const LEFT: &str = ".pyroshine-removed-layers-0123456789abcdef0123456789abcdef/save";
	let mut replaced = 0;
	for swapped in ["", "layers"] {
		for action in ["reset", "reset with the games", "delete"] {
			for moment in 0.. {
				let host = tempfile::tempdir().unwrap();
				let host = host.path();
				let config = format!("[profiles]\nlayers_dir = '{}/profile-layers'\n", host.display());
				let fixture = fixture("[profiles.alex]\nname = 'Alex'\n", &config);
				std::fs::write(fixture.folder("profiles/alex").join("save"), "x").unwrap();
				let (victim, own) = (host.join("victim"), host.join("profile-layers/alex"));
				for file in FILES.into_iter().chain([LEFT]) {
					for root in [&victim, &own] {
						std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
						std::fs::write(root.join(file), "x").unwrap();
					}
				}
				let asked = std::rc::Rc::new(std::cell::Cell::new(0));
				let other = {
					let (asked, victim, stolen) = (asked.clone(), victim.join(swapped), host.join("stolen"));
					let place: PathBuf = own.join(swapped).components().collect();
					move || {
						if asked.replace(asked.get() + 1) == moment && std::fs::rename(&place, &stolen).is_ok() {
							std::os::unix::fs::symlink(&victim, &place).unwrap();
						}
					}
				};
				files::tests::MEANWHILE.set(Some(Box::new(other)));
				let result = match action {
					"delete" => fixture.profiles.remove("alex", false),
					_ => fixture.profiles.reset("alex", action != "reset"),
				};
				files::tests::MEANWHILE.take();
				let why = format!("{swapped:?} {action} {moment}: {result:?}");
				if let Ok(removed) = result {
					removed.delete();
				}
				fixture.profiles.leftovers().into_iter().for_each(Removed::delete);
				for file in FILES.into_iter().chain([LEFT]) {
					assert!(victim.join(file).exists(), "{file} {why}");
				}
				replaced += usize::from(host.join("stolen").exists());
				if asked.get() <= moment {
					break;
				}
			}
		}
	}
	assert!(replaced > 10, "{replaced}");
}
