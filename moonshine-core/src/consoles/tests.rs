use moonshine_management::dto::HOST_CONSOLE;

use super::*;

struct Fixture {
	consoles: Consoles,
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
		consoles: Consoles::open(&state, &config),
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
		let consoles = self.consoles.list().unwrap();
		consoles.into_iter().map(|console| console.id).collect()
	}
}

fn named(name: &str) -> NewConsole {
	serde_json::from_value(serde_json::json!({ "name": name })).unwrap()
}

fn uses(console: &str) -> ClientSettings {
	let mut settings = ClientSettings::default();
	settings.assign(console, true);
	settings
}

#[test]
fn a_pc_without_consoles_has_none_and_writes_nothing() {
	let fixture = fixture("", "");
	let before = fixture.text();
	assert_eq!(fixture.ids(), Vec::<String>::new());
	assert_eq!(fixture.consoles.get("alex").unwrap(), None);
	assert!(fixture.consoles.leftovers().is_empty());
	assert_eq!(fixture.text(), before);
	assert!(!before.contains("console"), "{before}");
}

#[test]
fn profiles_are_consoles_that_work_as_before() {
	let fixture = fixture(
		"[client_settings.a]\nsteam_profile = 'sam'\n",
		"[[application]]\ntitle = 'Family'\ncommand = ['steam']\nprofile = 'family'\n",
	);
	let before = fixture.text();
	fixture.folder("profiles/alex");
	fixture.folder("profiles/.cache");
	std::fs::write(fixture.folder.path().join("profiles/file"), "").unwrap();
	// Named by a client or the configuration, they get their folder at the first launch.
	assert_eq!(fixture.ids(), ["alex", "family", "sam"]);
	let alex = fixture.consoles.get("alex").unwrap().unwrap();
	assert_eq!(alex, fixture.consoles.record("alex").unwrap());
	assert_eq!(
		(
			alex.settings.name.as_str(),
			alex.settings.view,
			&alex.settings.shared_games
		),
		("alex", ConsoleView::Whole, &SharedGames::None)
	);
	assert_eq!(fixture.text(), before);
	assert_eq!(
		fixture
			.consoles
			.home("alex")
			.strip_prefix(fixture.folder.path())
			.unwrap(),
		Path::new("profiles/alex")
	);

	// It gets a record with its first change.
	let mut settings = alex.settings;
	settings.name = "Alex".into();
	fixture.consoles.change("alex", settings.clone()).unwrap();
	let changed = fixture.consoles.get("alex").unwrap().unwrap();
	assert_eq!((&changed.settings, changed.created_at), (&settings, None));

	// It keeps what a profile sees of the PC until it is changed to what only consoles have.
	assert!(!changed.is_console());
	settings.view = ConsoleView::Short;
	assert!(fixture.consoles.change("alex", settings).unwrap().is_console());
	// The other two have no folder yet, so they are new.
	let family = fixture.consoles.get("family").unwrap().unwrap();
	assert!(fixture.consoles.change("family", family.settings).unwrap().is_console());
	let mut made = named("Robin");
	made.view = ConsoleView::Whole;
	assert!(fixture.consoles.create(made).unwrap().is_console());
}

/// The launch and the scanners find a home by its profile, not through the registry.
#[test]
fn homes_are_the_sandbox_profiles() {
	let state = PersistentState::isolated(crate::state::state_path().unwrap());
	let consoles = Consoles::open(&state, &Config::default());
	assert_eq!(
		consoles.home("alex"),
		crate::sandbox::profiles::profile_dir("alex").unwrap()
	);
}

#[test]
fn new_consoles_get_an_id_from_their_name() {
	let fixture = fixture("", "");
	let alex = fixture.consoles.create(named(" Alex ")).unwrap();
	assert_eq!((alex.id.as_str(), alex.settings.name.as_str()), ("alex", "Alex"));
	assert_eq!(
		(alex.settings.view, &alex.settings.shared_games),
		(ConsoleView::Short, &SharedGames::All)
	);
	assert!(alex.created_at.is_some());
	assert_eq!(fixture.consoles.get("alex").unwrap().unwrap(), alex);
	assert!(!fixture.consoles.home("alex").exists(), "its first launch makes it");

	assert!(matches!(
		fixture.consoles.create(named("ALEX")),
		Err(ConsoleError::NameTaken(_))
	));
	fixture.folder("profiles/Sam");
	fixture.folder("consoles/guest");
	for (name, id) in [
		("Sam!", "sam-2"),
		("Guest", "guest-2"),
		("Alex & Sam", "alex-sam"),
		("Zoë", "zo"),
		("日本", "console"),
		("東京", "console-2"),
		(&"x".repeat(40), &"x".repeat(32)),
	] {
		assert_eq!(fixture.consoles.create(named(name)).unwrap().id, id, "{name}");
	}
}

#[test]
fn unusable_settings_are_refused() {
	let fixture = fixture("", "");
	fixture.consoles.create(named("Alex")).unwrap();
	let sam = fixture.consoles.create(named("Sam")).unwrap();
	let with = |change: &dyn Fn(&mut ConsoleSettings)| {
		let mut settings = sam.settings.clone();
		change(&mut settings);
		fixture.consoles.change("sam", settings)
	};
	for name in ["", "  ", "a\nb", &"x".repeat(41)] {
		let refused = with(&|settings| settings.name = name.into());
		assert!(matches!(refused, Err(ConsoleError::Invalid(_))), "{name:?}");
	}
	for color in ["", "blue", "#fff", "#3f7fdg", "3f7fd0", "#3f7fd01"] {
		let refused = with(&|settings| settings.color = Some(color.into()));
		assert!(matches!(refused, Err(ConsoleError::Invalid(_))), "{color:?}");
	}
	let refused = with(&|settings| settings.shared_games = SharedGames::Only((0..=10_000).collect()));
	assert!(matches!(refused, Err(ConsoleError::Invalid(_))));
	assert!(matches!(
		with(&|settings| settings.name = "alex".into()),
		Err(ConsoleError::NameTaken(_))
	));
	assert!(matches!(
		fixture.consoles.change("nobody", sam.settings.clone()),
		Err(ConsoleError::Unknown(_))
	));
	assert_eq!(fixture.consoles.get("sam").unwrap().unwrap(), sam, "unchanged");

	let changed = with(&|settings| {
		settings.name = "SAM".into();
		settings.color = Some("#3F7FD0".into());
		settings.shared_games = SharedGames::Only(vec![20, 10, 20]);
	})
	.unwrap();
	assert_eq!(changed.settings.color.as_deref(), Some("#3f7fd0"));
	assert_eq!(changed.settings.shared_games, SharedGames::Only(vec![10, 20]));
	assert_eq!(fixture.consoles.get("sam").unwrap().unwrap(), changed);
	let cleared = with(&|settings| settings.color = None).unwrap();
	assert_eq!(cleared.settings.color, None);
	assert_eq!(fixture.consoles.get("sam").unwrap().unwrap(), cleared);
}

#[test]
fn a_record_keeps_what_this_version_does_not_know() {
	let fixture = fixture(
		"[consoles.alex]\nname = 'Alex'\nview = 'sideways'\nshared_games = [10]\ncreated_at = 5\npin = '1234'\n",
		"",
	);
	let alex = fixture.consoles.get("alex").unwrap().unwrap();
	assert_eq!(alex.settings.view, ConsoleView::Whole, "as if it were missing");
	assert_eq!(alex.settings.shared_games, SharedGames::Only(vec![10]));
	assert_eq!(alex.created_at, Some(5));
	fixture.consoles.change("alex", alex.settings).unwrap();
	let record = fixture.state.console("alex").unwrap().unwrap();
	assert_eq!(record["pin"].as_str(), Some("1234"));
	assert_eq!(record["created_at"].as_integer(), Some(5));
	assert_eq!(record["shared_games"], toml::Value::Array(vec![10.into()]));
	let restarted = PersistentState::load(fixture.state.path().to_path_buf()).unwrap();
	assert_eq!(restarted.console("alex").unwrap(), Some(record));
}

/// Consoles that do not empty themselves are recorded, in the state file and its copy, as before that
/// could be set.
#[test]
fn only_a_console_that_empties_itself_has_a_word_about_it() {
	let fixture = fixture(
		"[consoles.alex]\nname = 'Alex'\nview = 'short'\nshared_games = 'all'\ncreated_at = 5\n",
		"",
	);
	let texts = || {
		let copy = fixture.state.path().with_file_name("consoles.toml");
		(fixture.text(), std::fs::read_to_string(copy).unwrap())
	};
	let mut settings = fixture.consoles.record("alex").unwrap().settings;
	settings.color = Some("#3f7fd0".into());
	fixture.consoles.change("alex", settings.clone()).unwrap();
	let record = "[consoles.alex]\ncolor = \"#3f7fd0\"\ncreated_at = 5\nname = \"Alex\"\nshared_games = \"all\"\n\
	              view = \"short\"\n";
	let before = texts();
	assert!(before.0.contains(record) && before.1.ends_with(record), "{before:?}");
	assert!(fixture.consoles.to_empty().unwrap().is_empty());

	settings.empties_itself = true;
	let changed = fixture.consoles.change("alex", settings.clone()).unwrap();
	assert!(changed.settings.empties_itself);
	assert_eq!(fixture.consoles.get("alex").unwrap().unwrap(), changed);
	assert!(
		fixture.consoles.to_empty().unwrap().is_empty(),
		"what is in it stays until it is used"
	);
	fixture.consoles.note_use("alex").unwrap();
	assert_eq!(fixture.consoles.to_empty().unwrap(), ["alex"]);

	// Other changes keep that in mind. Turning it off keeps the files, also later.
	settings.name = "Guest".into();
	fixture.consoles.change("alex", settings.clone()).unwrap();
	assert_eq!(fixture.consoles.to_empty().unwrap(), ["alex"]);
	settings.name = "Alex".into();
	settings.empties_itself = false;
	fixture.consoles.change("alex", settings.clone()).unwrap();
	assert_eq!(texts(), before);
	settings.empties_itself = true;
	fixture.consoles.change("alex", settings).unwrap();
	assert!(fixture.consoles.to_empty().unwrap().is_empty());
}

#[test]
fn a_console_that_empties_itself_still_does_after_an_older_version_ran() {
	let fixture = fixture("[consoles.alex]\nname = 'Alex'\nempties_itself = true\n", "");
	fixture.consoles.note_use("alex").unwrap();
	let mut state: toml::Table = fixture.text().parse().unwrap();
	for name in ["consoles", "consoles_saved"] {
		state.remove(name).unwrap();
	}
	std::fs::write(fixture.state.path(), state.to_string()).unwrap();
	let state = PersistentState::load(fixture.state.path().to_path_buf()).unwrap();
	let consoles = Consoles::open(&state, &Config::default());
	assert!(consoles.record("alex").unwrap().settings.empties_itself);
	assert_eq!(consoles.to_empty().unwrap(), ["alex"]);
}

/// What a visitor leaves elsewhere on the PC, no reset takes away.
#[test]
fn a_console_that_empties_itself_sees_only_its_own_files() {
	let fixture = fixture("", "");
	let mut new = named("Guest");
	new.empties_itself = true;
	new.view = ConsoleView::Whole;
	let refused = |result: Result<ConsoleRecord, ConsoleError>| match result {
		Err(ConsoleError::Invalid(reason)) => assert!(reason.contains("only its own files"), "{reason}"),
		other => panic!("{other:?}"),
	};
	refused(fixture.consoles.create(new.clone()));
	new.view = ConsoleView::Short;
	let guest = fixture.consoles.create(new).unwrap();
	let mut whole = guest.settings.clone();
	whole.view = ConsoleView::Whole;
	refused(fixture.consoles.change("guest", whole.clone()));
	let restored = fixture.consoles.restore("guest", &whole, None);
	assert!(matches!(restored, Err(ConsoleError::Invalid(_))));
	assert_eq!(fixture.consoles.get("guest").unwrap().unwrap(), guest);
	whole.empties_itself = false;
	fixture.consoles.change("guest", whole).unwrap();

	// A record that somebody wrote by hand.
	let by_hand = "empties_itself = true\nview = 'whole'".parse().unwrap();
	assert_eq!(read("guest", Some(&by_hand)).settings.view, ConsoleView::Short);
}

/// What it does is a reset with the games, and nothing where there was no use.
#[test]
fn a_used_console_is_emptied_once_with_its_games() {
	let fixture = fixture(
		"[consoles.alex]\nempties_itself = true\n[consoles.sam]\nto_empty = true\n",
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
		assert!(fixture.consoles.empty_after_use(id).unwrap().is_none(), "{id}");
	}
	fixture.consoles.note_use("alex").unwrap();
	fixture.consoles.empty_after_use("alex").unwrap().unwrap().delete();
	assert_eq!([&save, &game, &other].map(|path| path.exists()), [false, false, true]);
	assert!(fixture.consoles.empty_after_use("alex").unwrap().is_none());
	let settings = fixture.consoles.record("alex").unwrap().settings;
	assert!(settings.empties_itself, "also after the next use");
}

#[test]
fn a_console_is_given_to_clients_and_taken_from_the_others() {
	let fixture = fixture("", "");
	for name in ["Alex", "Sam"] {
		fixture.consoles.create(named(name)).unwrap();
	}
	let assigned = || ["a", "b"].map(|client| fixture.state.client_settings(client).unwrap().console_choices);
	let set = |id: &str, clients: &[&str]| {
		let clients = clients.iter().map(|client| client.to_string()).collect();
		fixture.consoles.set_clients(id, &clients)
	};
	let none = Vec::<String>::new;
	assert!(set("alex", &["a", "b"]).unwrap());
	assert_eq!(assigned(), [["alex"], ["alex"]]);
	assert!(!set("alex", &["b", "a"]).unwrap(), "no change");
	assert!(set("sam", &["b"]).unwrap());
	assert!(set("alex", &["a"]).unwrap());
	assert_eq!(assigned(), [["alex"], ["sam"]]);
	assert!(set(HOST_CONSOLE, &["a"]).unwrap());
	assert_eq!(
		assigned(),
		[vec!["alex".to_string(), HOST_CONSOLE.into()], vec!["sam".into()]]
	);
	assert!(set("alex", &[]).unwrap());
	assert!(set("sam", &[]).unwrap());
	assert_eq!(assigned(), [vec![HOST_CONSOLE.to_string()], none()]);

	assert!(matches!(set("nobody", &["a"]), Err(ConsoleError::Unknown(_))));
	let unknown = set("alex", &["b", "stranger"]).unwrap_err();
	assert!(matches!(unknown, ConsoleError::State(StateError::UnknownClient)));
	let many = ClientSettings {
		console_choices: (0..32).map(|index| format!("c{index}")).collect(),
		..Default::default()
	};
	fixture.state.set_client_settings("a", &many).unwrap();
	let refused = set("alex", &["a", "b"]).unwrap_err();
	assert!(matches!(refused, ConsoleError::State(StateError::Settings(_))));
	assert_eq!(assigned()[1], none(), "all or nothing");
}

#[test]
fn clients_get_only_consoles_that_exist() {
	let fixture = fixture("", "");
	fixture.consoles.create(named("Alex")).unwrap();
	let check = |new: &ClientSettings, current: &ClientSettings| fixture.consoles.check_client_settings(new, current);
	let host = ClientSettings::default();
	check(&host, &host).unwrap();
	check(&uses("alex"), &host).unwrap();
	let nothing: ClientSettings = toml::from_str("console_only = true").unwrap();
	check(&nothing, &host).unwrap();
	let choices = |ids: &[&str]| ClientSettings {
		console_choices: ids.iter().map(|id| id.to_string()).collect(),
		..Default::default()
	};
	check(&choices(&["alex", HOST_CONSOLE]), &host).unwrap();
	for unknown in [uses("Alex"), uses("nobody"), choices(&["alex", "nobody"])] {
		assert!(matches!(check(&unknown, &host), Err(ConsoleError::Unknown(_))));
	}
	// One that is gone does not keep the other settings from changing.
	let mut current = choices(&["gone"]);
	let new = ClientSettings {
		night_mode: Some(true),
		..current.clone()
	};
	check(&new, &current).unwrap();
	current.console_choices.clear();
	assert!(check(&new, &current).is_err());
}

#[test]
fn a_reset_empties_the_home_and_keeps_the_games_unless_told() {
	let fixture = fixture("", "");
	fixture.consoles.create(named("Alex")).unwrap();
	fixture.consoles.reset("alex", false).unwrap().delete();
	assert!(!fixture.consoles.home("alex").exists(), "there was nothing to empty");

	let save = fixture.folder("profiles/alex/.config").join("save");
	let game = fixture
		.folder("profiles/alex/.local/share/Steam/steamapps/common")
		.join("game");
	// In a shared library outside the home: a game that the console installed, and a save.
	let library = "consoles/alex/layers/games-1/steamapps";
	let layer = fixture.folder(&format!("{library}/common/Harbor")).join("game");
	let manifest = "\"AppState\" { \"installdir\" \"Harbor\" \"StateFlags\" \"4\" }";
	std::fs::write(fixture.folder(library).join("appmanifest_30.acf"), manifest).unwrap();
	let other_save = fixture.folder(&format!("{library}/compatdata/30")).join("save");
	let sync = fixture.consoles.sync_record("alex");
	let write = || [&save, &other_save, &game, &layer, &sync].map(|path| std::fs::write(path, "x").unwrap());
	write();
	fixture.consoles.reset("alex", false).unwrap().delete();
	assert_eq!(
		[&save, &other_save, &game, &layer, &sync].map(|path| path.exists()),
		[false, false, true, true, true]
	);

	fixture.consoles.reset("alex", true).unwrap().delete();
	assert_eq!([&save, &game, &layer, &sync].map(|path| path.exists()), [false; 4]);
	assert!(fixture.consoles.home("alex").is_dir());
	assert!(!fixture.folder.path().join("consoles/alex").exists());
	assert!(fixture.consoles.get("alex").unwrap().is_some());
	assert!(matches!(
		fixture.consoles.reset("nobody", false),
		Err(ConsoleError::Unknown(_))
	));
}

/// A shared game's folder that is the console's, in its library in the home.
fn with_shared_game(fixture: &Fixture) -> PathBuf {
	let host = dirs::home_dir().unwrap().join(".local/share/Steam");
	let record = format!(
		"[folders.'{}']\nShared = {{ app = 1, shared = true }}\n",
		host.display()
	);
	fixture.folder("consoles/alex/layers");
	std::fs::write(fixture.consoles.sync_record("alex"), record).unwrap();
	let common = fixture.folder("profiles/alex/.local/share/Steam/steamapps/common");
	std::fs::create_dir_all(common.join("Own")).unwrap();
	std::fs::write(common.join("Own/game"), "x").unwrap();
	common
}

/// The folders that a program took its own rights to away are no hiding place, and the console has
/// them back.
#[test]
fn a_reset_looks_into_folders_that_the_console_locked() {
	use std::os::unix::fs::PermissionsExt;
	let fixture = fixture("[consoles.alex]\nname = 'Alex'\n", "");
	for locked in ["steamapps/common", "steamapps", "", "../../.."] {
		let common = with_shared_game(&fixture);
		std::fs::create_dir_all(common.join("Shared")).unwrap();
		std::fs::write(common.join("Shared/save"), "x").unwrap();
		let path = common.parent().unwrap().parent().unwrap().join(locked);
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
		fixture.consoles.reset("alex", false).unwrap().delete();
		assert!(common.join("Own/game").exists(), "{locked:?}");
		assert!(!common.join("Shared").exists(), "{locked:?}");
		std::fs::write(common.join("new"), "x").unwrap();
		assert_eq!(std::fs::read_dir(fixture.folder("profiles")).unwrap().count(), 1);
		let home = std::fs::metadata(fixture.consoles.home("alex")).unwrap();
		assert_eq!(home.permissions().mode() & 0o777, 0o700);
	}
}

/// What an interrupted attempt left goes with the next one, unless a game to keep is in it.
#[test]
fn a_later_reset_and_the_next_start_clean_up_after_an_earlier_one() {
	let fixture = fixture(
		"[consoles.alex]\nname = 'Alex'\n[consoles.sam]\nempties_itself = true\n",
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
	fixture.consoles.reset("alex", false).unwrap().delete();
	assert_eq!(exist(&paths), [false, true, true, true, true, true]);
	fixture.consoles.reset("alex", true).unwrap().delete();
	assert_eq!(exist(&paths), [false, true, true, true, true, false]);
	make();
	let mut told = Vec::new();
	for mut removed in fixture.consoles.leftovers() {
		told.extend(removed.delete_inside());
		removed.delete();
	}
	let told_of = |of: &str| {
		told.iter()
			.find(|left| left.contains(&format!("-emptied-{of}-")))
			.unwrap()
	};
	assert!(told_of("alex").contains("deleting the console"), "{told:?}");
	assert!(told_of("gone").contains("rename the folder to"), "{told:?}");
	assert_eq!(
		exist(&paths),
		[false, false, false, true, false, true],
		"games of Alex, and of a console that only a home folder told of"
	);
	std::fs::remove_file(paths[5].join(GAME)).unwrap();
	std::fs::remove_dir(paths[5].join(GAME).parent().unwrap()).unwrap();
	std::fs::write(paths[5].join("save"), "x").unwrap();
	for removed in fixture.consoles.leftovers() {
		removed.delete();
	}
	assert_eq!(exist(&paths), [false, false, false, true, false, false]);
}

/// Folders for layers that other programs see can have any names in them.
#[test]
fn a_look_at_leftovers_follows_no_link_beside_them() {
	use std::os::unix::fs::PermissionsExt;
	let host = tempfile::tempdir().unwrap();
	let config = format!("[consoles]\nlayers_dir = '{}/consoles'\n", host.path().display());
	let fixture = fixture("[consoles.alex]\nname = 'Alex'\n", &config);
	let victim = host.path().join("victim");
	std::fs::create_dir_all(victim.join(".local/share/Steam/steamapps/common")).unwrap();
	let locked = std::fs::Permissions::from_mode(0o500);
	std::fs::set_permissions(&victim, locked.clone()).unwrap();
	let own = host.path().join("consoles/alex");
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
		.consoles
		.leftovers()
		.iter_mut()
		.map(|left| left.delete_inside().len())
		.sum();
	assert_eq!(left, 2);
	let mut removed = fixture.consoles.reset("alex", false).unwrap();
	assert_eq!(removed.delete_inside().len(), 2);
	removed.delete();
	assert_eq!(std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777, 0o500);
	std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_reset_does_not_move_manifests_without_an_end() {
	let fixture = fixture("[consoles.alex]\nname = 'Alex'\n", "");
	let steamapps = fixture.folder("profiles/alex/.local/share/Steam/steamapps");
	for app in 0..steam_files::MOST_APPS + 10 {
		std::fs::write(steamapps.join(format!("appmanifest_{app}.acf")), "").unwrap();
	}
	fixture.consoles.reset("alex", false).unwrap().delete();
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
	let fixture = fixture_in(folder, "[consoles.alex]\nname = 'Alex'\n", "");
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
			fixture.consoles.home("alex").join("saves"),
		] {
			read_only(&path);
		}
		fixture.consoles.reset("alex", remove_games).unwrap().delete();
		assert!(!common.join("Shared").exists());
		assert_eq!(common.join("Another/folder/save").exists(), !remove_games);
		let left = std::fs::read_dir(fixture.folder("profiles")).unwrap();
		assert_eq!(left.count(), 1, "nothing is left beside the home");
	}

	// Nothing moves out of a subvolume. What should go is deleted in it, and what stays in there does.
	let common = with_shared_game(&fixture);
	std::fs::remove_dir_all(&common).unwrap();
	btrfs(&["subvolume", "create"], &common);
	let record = fixture.consoles.sync_record("alex");
	let games = std::fs::read_to_string(&record).unwrap() + "'Shared/Inner' = { app = 2, shared = false }\n";
	std::fs::write(record, games).unwrap();
	for file in ["Own/game", "Shared/save", "Shared/Inner/game"] {
		std::fs::create_dir_all(common.join(file).parent().unwrap()).unwrap();
		std::fs::write(common.join(file), "x").unwrap();
	}
	let mut removed = fixture.consoles.reset("alex", false).unwrap();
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
	fixture.consoles.reset("alex", true).unwrap().delete();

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
		let mut removed = fixture.consoles.reset("alex", false).unwrap();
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
fn a_console_in_use_is_not_deleted_by_accident() {
	let fixture = fixture(
		"[client_metadata.a]\nlabel = 'TV'\n",
		"[[application]]\ntitle = 'Family'\ncommand = ['steam']\nconsole = 'family'\n",
	);
	fixture.consoles.create(named("Alex")).unwrap();
	let other = fixture.folder("consoles/alex/other");
	fixture.folder("consoles/alex/layers");
	fixture.folder("profiles/alex/.config");
	let limited = ClientSettings {
		console_choices: vec!["alex".into(), HOST_CONSOLE.into()],
		desktop_mode: false,
		night_mode: Some(true),
		..uses("alex")
	};
	fixture.state.set_client_settings("a", &limited).unwrap();
	fixture.state.set_client_settings("b", &uses("sam")).unwrap();

	let refused = fixture.consoles.remove("alex", false).unwrap_err();
	assert_eq!(refused.to_string(), "TV still uses this console.");
	let refused = fixture.consoles.remove("family", true).unwrap_err();
	assert!(matches!(refused, ConsoleError::UsedByConfiguration(_)), "{refused}");
	assert!(matches!(
		fixture.consoles.remove("nobody", true),
		Err(ConsoleError::Unknown(_))
	));
	assert!(fixture.consoles.home("alex").exists());

	let removed = fixture.consoles.remove("alex", true).unwrap();
	assert_eq!(fixture.ids(), ["family", "sam"], "gone before its files are");
	assert!(!fixture.consoles.leftovers().is_empty());
	removed.delete();
	assert!(fixture.consoles.leftovers().is_empty());
	assert!(other.exists(), "not a console's file");
	let expected = ClientSettings {
		console: None,
		console_choices: vec![HOST_CONSOLE.into()],
		..limited
	};
	assert_eq!(fixture.state.client_settings("a").unwrap(), expected);
	assert_eq!(fixture.state.client_settings("b").unwrap(), uses("sam"));
	assert!(!fixture.text().contains("alex"));
	fixture.consoles.remove("sam", true).unwrap().delete();
	let left = fixture.state.client_settings("b").unwrap();
	assert_eq!(
		left,
		ClientSettings::default(),
		"without its last console it has the Main console"
	);
}

#[test]
fn a_linked_home_is_a_console_whose_files_are_left_alone() {
	let fixture = fixture("", "");
	let elsewhere = fixture.folder("elsewhere");
	std::fs::write(elsewhere.join("save"), "x").unwrap();
	fixture.folder("profiles");
	std::os::unix::fs::symlink(&elsewhere, fixture.consoles.home("alex")).unwrap();
	assert_eq!(fixture.ids(), ["alex"]);
	let (home, games) = fixture.consoles.measure("alex", &|| false).unwrap();
	assert!(home > 0 && games == 0, "{home} {games}");
	assert!(matches!(
		fixture.consoles.reset("alex", true),
		Err(ConsoleError::Linked(_))
	));
	assert!(matches!(
		fixture.consoles.remove("alex", true),
		Err(ConsoleError::Linked(_))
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
	let saves = fixture.folder("consoles/alex/layers/games-1/steamapps/compatdata");
	std::fs::write(saves.join("save"), vec![1; 50_000]).unwrap();
	let (home, games) = fixture.consoles.measure("alex", &|| false).unwrap();
	assert!((60_000..100_000).contains(&home) && games >= 100_000, "{home} {games}");

	// Whether a manifest names a game, or can be read, makes no difference; that it is a shared
	// one does, but for a game of the console's own in its folder.
	let library = fixture.folder("consoles/alex/layers/games-1/steamapps/common");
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
	std::fs::write(fixture.consoles.sync_record("alex"), record).unwrap();
	let sizes = fixture.consoles.measure("alex", &|| false).unwrap();
	let (more_home, more_games) = (sizes.0 - home, sizes.1 - games);
	assert!((390_000..450_000).contains(&more_home), "{more_home}");
	assert!((2_600_000..2_700_000).contains(&more_games), "{more_games}");
	fixture.consoles.reset("alex", false).unwrap().delete();
	assert_eq!(fixture.consoles.measure("alex", &|| false).unwrap(), (0, sizes.1));
	assert_eq!(fixture.consoles.measure("alex", &|| true), None);
}

#[test]
fn layers_go_where_the_configuration_says() {
	let fixture = fixture("", "[consoles]\nlayers_dir = '/srv/layers'\n");
	assert_eq!(fixture.consoles.layers("alex"), Path::new("/srv/layers/alex/layers"));
	assert_eq!(
		fixture.consoles.sync_record("alex"),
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
			assert!(text.starts_with("Consoles cannot use the games"), "{text}");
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
fn the_health_check_tries_layers_only_for_a_console_with_shared_games() {
	let config = ConsolesConfig::default();
	for (state, tried) in [
		("", false),
		("[consoles.alex]\nname = 'Alex'\n", false),
		("[consoles.alex]\nshared_games = 'none'\n", false),
		(
			"[consoles.alex]\nshared_games = 'none'\n[consoles.sam]\nshared_games = [10]\n",
			true,
		),
	] {
		let fixture = fixture(state, "");
		assert_eq!(check_layers(fixture.state.path(), &config).is_some(), tried, "{state}");
	}
	assert!(check_layers(Path::new("/missing/state.toml"), &config).is_none());
}

/// Where the layers are not in the home folder, a program that sees the whole disk can put a link
/// in the place of the console's folder, or of the one in it.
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
		&format!("[consoles]\nlayers_dir = '{}/consoles'\n", host.path().display()),
	);
	let victim = host.path().join("victim");
	for file in files {
		let file = victim.join(file);
		std::fs::create_dir_all(file.parent().unwrap()).unwrap();
		std::fs::write(file, "the host's").unwrap();
	}
	let untouched = || files.iter().all(|file| victim.join(file).exists());
	let own = host.path().join("consoles/alex");
	for link in [own.clone(), own.join("layers")] {
		let target = if link == own {
			victim.clone()
		} else {
			victim.join("layers")
		};
		fixture.consoles.create(named("Alex")).unwrap();
		let save = fixture.folder("profiles/alex").join("save");
		std::fs::write(&save, "x").unwrap();
		std::fs::create_dir_all(link.parent().unwrap()).unwrap();
		std::os::unix::fs::symlink(&target, &link).unwrap();

		for remove_games in [false, true] {
			let refused = fixture.consoles.reset("alex", remove_games);
			assert!(matches!(refused, Err(ConsoleError::Linked(found)) if found == link));
		}
		assert!(save.exists(), "nothing happens halfway");
		assert_eq!(fixture.consoles.measure("alex", &|| false).unwrap().1, 0);
		for removed in fixture.consoles.leftovers() {
			removed.delete();
		}
		assert!(untouched());

		// The console can go, with the link.
		fixture.consoles.remove("alex", true).unwrap().delete();
		assert!(untouched());
		assert!(!link.is_symlink() && !save.exists() && !own.exists());
		assert_eq!(fixture.consoles.get("alex").unwrap(), None);
	}
}
