use super::*;

/// As Steam writes it, with other settings around the choices.
const CONFIG_TEXT: &str = r#""InstallConfigStore"
{
	"Software"
	{
		"Valve"
		{
			"Steam"
			{
				"Accounts"
				{
					"alex"
					{
						"SteamID"		"1"
					}
				}
				"CompatToolMapping"
				{
					"0"
					{
						"name"		"proton_experimental"
						"config"		""
						"priority"		"75"
					}
					"10"
					{
						"name"		"proton_9"
						"config"		""
						"priority"		"250"
					}
				}
				"Tools"
				{
				}
			}
		}
	}
	"streaming"
	{
		"path"		"C:\\\"x\""
	}
}
"#;

fn choice(name: &str) -> Choice {
	Choice {
		name: name.into(),
		config: String::new(),
		priority: 250,
	}
}

fn all(choices: &[(&str, &str)]) -> Choices {
	choices
		.iter()
		.map(|(app, name)| (app.to_string(), choice(name)))
		.collect()
}

fn changes(changes: &[(&str, Option<&str>)]) -> BTreeMap<String, Option<Choice>> {
	changes
		.iter()
		.map(|(app, name)| (app.to_string(), name.map(choice)))
		.collect()
}

/// A profile that has these shared games as they were given.
fn profile(games: &[&str]) -> Profile<'static> {
	Profile {
		home: Path::new("/nonexistent"),
		host_home: Path::new("/nonexistent"),
		steam: Path::new("Steam"),
		tools: None,
		games: games.iter().map(ToString::to_string).collect(),
		has_as_given: &|_| true,
	}
}

fn given(games: &[(&str, &str)]) -> Given {
	Given {
		created: None,
		games: all(games),
	}
}

/// The file of a Steam that ran, with these choices.
fn steams(games: &[(&str, &str)]) -> String {
	let text = change(CONFIG_TEXT, &changes(&[("0", None), ("10", None)])).unwrap();
	let games = games.iter().map(|(app, name)| (*app, Some(*name))).collect::<Vec<_>>();
	change(&text, &changes(&games)).unwrap()
}

#[test]
fn the_choices_are_read() {
	let read = choices(CONFIG_TEXT).unwrap();
	assert_eq!(read["10"], choice("proton_9"));
	assert_eq!(
		(read["0"].name.as_str(), read["0"].priority),
		("proton_experimental", 75)
	);
	assert_eq!(read.len(), 2);
	// Steam does not tell capital letters apart.
	assert_eq!(choices(&CONFIG_TEXT.replace("\"Valve\"", "\"valve\"")), Some(read));
	assert_eq!(choices(NEW_CONFIG), Some(Choices::new()));
}

#[test]
fn nothing_else_in_the_file_changes() {
	assert_eq!(change(CONFIG_TEXT, &changes(&[])).unwrap(), CONFIG_TEXT);
	let other = change(CONFIG_TEXT, &changes(&[("10", Some("Forge \"X\"\\1"))])).unwrap();
	assert_eq!(other, CONFIG_TEXT.replace("proton_9", r#"Forge \"X\"\\1"#));
	assert_eq!(choices(&other).unwrap()["10"].name, "Forge \"X\"\\1");

	let more = change(CONFIG_TEXT, &changes(&[("20", Some("proton_8"))])).unwrap();
	assert_eq!(choices(&more).unwrap()["20"], choice("proton_8"));
	assert_eq!(change(&more, &changes(&[("20", None)])).unwrap(), CONFIG_TEXT);

	// A file that has no choices yet, or not even Steam's part.
	let start = CONFIG_TEXT.find("\t\t\t\t\"CompatToolMapping\"").unwrap();
	let end = CONFIG_TEXT.find("\t\t\t\t\"Tools\"").unwrap();
	let without = format!("{}{}", &CONFIG_TEXT[..start], &CONFIG_TEXT[end..]);
	for text in [
		&without,
		NEW_CONFIG,
		"\"InstallConfigStore\" { }",
		"\"a\" { \"software\" { } }",
	] {
		let added = change(text, &changes(&[("10", Some("proton_9"))])).unwrap();
		assert_eq!(choices(&added).unwrap(), all(&[("10", "proton_9")]), "{added}");
		let inserted: usize = added.len() - text.len();
		let at = (0..=text.len()).find(|at| format!("{}{}", &added[..*at], &added[at + inserted..]) == *text);
		assert!(at.is_some(), "only something new: {added}");
	}
}

/// A game can write anything into the profile's file, and into the PC's.
#[test]
fn hostile_files_are_left_alone() {
	for length in 0..CONFIG_TEXT.len() - 2 {
		assert_eq!(change(&CONFIG_TEXT[..length], &changes(&[("10", None)])), None);
		assert_eq!(choices(&CONFIG_TEXT[..length]), None);
	}
	for text in [
		"\"a\" { \"Software\" \"text\" }".to_string(),
		format!("\"a\" {{ {}", "\"Software\" { ".repeat(100_000)),
		"{".repeat(100_000),
	] {
		assert_eq!(choices(&text), None);
		assert_eq!(change(&text, &changes(&[("10", Some("proton_9"))])), None);
	}
	let own = steams(&[]);
	for name in ["", "proton_9\n\"20\"", &"x".repeat(LONGEST_VALUE + 1)] {
		let (new, now) = profile(&["10"])
			.changed(&all(&[("10", name)]), Some(&own), &given(&[]))
			.unwrap();
		assert_eq!((new, now), (None, given(&[])));
	}
}

#[test]
fn the_players_own_choice_wins() {
	let pc = all(&[("10", "proton_9")]);
	let of = |own: &[(&str, &str)], known: &Given| {
		let (new, given) = profile(&["10"]).changed(&pc, Some(&steams(own)), known).unwrap();
		(new.map(|new| choices(&new).unwrap()), given)
	};
	let nine = given(&[("10", "proton_9")]);
	assert_eq!(of(&[], &given(&[])), (Some(pc.clone()), nine.clone()));
	assert_eq!(of(&[("10", "proton_9")], &nine), (None, nine.clone()), "in step");
	// What Pyroshine wrote follows the PC.
	let eight = given(&[("10", "proton_8")]);
	assert_eq!(of(&[("10", "proton_8")], &eight), (Some(pc.clone()), nine.clone()));
	// The player had a choice, took another one, or took Pyroshine's away.
	assert_eq!(of(&[("10", "proton_7")], &given(&[])), (None, given(&[])));
	assert_eq!(of(&[("10", "proton_7")], &eight), (None, eight.clone()));
	assert_eq!(of(&[], &eight), (None, eight.clone()));

	// The PC's choice is gone, or the game is.
	let own = steams(&[("10", "proton_8"), ("20", "proton_7")]);
	for (games, pc) in [(&["10"][..], Choices::new()), (&[], pc)] {
		let (new, now) = profile(games).changed(&pc, Some(&own), &eight).unwrap();
		assert_eq!(new.unwrap(), steams(&[("20", "proton_7")]));
		assert_eq!(now, given(&[]));
	}
}

/// Steam uses the PC's default only where it has no choice of its own. Written for a game it would
/// replace the Linux files of the shared game.
#[test]
fn the_default_for_all_games_stays_on_the_pc() {
	let pc = choices(CONFIG_TEXT).unwrap();
	assert!(pc.contains_key("0"));
	let (new, now) = profile(&["10", "20"])
		.changed(&pc, Some(&steams(&[])), &given(&[]))
		.unwrap();
	assert_eq!(choices(&new.unwrap()).unwrap(), all(&[("10", "proton_9")]));
	assert_eq!(now, given(&[("10", "proton_9")]));
}

#[test]
fn a_tool_that_the_profile_does_not_see_is_left_out() {
	let folder = tempfile::tempdir().unwrap();
	let tools = folder.path().join("compatibilitytools.d");
	let tool = |at: &Path, name: &str, path: &str| {
		std::fs::create_dir_all(at).unwrap();
		let text = format!(
			"\"compatibilitytools\"\n{{\n  \"compat_tools\"\n  {{\n    \"{name}\" // Its name\n    {{\n      \"install_path\" \"{path}\"\n    }}\n  }}\n}}\n"
		);
		std::fs::write(at.join(TOOL_FILE), text).unwrap();
	};
	tool(&tools.join("folder"), "Forge-1", ".");
	tool(&tools.join("elsewhere"), "Forge-2", "/mnt/forge");
	tool(&folder.path().join("linked"), "Forge-3", ".");
	std::os::unix::fs::symlink(folder.path().join("linked"), tools.join("linked")).unwrap();
	assert_eq!(
		custom_tools(std::slice::from_ref(&tools)),
		["Forge-1".to_string()].into()
	);

	let games = ["1", "2", "3", "4", "5"];
	let mut profile = profile(&games);
	profile.tools = Some(tools);
	let pc = all(&[
		("1", "Forge-1"),
		("2", "Forge-2"),
		("3", "Forge-3"),
		("4", "steamlinuxruntime_sniper"),
		("5", "proton_forge"),
	]);
	let visible = [("1", "Forge-1"), ("4", "steamlinuxruntime_sniper")];
	let (new, now) = profile.changed(&pc, Some(&steams(&[])), &given(&[])).unwrap();
	assert_eq!((choices(&new.unwrap()).unwrap(), now), (all(&visible), given(&visible)));

	// The one that it had is still good for the same files.
	let nine = given(&[("2", "proton_9")]);
	let pc = all(&[("2", "Forge-2")]);
	let same = profile
		.changed(&pc, Some(&steams(&[("2", "proton_9")])), &nine)
		.unwrap();
	assert_eq!(same, (None, nine));
}

/// Steam in the profile has already put other files in the place of the shared ones.
#[test]
fn a_game_that_the_profile_has_its_own_way_gets_no_new_choice() {
	let mut profile = profile(&["10", "20"]);
	profile.has_as_given = &|app| app == "20";
	let pc = all(&[("10", "proton_9"), ("20", "proton_9")]);
	let (new, now) = profile.changed(&pc, Some(&steams(&[])), &given(&[])).unwrap();
	assert_eq!(new.unwrap(), steams(&[("20", "proton_9")]));
	assert_eq!(now, given(&[("20", "proton_9")]));
}

#[test]
fn a_profile_that_never_ran_steam_gets_a_file() {
	let (one, two) = (profile(&["10"]), profile(&["10", "20"]));
	let pc = all(&[("10", "proton_9"), ("20", "proton_8")]);
	assert_eq!(
		one.changed(&Choices::new(), None, &given(&[])),
		Some((None, given(&[]))),
		"no file without a need"
	);
	// What was given to a file that is gone, as after a reset, says nothing about the player.
	let (file, made) = one.changed(&pc, None, &given(&[("10", "proton_9")])).unwrap();
	let file = file.unwrap();
	assert_eq!(choices(&file).unwrap(), all(&[("10", "proton_9")]));

	// Until Steam ran, it follows the PC.
	let (more, made_again) = two.changed(&pc, Some(&file), &made).unwrap();
	assert_eq!(choices(&more.unwrap()).unwrap(), pc);
	assert_eq!(made_again.games, pc);

	// Steam took it, and the player removed one choice.
	let (new, now) = two
		.changed(&pc, Some(&steams(&[("10", "proton_9")])), &made_again)
		.unwrap();
	assert_eq!(
		(new, now),
		(
			None,
			Given {
				created: None,
				..made_again.clone()
			}
		)
	);
	// Steam did not take it. They are written to its own file once.
	let (new, now) = two.changed(&pc, Some(&steams(&[])), &made_again).unwrap();
	assert_eq!(choices(&new.unwrap()).unwrap(), pc);
	assert_eq!(two.changed(&pc, Some(&steams(&[])), &now), Some((None, now)));
}

#[test]
fn the_files_are_read_and_written_in_their_folders() {
	let folder = tempfile::tempdir().unwrap();
	let (home, host_home) = (folder.path().join("home"), folder.path().join("host"));
	let steam = Path::new(STEAM_FOLDERS[0]);
	std::fs::create_dir_all(host_home.join(steam).join("steamapps")).unwrap();
	std::fs::create_dir_all(host_home.join(steam).join("config")).unwrap();
	std::fs::create_dir_all(home.join(steam).join("config")).unwrap();
	let theirs = host_home.join(steam).join("config").join(CONFIG);
	let mine = home.join(steam).join("config").join(CONFIG);
	let profile = Profile {
		home: &home,
		host_home: &host_home,
		steam,
		..profile(&["10"])
	};
	let known = given(&[]);
	assert_eq!(profile.carry(&known), known, "the PC's Steam has no settings");

	std::fs::write(&theirs, CONFIG_TEXT).unwrap();
	for unreadable in [&b"\"InstallConfigStore\"\n{"[..], b"\xff"] {
		std::fs::write(&mine, unreadable).unwrap();
		assert_eq!(profile.carry(&known), known);
		assert_eq!(std::fs::read(&mine).unwrap(), unreadable);
	}
	std::fs::write(&mine, steams(&[])).unwrap();
	let now = profile.carry(&known);
	assert_eq!(now, given(&[("10", "proton_9")]));
	assert_eq!(std::fs::read_to_string(&mine).unwrap(), steams(&[("10", "proton_9")]));
	// Steam on the PC is writing its file: nothing is taken back.
	std::fs::write(&theirs, &CONFIG_TEXT[..200]).unwrap();
	assert_eq!(profile.carry(&now), now);
	assert_eq!(std::fs::read_to_string(&mine).unwrap(), steams(&[("10", "proton_9")]));
	let stored = toml::to_string(&now).unwrap();
	assert_eq!(toml::from_str::<Given>(&stored).unwrap(), now);
}
