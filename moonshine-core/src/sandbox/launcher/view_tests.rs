//! Sandboxes with a view and layers of their own, started for real. They need bubblewrap:
//! `MOONSHINE_TEST_SANDBOX=1 cargo test -p moonshine-core view_tests -- --ignored`.

use super::mounts::{Hidden, Sight, in_own_folders, start_directory};
use super::tests::hook_spec;
use super::*;
use crate::sandbox::TestGamepad;
use crate::sandbox::user_manager::SandboxCgroup;
use crate::sandbox::view::ExtraFolder;
use crate::session::x11_display::HeldName;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};

/// A profile's home, and a shared folder with one game, in a temporary folder.
struct Profile {
	root: tempfile::TempDir,
	/// The user's home, whose path the profile's home has in the sandbox.
	home: PathBuf,
}

impl Profile {
	fn new() -> Self {
		let root = tempfile::tempdir().unwrap();
		let game = root.path().join("shared/Game");
		std::fs::create_dir_all(game.join("sub")).unwrap();
		for (name, content) in [
			("data.bin", "data"),
			("game.cfg", "config"),
			("big.pak", "pak"),
			("sub/extra.bin", "extra"),
		] {
			std::fs::write(game.join(name), content).unwrap();
		}
		std::fs::create_dir(root.path().join("home")).unwrap();
		Self {
			root,
			home: dirs::home_dir().unwrap(),
		}
	}

	fn path(&self, name: &str) -> PathBuf {
		self.root.path().join(name)
	}

	fn layer(&self) -> LayerMount {
		LayerMount {
			shared: self.path("shared"),
			own: self.path("home/library/common"),
			work: self.path("work"),
			at: self.home.join("library/common"),
		}
	}

	fn spec(&self, short: bool, layered: bool, script: &str) -> LaunchSpec {
		let mut spec = hook_spec(&self.home);
		spec.command = vec!["bash".into(), "-c".into(), script.into()];
		spec.envs.push(format!("HOME={}", self.home.display()));
		spec.profile_home = Some(self.path("home"));
		spec.kept_apart = true;
		spec.own_roots = vec![self.root.path().to_path_buf()];
		if short {
			spec.view = View::Short { extra: Vec::new() };
		}
		if layered {
			spec.layers = vec![self.layer()];
		}
		spec
	}

	/// Run `script` to its end, and return what it printed.
	async fn run(&self, short: bool, layered: bool, script: &str) -> String {
		self.finish(self.spec(short, layered, script)).await
	}

	async fn finish(&self, mut spec: LaunchSpec) -> String {
		let (name, output) = (spec.registry_name.clone(), self.path("output"));
		spec.stdout = Some(format!("truncate:{}", output.display()));
		spec.stderr = Some("inherit".into());
		let application = SandboxedApplication::spawn(spec).await.unwrap();
		let mut exited = application.exited();
		tokio::time::timeout(Duration::from_secs(30), exited.wait_for(Option::is_some))
			.await
			.expect("the script ends")
			.unwrap();
		stop_named(&name).await.unwrap();
		std::fs::read_to_string(output).unwrap()
	}
}

/// The files below `root` and their content.
fn files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
	let mut files: Vec<_> = walkdir::WalkDir::new(root)
		.into_iter()
		.map(Result::unwrap)
		.filter(|entry| entry.file_type().is_file())
		.map(|entry| {
			let path = entry.path().strip_prefix(root).unwrap().to_path_buf();
			(path, std::fs::read(entry.path()).unwrap())
		})
		.collect();
	files.sort();
	files
}

fn require_sandbox() {
	assert!(
		std::env::var_os("MOONSHINE_TEST_SANDBOX").is_some(),
		"set MOONSHINE_TEST_SANDBOX=1"
	);
}

/// Each view, with and without a layer.
const KINDS: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

#[test]
fn an_application_starts_in_a_folder_that_only_a_layer_has() {
	let profile = Profile::new();
	let mut spec = profile.spec(true, true, "");
	let game = profile.home.join("library/common/Game");
	spec.working_directory = Some(game.to_str().unwrap().into());
	assert_eq!(start_directory(&spec, &profile.home), spec.working_directory);
	assert_eq!(
		Sight::new(&spec, &profile.home).working_directory,
		spec.working_directory
	);
	spec.working_directory = Some(game.join("missing").to_str().unwrap().into());
	assert_eq!(start_directory(&spec, &profile.home), None);
}

#[test]
fn a_working_directory_out_of_sight_is_not_used() {
	let profile = Profile::new();
	let mut spec = profile.spec(true, false, "");
	let directory = profile.path("shared").canonicalize().unwrap();
	spec.working_directory = Some(directory.to_str().unwrap().into());
	assert_eq!(Sight::new(&spec, &profile.home).working_directory, None);
	spec.view = View::Short {
		extra: vec![ExtraFolder {
			path: directory,
			writable: false,
		}],
	};
	assert_eq!(
		Sight::new(&spec, &profile.home).working_directory,
		spec.working_directory
	);
	spec.working_directory = Some("/usr".into());
	assert_eq!(
		Sight::new(&spec, &profile.home).working_directory,
		spec.working_directory
	);
}

#[test]
fn hidden_paths_stay_hidden_in_a_layer_and_add_nothing_to_the_short_view() {
	let profile = Profile::new();
	let mut spec = profile.spec(true, true, "");
	spec.sandbox.hide = vec![
		profile.path("shared/Game/sub"),
		profile.path("home"),
		"/etc/hostname".into(),
	];
	let hidden = Sight::new(&spec, &profile.home).hidden;
	let layered = Hidden::Folder(profile.home.join("library/common/Game/sub"));
	assert!(hidden.contains(&layered), "{hidden:?}");
	assert!(
		hidden
			.iter()
			.all(|hidden| { *hidden == layered || matches!(hidden, Hidden::File(path) if path.starts_with("/etc")) }),
		"{hidden:?}"
	);
}

fn read_only(path: PathBuf) -> ExtraFolder {
	ExtraFolder { path, writable: false }
}

/// What the `hide` setting names stays hidden in the folders that the administrator adds.
#[test]
fn hidden_paths_stay_hidden_in_extra_folders() {
	let profile = Profile::new();
	let home = profile.path("user");
	let data = profile.path("data").canonicalize().unwrap_or(profile.path("data"));
	for folder in [
		"user/Music/private",
		"user/other",
		"data/secret",
		"data/pub",
		"closed/open",
	] {
		std::fs::create_dir_all(profile.path(folder)).unwrap();
	}
	std::fs::write(profile.path("data/key.pem"), "").unwrap();
	std::os::unix::fs::symlink(&data, profile.path("link")).unwrap();
	let mut spec = profile.spec(true, false, "");
	let mut sight = |hide: &[&str], extra: &[&str]| {
		spec.sandbox.hide = hide.iter().map(|path| profile.path(path)).collect();
		spec.view = View::Short {
			extra: extra.iter().map(|path| read_only(profile.path(path))).collect(),
		};
		Sight::new(&spec, &home)
	};
	let folder = |path: &str| Hidden::Folder(profile.path(path));

	// In the host's home, of which the profile sees a part.
	let hide = ["user/Music/private", "user/other"];
	assert_eq!(sight(&hide, &["user/Music"]).hidden, [folder("user/Music/private")]);
	assert_eq!(sight(&hide, &[]).hidden, [], "its own home has none of them");
	// Of the folder above it, the profile has a home of its own on top.
	for extra in [".", "user"] {
		assert_eq!(sight(&hide, &[extra]).hidden, [], "mount points would go into its home");
	}

	// Added or hidden by a link: hidden where the profile sees it.
	assert_eq!(sight(&["link/secret"], &["link"]).hidden, [folder("link/secret")]);
	assert_eq!(sight(&["data/secret"], &["link"]).hidden, [folder("link/secret")]);
	assert_eq!(sight(&["link/secret"], &["data"]).hidden, [folder("data/secret")]);
	assert_eq!(
		sight(&["data/key.pem"], &["link", "data"]).hidden,
		[
			Hidden::File(profile.path("link/key.pem")),
			Hidden::File(profile.path("data/key.pem"))
		]
	);

	// A folder in a hidden one, or the hidden one itself, is not shown at all.
	for (hide, extra) in [
		("closed", "closed/open"),
		("data", "link"),
		("data/key.pem", "data/key.pem"),
	] {
		let sight = sight(&[hide], &[extra, "data/pub"]);
		let shown: Vec<_> = sight
			.short
			.unwrap()
			.extra
			.into_iter()
			.map(|folder| folder.path)
			.collect();
		assert!(!shown.contains(&profile.path(extra)), "{hide}: {shown:?}");
		assert_eq!(sight.hidden, [], "{hide}");
	}
}

#[test]
fn an_application_starts_in_an_extra_folder_by_its_link_but_not_in_a_hidden_one() {
	let profile = Profile::new();
	std::os::unix::fs::symlink(profile.path("shared"), profile.path("link")).unwrap();
	let mut spec = profile.spec(true, false, "");
	spec.view = View::Short {
		extra: vec![read_only(profile.path("link"))],
	};
	let game = profile.path("link/Game").to_str().unwrap().to_string();
	spec.working_directory = Some(game.clone());
	assert_eq!(Sight::new(&spec, &profile.home).working_directory, Some(game));
	spec.sandbox.hide = vec![profile.path("shared/Game")];
	assert_eq!(Sight::new(&spec, &profile.home).working_directory, None);
}

/// A program in the profile may put a link in the place of any folder of the profile.
#[tokio::test]
async fn a_folder_of_its_own_that_is_a_link_or_below_one_fails_the_launch() {
	let profile = Profile::new();
	let other = profile.path("other");
	std::fs::create_dir_all(other.join("steamapps")).unwrap();
	std::os::unix::fs::symlink(&other, profile.path("home/link")).unwrap();
	let folder = |own: &str| OwnFolder {
		own: profile.path(own),
		at: "/srv/library".into(),
	};
	let layer = |own: &str, work: &str| LayerMount {
		own: profile.path(own),
		work: profile.path(work),
		..profile.layer()
	};
	for (folders, layers, refused) in [
		(vec![folder("home/link")], vec![], "home/link"),
		(vec![folder("home/link/steamapps")], vec![], "home/link/steamapps"),
		(vec![folder("home/link/new")], vec![], "home/link/new"),
		(vec![], vec![layer("home/link/new", "work")], "home/link/new"),
		(vec![], vec![layer("home/own", "home/link/new")], "home/link/new"),
	] {
		let mut spec = profile.spec(false, false, "exit 0");
		(spec.folders, spec.layers) = (folders, layers);
		let error = SandboxedApplication::spawn_owned(spec, "/unused-bwrap".into(), profile.home.clone())
			.await
			.err();
		let reason = match error {
			Some(LaunchError::Setup(reason)) => reason,
			Some(LaunchError::Layers(error)) => error.to_string(),
			error => panic!("{refused}: {error:?}"),
		};
		assert!(
			reason.contains(&format!("{}: ", profile.path(refused).display())) && reason.contains("is a link"),
			"{reason}"
		);
	}
	assert!(!other.join("new").exists());
}

/// The files of the profiles are outside of the home folder, where the whole view shows them.
#[tokio::test]
async fn nothing_from_the_disk_covers_the_kernels_folders() {
	let profile = Profile::new();
	let library = profile.path("disk");
	std::fs::create_dir_all(library.join("steamapps/common/Meadow Racer")).unwrap();
	std::fs::write(
		library.join("steamapps/appmanifest_10.acf"),
		"\"AppState\" { \"appid\" \"10\" \"name\" \"Racer\" \"installdir\" \"Meadow Racer\" \"StateFlags\" \"4\" }",
	)
	.unwrap();
	std::fs::create_dir(profile.path("data")).unwrap();
	std::fs::write(
		profile.path("data/state.toml"),
		"unique_id = 'u'\n[profiles.alex]\nview = 'whole'\nshared_games = 'all'\n",
	)
	.unwrap();
	// What an earlier version of Pyroshine bound over them.
	let empty = profile.path("data/profile-layers/alex/layers/empty");
	std::fs::create_dir_all(empty.parent().unwrap()).unwrap();
	std::os::unix::fs::symlink(profile.path("shared"), &empty).unwrap();

	let config = format!("[profiles]\nshared_libraries = ['{}']\n", library.display());
	let state = crate::state::PersistentState::load(profile.path("data/state.toml")).unwrap();
	let profiles = crate::profiles::ProfileUpkeep::open(&state, &toml::from_str(&config).unwrap());
	let folders = profiles.prepare("alex").await.unwrap();
	let work = folders.layers[0].work.clone();
	assert!(work.starts_with(empty.parent().unwrap()), "{}", work.display());
	let mut spec = profile.spec(false, false, "");
	spec.folders = folders.folders;
	spec.layers = folders.layers;
	spec.emptied = folders.emptied;

	let sight = Sight::new(&spec, &profile.home);
	let arguments = bwrap_args(&MountPlan {
		folders: sight.folders,
		emptied: spec.emptied.clone(),
		home: profile.home.clone(),
		..Default::default()
	});
	assert!(!arguments.contains(&empty.into_os_string()), "{arguments:?}");
	let at = arguments.iter().position(|argument| argument == work.as_os_str());
	assert_eq!(arguments[at.unwrap() - 1], "--tmpfs");

	// There is nothing in it to start in.
	assert_eq!(in_own_folders(&spec, &work), Some(true));
	assert_eq!(in_own_folders(&spec, &work.join("work")), Some(false));
}

#[tokio::test]
async fn the_short_view_needs_a_home_of_its_own() {
	let profile = Profile::new();
	let mut spec = profile.spec(true, false, "exit 0");
	spec.profile_home = None;
	assert!(matches!(
		SandboxedApplication::spawn_owned(spec, "/unused-bwrap".into(), profile.home.clone()).await,
		Err(LaunchError::Setup(reason)) if reason.contains("home")
	));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn an_extra_folder_shows_nothing_that_is_hidden() {
	require_sandbox();
	let profile = Profile::new();
	std::fs::write(profile.path("shared/key"), "secret").unwrap();
	std::os::unix::fs::symlink(profile.path("shared"), profile.path("link")).unwrap();
	let script = format!(
		"cd {root}/link || exit; cat Game/data.bin; ls -A Game/sub; cat key; ls {root}; echo end",
		root = profile.root.path().display()
	);
	let mut spec = profile.spec(true, false, &script);
	spec.view = View::Short {
		extra: vec![read_only(profile.path("link"))],
	};
	spec.sandbox.hide = vec![profile.path("shared/Game/sub"), profile.path("link/key")];
	assert_eq!(profile.finish(spec).await, "datalink\nend\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn the_short_view_shows_the_system_and_its_own_home_only() {
	require_sandbox();
	let profile = Profile::new();
	std::fs::write(profile.path("home/mine"), "").unwrap();
	let script = format!(
		"for path in ~/mine /usr/bin/env /etc/passwd /bin/sh /sys/class /proc/self /var/run/user; do
			[ -e $path ] || echo missing $path; done
		for path in {root} /mnt /media /run/media /srv /boot /root /run/docker.sock /var/log; do
			[ -e $path ] && echo visible $path; done
		[ \"$(ls -A ~)\" = mine ] || echo home $(ls -A ~)
		[ \"$(ls -A /home)\" = \"$(basename ~)\" ] || echo others $(ls -A /home)
		for path in / /usr /etc; do touch $path/pyroshine-test 2>/dev/null && echo writable $path; done
		for path in ~ /tmp /var/tmp /dev/shm; do touch $path/pyroshine-test || echo read-only $path; done
		echo end",
		root = profile.root.path().display()
	);
	assert_eq!(profile.run(true, false, &script).await, "end\n");
	assert!(profile.path("home/pyroshine-test").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_layer_never_changes_the_shared_folder() {
	require_sandbox();
	let script = "cd ~/library/common || exit 1
		try() { name=$1; shift; \"$@\" 2>/dev/null && echo $name yes || echo $name no; }
		try read grep -q data Game/data.bin
		try change sh -c 'echo more >> Game/data.bin'
		try replace sh -c 'echo new > Game/.new && mv Game/.new Game/game.cfg'
		try add sh -c 'echo save > Game/save'
		try install sh -c 'mkdir Other && echo x > Other/x'
		try delete rm Game/sub/extra.bin
		try link ln Game/big.pak Game/big.link
		try rename perl -e 'rename(\"Game/sub\", \"Game/sub2\") or exit 1'
		try move mv Game/sub Game/sub2";
	for short in [false, true] {
		let profile = Profile::new();
		let before = files(&profile.path("shared"));
		let output = profile.run(short, true, script).await;
		assert_eq!(
			output,
			"read yes\nchange yes\nreplace yes\nadd yes\ninstall yes\ndelete yes\nlink yes\nrename no\nmove yes\n"
		);
		assert_eq!(files(&profile.path("shared")), before);
		let own = |name: &str| std::fs::read_to_string(profile.path("home/library/common").join(name)).unwrap();
		assert_eq!(own("Game/data.bin"), "datamore\n");
		assert_eq!(own("Game/game.cfg"), "new\n");
		assert_eq!(own("Other/x"), "x\n");

		// The next start finds the same state, and a file the shared folder got meanwhile.
		std::fs::write(profile.path("shared/Game/update"), "").unwrap();
		let output = profile
			.run(short, true, "cd ~/library/common/Game && ls && cat data.bin")
			.await;
		assert_eq!(
			output,
			"big.link\nbig.pak\ndata.bin\ngame.cfg\nsave\nsub2\nupdate\ndatamore\n"
		);
		super::super::layers::remove_work_folder(&profile.path("work")).unwrap();
	}
}

/// A shared library on another disk: the application's own `steamapps` at the library's path, with the
/// shared games layered in it. The rest of that disk stays out of sight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_shared_library_outside_the_home_keeps_its_path() {
	require_sandbox();
	let profile = Profile::new();
	let library = PathBuf::from("/run/media/pyroshine-test/library");
	let script = format!(
		"cd {}/steamapps && echo manifest > game.acf && ls . common && echo save > common/Game/save
		ls {} /run/media",
		library.display(),
		library.display()
	);
	let mut spec = profile.spec(true, false, &script);
	spec.folders = vec![OwnFolder {
		own: profile.path("layers/steamapps"),
		at: library.join("steamapps"),
	}];
	spec.layers = vec![LayerMount {
		shared: profile.path("shared"),
		own: profile.path("layers/steamapps/common"),
		work: profile.path("layers/work"),
		at: library.join("steamapps/common"),
	}];
	assert_eq!(
		profile.finish(spec).await,
		format!(
			".:\ncommon\ngame.acf\n\ncommon:\nGame\n/run/media:\npyroshine-test\n\n{}:\nsteamapps\n",
			library.display()
		)
	);
	assert!(profile.path("layers/steamapps/game.acf").exists());
	assert!(profile.path("layers/steamapps/common/Game/save").exists());
	assert!(!profile.path("shared/Game/save").exists());
}

/// The changes of all profiles are in a folder that every profile may write to, and so are their homes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_profile_does_not_reach_the_files_of_another_through_an_extra_folder() {
	require_sandbox();
	let profile = Profile::new();
	let disk = profile.path("disk");
	let game = disk.join("steamapps/common/Meadow Racer");
	std::fs::create_dir_all(&game).unwrap();
	std::fs::write(game.join("game"), "v1\n").unwrap();
	std::fs::write(
		disk.join("steamapps/appmanifest_10.acf"),
		"\"AppState\" { \"appid\" \"10\" \"name\" \"Meadow Racer\" \"installdir\" \"Meadow Racer\" \"StateFlags\" \"4\" }",
	)
	.unwrap();
	let alex = disk.join("profile-layers/alex/layers/disk/steamapps/common/Meadow Racer");
	let alex_home = disk.join("data/profiles/alex");
	for folder in [&alex, &alex_home] {
		std::fs::create_dir_all(folder).unwrap();
		std::fs::write(folder.join("save"), "Alex's").unwrap();
	}
	let record = |id: &str| format!("[profiles.{id}]\nview = 'short'\nshared_games = 'all'\n");
	let state = format!("unique_id = 'u'\n{}{}", record("alex"), record("guest"));
	std::fs::write(disk.join("data/state.toml"), state).unwrap();
	std::os::unix::fs::symlink(&disk, profile.path("link")).unwrap();
	let config = format!(
		"[profiles]\nshared_libraries = ['{0}']\nextra_folders = ['{0}:rw', '{1}', '{0}/profile-layers/alex:rw']\n\
		 layers_dir = '{0}/profile-layers'\n",
		disk.display(),
		profile.path("link").display()
	);
	let state = crate::state::PersistentState::load(disk.join("data/state.toml")).unwrap();
	let profiles = crate::profiles::ProfileUpkeep::open(&state, &toml::from_str(&config).unwrap());
	let folders = profiles.prepare("guest").await.unwrap();
	let script = format!(
		"for at in {disk} {link}; do ls -A $at $at/data $at/profile-layers; done
		for path in profile-layers/alex/layers/disk/steamapps/common profile-layers/evil data/profiles/alex data; do
			mkdir -p {disk}/$path; echo evil > {disk}/$path/evil; done
		cat '{game}/game'; echo mine > '{game}/save'; echo seen > {disk}/note; echo end",
		disk = disk.display(),
		link = profile.path("link").display(),
		game = game.display(),
	);
	let mut spec = profile.spec(true, false, &script);
	spec.view = folders.view;
	spec.folders = folders.folders;
	spec.layers = folders.layers;
	spec.covered = folders.covered;
	spec.own_roots = folders.own_roots;
	spec.emptied = folders.emptied;
	spec.profile_home = Some(disk.join("data/profiles/guest"));
	let list = |at: &Path| {
		let at = at.display();
		format!("{at}:\ndata\nprofile-layers\nsteamapps\n\n{at}/data:\n\n{at}/profile-layers:\n")
	};
	assert_eq!(
		profile.finish(spec).await,
		format!("{}{}v1\nend\n", list(&disk), list(&profile.path("link")))
	);
	assert_eq!(files(&disk.join("profile-layers/alex")).len(), 1, "Alex's own save");
	assert_eq!(files(&alex_home).len(), 1);
	assert!(!disk.join("profile-layers/evil").exists() && !disk.join("data/evil").exists());
	assert!(
		disk.join("note").exists(),
		"the rest of the folder is as the administrator wants"
	);
	let layers = disk.join("profile-layers/guest/layers");
	// The kernel leaves a folder that nobody may look into.
	crate::sandbox::layers::remove_work_folder(&layers.join("work")).unwrap();
	let own = files(&layers);
	let is_save = |path: &Path| path.ends_with("steamapps/common/Meadow Racer/save");
	assert!(
		own.iter().any(|(path, content)| is_save(path) && content == b"mine\n"),
		"{own:?}"
	);
	assert!(!game.join("save").exists());
}

/// A shared library in the folder that also has the profiles' changes: the profile sees the library, and
/// nothing else of that folder.
async fn see_a_library_beside_the_layers(extra: Option<&str>) {
	let profile = Profile::new();
	let disk = profile.path("disk");
	let game = disk.join("games/Library/steamapps/common/Meadow Racer");
	let alex = disk.join("games/alex/layers/Library/save");
	for (file, content) in [
		(game.join("game"), "v1\n"),
		(alex.clone(), "Alex's"),
		(
			disk.join("games/Library/steamapps/appmanifest_10.acf"),
			"\"AppState\" { \"appid\" \"10\" \"name\" \"Racer\" \"installdir\" \"Meadow Racer\" \"StateFlags\" \"4\" }",
		),
		(
			profile.path("data/state.toml"),
			"unique_id = 'u'\n[profiles.guest]\nview = 'short'\nshared_games = 'all'\n",
		),
	] {
		std::fs::create_dir_all(file.parent().unwrap()).unwrap();
		std::fs::write(file, content).unwrap();
	}
	let config = format!(
		"[profiles]\nshared_libraries = ['{0}/games/Library']\nextra_folders = [{1}]\nlayers_dir = '{0}/games'\n",
		disk.display(),
		extra.map_or_else(String::new, |mode| format!("'{}{mode}'", disk.display()))
	);
	let state = crate::state::PersistentState::load(profile.path("data/state.toml")).unwrap();
	let profiles = crate::profiles::ProfileUpkeep::open(&state, &toml::from_str(&config).unwrap());
	let folders = profiles.prepare("guest").await.unwrap();
	let script = format!(
		"cat '{}/game'; ls {disk}/games; cat {} 2>/dev/null; echo mine > '{}/save'; echo end",
		game.display(),
		alex.display(),
		game.display(),
		disk = disk.display(),
	);
	let mut spec = profile.spec(true, false, &script);
	spec.view = folders.view;
	spec.covered = folders.covered;
	spec.own_roots = folders.own_roots;
	spec.emptied = folders.emptied;
	spec.folders = folders.folders;
	spec.layers = folders.layers;
	spec.profile_home = Some(profile.path("data/profiles/guest"));
	assert_eq!(profile.finish(spec).await, "v1\nLibrary\nend\n", "{extra:?}");
	assert!(!game.join("save").exists());
	// The kernel leaves a folder that nobody may look into.
	crate::sandbox::layers::remove_work_folder(&disk.join("games/guest/layers/work")).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_library_beside_the_layers_is_seen_in_an_extra_folder() {
	require_sandbox();
	see_a_library_beside_the_layers(Some(":rw")).await;
	see_a_library_beside_the_layers(Some("")).await;
}

/// The same in `/opt`, which the short view always shows. The test starts itself in namespaces of its
/// own, with an `/opt` for its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_library_beside_the_layers_is_seen_among_the_systems_folders() {
	require_sandbox();
	if std::env::var_os("MOONSHINE_TEST_OPT").is_some() {
		return see_a_library_beside_the_layers(None).await;
	}
	let name = concat!(
		"sandbox::launcher::view_tests::",
		"a_library_beside_the_layers_is_seen_among_the_systems_folders"
	);
	let script = "mount -t tmpfs none /opt && MOONSHINE_TEST_OPT=1 TMPDIR=/opt exec \"$1\" --exact \"$2\" --ignored";
	let done = std::process::Command::new("unshare")
		.args(["--user", "--map-root-user", "--mount", "sh", "-c", script, "sh"])
		.arg(std::env::current_exe().unwrap())
		.arg(name)
		.output()
		.unwrap();
	let output = String::from_utf8_lossy(&done.stdout);
	assert!(done.status.success() && output.contains("1 passed"), "{output}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_layer_that_the_kernel_refuses_fails_the_launch() {
	require_sandbox();
	let profile = Profile::new();
	let mut spec = profile.spec(true, true, "exit 0");
	spec.layers[0].work = spec.layers[0].own.join("work");
	let name = spec.registry_name.clone();
	let error = SandboxedApplication::spawn(spec).await.err();
	let Some(LaunchError::Layers(LayerError::Mount { shared, .. })) = error else {
		panic!("{error:?}");
	};
	assert_eq!(shared, profile.path("shared"));
	assert!(!is_running(&name));
}

/// The sandbox's own user manager, a pause and a stop work in every view.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap and a delegated cgroup: MOONSHINE_TEST_SANDBOX=1"]
async fn every_view_has_a_user_manager_and_can_be_paused_and_stopped() {
	require_sandbox();
	let script = "trap 'echo saved > ~/saved; exit 0' TERM
		busctl --user list > ~/bus && systemctl --user show -P Version > ~/manager
		bwrap --unshare-user --unshare-pid --dev-bind / / true && echo > ~/nested
		while :; do echo >> ~/progress; sleep 0.02; done";
	for (short, layered) in KINDS {
		let profile = Profile::new();
		let spec = profile.spec(short, layered, script);
		let name = spec.registry_name.clone();
		let _application = SandboxedApplication::spawn(spec).await.unwrap();
		let progress = profile.path("home/progress");
		let length = || std::fs::metadata(&progress).map_or(0, |file| file.len());
		let moves = || async {
			let before = length();
			tokio::time::sleep(Duration::from_millis(300)).await;
			length() > before
		};
		for _ in 0..100 {
			if length() > 0 {
				break;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		let kind = format!("short: {short}, layered: {layered}");
		assert!(moves().await, "{kind}");
		assert_ne!(
			std::fs::read_to_string(profile.path("home/manager")).unwrap_or_default(),
			"",
			"no user manager ({kind}): is this service delegated?"
		);
		assert!(
			profile.path("home/nested").exists(),
			"no sandbox in the sandbox ({kind})"
		);
		pause(&name).unwrap();
		assert!(!moves().await, "{kind}");
		resume(&name).unwrap();
		assert!(moves().await, "{kind}");
		pause(&name).unwrap();
		let started = std::time::Instant::now();
		stop_named(&name).await.unwrap();
		assert!(started.elapsed() < Duration::from_secs(3), "it was killed ({kind})");
		assert!(profile.path("home/saved").exists(), "{kind}");
	}
}

/// The device helper enters every sandbox, also with the extra namespace of a layer, and reaches the
/// namespace that a game's own sandbox made before. The device task adds only nodes that this user may
/// open, so the user must be in the `pyroshine` group, as the service is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap and creates uhid devices: MOONSHINE_TEST_SANDBOX=1"]
async fn every_view_gets_the_pads_of_its_session() {
	require_sandbox();
	let script = "watch='while :; do
			for node in /dev/hidraw* /dev/input/*; do [ -c $node ] && echo $node; done > $0.new
			mv $0.new $0; sleep 0.05; done'
		sh -c \"$watch\" ~/outer & exec bwrap --unshare-user --dev-bind / / sh -c \"$watch\" ~/inner";
	for (short, layered) in KINDS {
		let profile = Profile::new();
		let spec = profile.spec(short, layered, script);
		let (name, device_name) = (spec.registry_name.clone(), spec.device_name.clone());
		let _application = SandboxedApplication::spawn(spec).await.unwrap();
		// Whether both namespaces get to show, or not show, all of `nodes`.
		let shows = |nodes: Vec<String>, expected: bool| {
			let lists = ["home/outer", "home/inner"].map(|file| profile.path(file));
			async move {
				for _ in 0..100 {
					let done = lists.iter().all(|list| {
						std::fs::read_to_string(list).is_ok_and(|text| {
							nodes
								.iter()
								.all(|node| text.lines().any(|line| line == node) == expected)
						})
					});
					if done {
						return true;
					}
					tokio::time::sleep(Duration::from_millis(100)).await;
				}
				false
			}
		};
		let kind = format!("short: {short}, layered: {layered}");
		assert!(shows(Vec::new(), true).await, "{kind}");
		let (pad, nodes) = tokio::task::spawn_blocking(move || {
			let pad = TestGamepad::new(&device_name, 0, false).unwrap();
			let mut nodes = pad.nodes();
			nodes.retain(|node| crate::sandbox::devices::is_ready(node));
			(pad, nodes)
		})
		.await
		.unwrap();
		assert!(!nodes.is_empty(), "this user may open none of the pad's nodes");
		assert!(shows(nodes.clone(), true).await, "no {nodes:?} ({kind})");
		tokio::task::spawn_blocking(move || drop(pad)).await.unwrap();
		assert!(shows(nodes.clone(), false).await, "{nodes:?} stays ({kind})");
		stop_named(&name).await.unwrap();
	}
}

/// The sockets of a session, or of the desktop, where the real ones are. Removed when this drops.
struct Sockets {
	tag: String,
	display: u32,
	name: Option<HeldName>,
	listeners: Vec<UnixListener>,
	paths: Vec<PathBuf>,
}

impl Sockets {
	/// `held`: hold the X display's abstract name, as a session does, and do not listen there.
	fn new(display: u32, held: bool) -> Self {
		let tag = format!("socket-test-{display}");
		let runtime = dirs::runtime_dir().unwrap();
		std::fs::create_dir_all(runtime.join(&tag).join("pulse")).unwrap();
		let paths = vec![
			format!("/tmp/.X11-unix/X{display}").into(),
			runtime.join(format!("wayland-{tag}")),
			runtime.join(&tag).join("pulse/native"),
			runtime.join(format!("bus-{tag}")),
		];
		let mut listeners: Vec<_> = paths.iter().map(|path| UnixListener::bind(path).unwrap()).collect();
		let name = held.then(|| HeldName::take(display).unwrap());
		if !held {
			let address = format!("/tmp/.X11-unix/X{display}");
			listeners.push(UnixListener::bind_addr(&SocketAddr::from_abstract_name(address).unwrap()).unwrap());
		}
		Self {
			tag,
			display,
			name,
			listeners,
			paths,
		}
	}
}

impl Drop for Sockets {
	fn drop(&mut self) {
		self.name.take();
		self.listeners.clear();
		for path in &self.paths {
			let _ = std::fs::remove_file(path);
		}
		let _ = std::fs::remove_dir_all(dirs::runtime_dir().unwrap().join(&self.tag));
	}
}

/// Prints every socket of the displays in its arguments that it can connect to, wherever that is.
const CONNECT: &str = r#"
import os, socket, sys
found = [f"\0/tmp/.X11-unix/X{display}" for display in sys.argv[1:]]
for root in ("/tmp", "/run", "/var/run", "/dev", "/var/tmp"):
    for folder, _, names in os.walk(root):
        paths = [os.path.join(folder, name) for name in names]
        found += [path for path in paths if any(display in path for display in sys.argv[1:])]
for address in found:
    try:
        socket.socket(socket.AF_UNIX).connect(address)
    except OSError:
        continue
    print(address.replace("\0", "@"))
"#;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs bubblewrap, python3 and MOONSHINE_TEST_SANDBOX=1"]
async fn an_application_reaches_the_sockets_of_its_own_session_only() {
	require_sandbox();
	let first = 1_000_000 + std::process::id() * 10;
	let (own, other, desktop) = (
		Sockets::new(first, true),
		Sockets::new(first + 1, true),
		Sockets::new(first + 2, false),
	);
	for (kept_apart, short) in [(false, false), (true, false), (true, true)] {
		let profile = Profile::new();
		let mut spec = profile.spec(short, false, "");
		if !kept_apart {
			spec.profile_home = None;
			spec.kept_apart = false;
		}
		spec.runtime_folder = Some(dirs::runtime_dir().unwrap().join(&own.tag));
		spec.x11_display = Some(own.display);
		spec.envs.push(format!("WAYLAND_DISPLAY=wayland-{}", own.tag));
		spec.command = vec!["python3".into(), "-c".into(), CONNECT.into()];
		spec.command
			.extend([&own, &other, &desktop].map(|sockets| sockets.display.to_string()));
		let output = profile.finish(spec).await;
		let reached: std::collections::BTreeSet<_> = output.lines().map(PathBuf::from).collect();

		let mut expected: std::collections::BTreeSet<_> = own.paths[..3].iter().cloned().collect();
		// The desktop's X server listens at its abstract name itself: only it can change that.
		expected.insert(format!("@/tmp/.X11-unix/X{}", desktop.display).into());
		// The runtime folder is also shown at the usual path, when it is another one.
		let runtime = dirs::runtime_dir().unwrap();
		let conventional = crate::runtime::logind_runtime_dir();
		let reached: std::collections::BTreeSet<_> = reached
			.into_iter()
			.map(|path| {
				path.strip_prefix("/var")
					.map_or(path.clone(), |path| Path::new("/").join(path))
			})
			.map(|path| {
				path.strip_prefix(&conventional)
					.map_or(path.clone(), |path| runtime.join(path))
			})
			.collect();
		assert_eq!(reached, expected, "kept apart {kept_apart}, short {short}");
	}
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs bubblewrap and MOONSHINE_TEST_SANDBOX=1"]
async fn the_next_session_sees_nothing_of_the_last_ones_runtime_folder() {
	use crate::session::runtime_folder::RuntimeFolder;
	use crate::session::stream::audio::{AudioSource, AudioStream, AudioStreamConfig};
	require_sandbox();
	let runtime = dirs::runtime_dir().unwrap();
	let target = tempfile::tempdir().unwrap();
	std::fs::write(target.path().join("native"), "the desktop's").unwrap();
	// As a session does: its folder, and the sound server's socket in it.
	let session = async || {
		let folder = RuntimeFolder::create(&runtime).unwrap();
		let config = AudioStreamConfig {
			port: 0,
			microphone: false,
			..Default::default()
		};
		let (address, stop) = ("127.0.0.1".into(), async_shutdown::ShutdownManager::new());
		let sound = AudioStream::new(config, address, AudioSource::Pulse, Some(folder.path()), stop)
			.await
			.expect("the session has sound");
		(folder, sound)
	};
	let show = format!(
		"cd {}; find moonshine-* -mindepth 1; [ -S \"$0/pulse/native\" ] && echo sound",
		runtime.display()
	);
	for (kept_apart, short) in [(false, false), (true, false), (true, true)] {
		for spoil in [
			"echo left > left".to_string(),
			"rm pulse/native; mkdir -p pulse/native/full; chmod 000 pulse/native".into(),
			format!("rm -r pulse; ln -s {} pulse", target.path().display()),
			"chmod 000 .".into(),
		] {
			let profile = Profile::new();
			let spec = |script: &str, folder: &Path| {
				let mut spec = profile.spec(short, false, "");
				if !kept_apart {
					spec.profile_home = None;
					spec.kept_apart = false;
				}
				spec.command = vec![
					"bash".into(),
					"-c".into(),
					script.into(),
					folder.to_str().unwrap().into(),
				];
				spec.runtime_folder = Some(folder.to_path_buf());
				spec
			};
			let (folder, sound) = session().await;
			let script = format!("cd \"$0\" && {spoil} && echo spoilt");
			assert_eq!(
				profile.finish(spec(&script, folder.path())).await,
				"spoilt\n",
				"{spoil}"
			);
			let (next_folder, next_sound) = session().await;
			let last = folder.path().to_path_buf();
			drop((sound, folder));
			let name = next_folder.path().file_name().unwrap().to_str().unwrap();
			assert_eq!(
				profile.finish(spec(&show, next_folder.path())).await,
				format!("{name}/pulse\n{name}/pulse/native\nsound\n"),
				"{spoil}"
			);
			drop(next_sound);
			let deadline = std::time::Instant::now() + Duration::from_secs(5);
			while last.symlink_metadata().is_ok() {
				assert!(
					std::time::Instant::now() < deadline,
					"{} is left: {spoil}",
					last.display()
				);
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
			assert_eq!(
				std::fs::read_to_string(target.path().join("native")).unwrap(),
				"the desktop's"
			);
		}
	}
}

/// The other one can be another Pyroshine's. The kernel would allow it: all of their processes and
/// control groups are the same user's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs bubblewrap and a delegated cgroup: MOONSHINE_TEST_SANDBOX=1"]
async fn a_profile_cannot_freeze_or_kill_another_session() {
	require_sandbox();
	let other = SandboxCgroup::create("other-session").expect("a delegated cgroup");
	let mut process = std::process::Command::new("sleep").arg("60").spawn().unwrap();
	std::fs::write(other.path().join("cgroup.procs"), process.id().to_string()).unwrap();
	for short in [false, true] {
		let profile = Profile::new();
		let script = format!(
			"own=/sys/fs/cgroup$(sed -n s/^0:://p /proc/self/cgroup)
			mkdir $own/below && rmdir $own/below && echo own
			for group in {0} {0}/..; do
				for file in cgroup.freeze cgroup.kill cgroup.procs; do
					[ -w $group/$file ] && echo $group/$file
				done
				mkdir $group/new && echo $group/new
			done
			unshare --user --map-root-user --mount --cgroup sh -c '
				mount -o remount,bind,rw /sys/fs/cgroup || umount /sys/fs/cgroup
				echo 1 > {0}/cgroup.kill && echo killed'
			echo 1 > {0}/cgroup.freeze && echo frozen
			echo done",
			other.path().display()
		);
		assert_eq!(
			profile.run(short, false, &script).await,
			"own\ndone\n",
			"short: {short}"
		);
		assert!(process.try_wait().unwrap().is_none(), "short: {short}");
	}
	process.kill().unwrap();
	process.wait().unwrap();
	assert!(other.remove());
}

/// bwrap's `--die-with-parent` is about the thread that started it. Here that is the worker with
/// the sandbox's task, which then writes to the disk as a state change does, and so ends.
#[test]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
fn an_application_outlives_the_thread_that_started_its_sandbox() {
	use crate::parent_thread::tests::{THREADS_ENDED, short_lived_threads};
	require_sandbox();
	let dir = tempfile::tempdir().unwrap();
	let mut spec = hook_spec(dir.path());
	spec.command = vec!["sleep".into(), "60".into()];
	let name = spec.registry_name.clone();
	short_lived_threads().block_on(async {
		let application = SandboxedApplication::spawn(spec).await.unwrap();
		tokio::spawn(async { tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(20))) })
			.await
			.unwrap();
		tokio::time::sleep(THREADS_ENDED).await;
		assert!(application.exited().borrow().is_none(), "the thread's end killed it");
		stop_named(&name).await.unwrap();
	});
}

/// Looks for the sockets only: a test must not talk to the real system bus.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_profile_has_an_empty_system_bus_and_an_earlier_one_keeps_the_pc_s() {
	require_sandbox();
	let script = "for path in /run/pyroshine-*; do [ -e $path ] && echo $path; done
		cd /run; command ls -A | sort > ~/run; cd systemd; command ls -A > ~/systemd
		[ -e /run/dbus ] && echo bus
		group=$(sed -n s/^0:://p /proc/self/cgroup); [ -w /sys/fs/cgroup${group%%/sandbox-*}/cgroup.procs ] && echo groups
		echo address=${DBUS_SYSTEM_BUS_ADDRESS#unix:path=$XDG_RUNTIME_DIR/}
		[ -S $XDG_RUNTIME_DIR/.moonshine-system-bus ] && echo own";
	let run = |folder: &Path| -> Vec<String> {
		let names = std::fs::read_dir(folder).unwrap().flatten();
		names.map(|entry| entry.file_name().into_string().unwrap()).collect()
	};
	for (kind, kept_apart, short) in [
		("an earlier version's", false, false),
		("whole", true, false),
		("short", true, true),
	] {
		let files = Profile::new();
		let mut spec = files.spec(short, false, script);
		spec.kept_apart = kept_apart;
		spec.envs.push("DBUS_SYSTEM_BUS_ADDRESS=unix:path=/srv/bus".into());
		let output = files.finish(spec).await;
		let shown = std::fs::read_to_string(files.path("home/run")).unwrap();
		let shown: Vec<&str> = shown.lines().collect();
		let systemd = std::fs::read_to_string(files.path("home/systemd")).unwrap();
		if kept_apart {
			assert_eq!(output, "address=.moonshine-system-bus\nown\n", "{kind}");
			assert!(
				!systemd.contains("userdb") && !systemd.contains("io.systemd.") && systemd.contains("system\n"),
				"{kind}: {systemd}"
			);
			let other = ["dbus", "docker.sock", "varlink", "tailscale", "screen"];
			assert!(other.iter().all(|name| !shown.contains(name)), "{kind}: {shown:?}");
			assert_eq!(shown.contains(&"media"), !short && Path::new("/run/media").exists());
		} else {
			assert_eq!(output, "bus\ngroups\naddress=unix:path=/srv/bus\n", "{kind}");
			let kept = |name: &String| {
				name == "udev"
					|| name.starts_with("pyroshine-")
					|| name.starts_with('.')
					|| shown.contains(&name.as_str())
			};
			assert!(run(Path::new("/run")).iter().all(kept), "{shown:?}");
			assert_eq!(systemd.lines().count(), run(Path::new("/run/systemd")).len());
		}
	}
}

/// Also on a PC whose user is not in `/etc/passwd`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_profile_knows_the_name_of_its_user() {
	require_sandbox();
	let profile = Profile::new();
	let name = crate::runtime::account(|user| {
		// SAFETY: the record has a C string.
		let name = unsafe { std::ffi::CStr::from_ptr(user.pw_name) };
		name.to_str().unwrap().to_owned()
	});
	let name = name.unwrap();
	let script = "id -un; getent passwd $(id -u) | cut -d: -f1,2; getent passwd $(id -un) | cut -d: -f3";
	for short in [false, true] {
		assert_eq!(
			profile.run(short, false, script).await,
			format!("{name}\n{name}:x\n{}\n", crate::runtime::uid()),
			"short: {short}"
		);
	}
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
async fn a_profile_has_its_own_folder_for_locks() {
	require_sandbox();
	let profile = Profile::new();
	let script = "ls -A /run/lock; echo > /var/lock/own && ls /run/lock; stat -c %a /run/lock";
	for short in [false, true] {
		assert_eq!(profile.run(short, false, script).await, "own\n1777\n", "short: {short}");
	}
	assert!(!Path::new("/run/lock/own").exists());
}

/// X servers can end while an application starts, and must keep their displays while it runs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs bubblewrap and MOONSHINE_TEST_SANDBOX=1"]
async fn lock_files_of_x_servers_may_go_away_during_a_launch() {
	use std::sync::atomic::{AtomicBool, Ordering};
	require_sandbox();
	let first = 1_000_000 + std::process::id() * 100;
	let lock = move |number: u32| PathBuf::from(format!("/tmp/.X{}-lock", first + number));
	let stop = Arc::new(AtomicBool::new(false));
	let coming_and_going = std::thread::spawn({
		let stop = stop.clone();
		move || {
			while !stop.load(Ordering::Relaxed) {
				// Another Pyroshine on this PC can be in the way of a single file.
				(1..50).for_each(|number| drop(std::fs::write(lock(number), "  12345678\n")));
				(1..50).for_each(|number| drop(std::fs::remove_file(lock(number))));
			}
		}
	});
	std::fs::write(lock(0), "  12345678\n").unwrap();
	let mut results = Vec::new();
	for _ in 0..30 {
		let profile = Profile::new();
		let mut spec = profile.spec(false, false, "");
		spec.profile_home = None;
		let kept = lock(0).display().to_string();
		let script = format!("rm -f {kept}; echo > {kept}; cat {kept}");
		spec.command = vec!["bash".into(), "-c".into(), script];
		let name = spec.registry_name.clone();
		spec.stdout = Some(format!("truncate:{}", profile.path("output").display()));
		let result = SandboxedApplication::spawn(spec).await;
		if let Ok(application) = &result {
			let _ = application.exited().wait_for(Option::is_some).await;
		}
		stop_named(&name).await.unwrap();
		let output = std::fs::read_to_string(profile.path("output")).unwrap_or_default();
		results.push((result.err().map(|e| format!("{e:?}")), output));
	}
	stop.store(true, Ordering::Relaxed);
	coming_and_going.join().unwrap();
	let there = lock(0).exists();
	let _ = std::fs::remove_file(lock(0));
	assert!(there, "an application removed the lock file of a running X server");
	for result in results {
		assert_eq!(result, (None, "  12345678\n".into()));
	}
}
