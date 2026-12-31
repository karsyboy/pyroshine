use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::artwork::Picture;
use super::super::desktop::DesktopApplicationScannerConfig;
use super::super::profile::ProfileFolders;
use super::super::steam::tests::{config, install, steam_root};
use super::super::{ApplicationScannerConfig, CatalogSnapshot, Library, LibraryConfig};
use super::*;
use crate::app_scanner::service::LibraryPaths;

const HOST: [u8; 3] = [200, 0, 0];
const ALEX: [u8; 3] = [0, 200, 0];
const SAM: [u8; 3] = [0, 0, 200];

fn picture(path: &Path, color: [u8; 3]) {
	std::fs::create_dir_all(path.parent().unwrap()).unwrap();
	let picture = image::RgbImage::from_pixel(60, 80, image::Rgb(color));
	picture.save_with_format(path, image::ImageFormat::Png).unwrap();
}

/// A Steam with one game at `steam`.
fn steam(steam: &Path) {
	steam_root(steam, &[steam]);
	install(steam, 7001, "Lantern and Tide");
}

/// The color of the game's box art as a device gets it.
async fn shown(library: &Library, catalog: &CatalogSnapshot) -> Option<[u8; 3]> {
	let entry = catalog.find_key("steam:7001").unwrap();
	let png = library.render_artwork(entry.pictures()).await.ok()?;
	Some(image::load_from_memory(&png).unwrap().to_rgb8().get_pixel(5, 5).0)
}

/// The profile `alex`, whose home is in `root`, with the whole disk in sight.
fn alex(root: &Path) -> Owner {
	Owner {
		host_home: Some(root.join("home")),
		home: root.join("profiles/alex"),
		layers: Some(root.join("profile-layers/alex/layers")),
		visible: None,
		data: Vec::new(),
	}
}

fn link(target: &Path, at: &Path) {
	let _ = std::fs::remove_file(at);
	let _ = std::fs::remove_dir_all(at);
	std::fs::create_dir_all(at.parent().unwrap()).unwrap();
	symlink(target, at).unwrap();
}

#[tokio::test]
async fn a_link_in_a_profile_shows_no_picture_of_another() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().canonicalize().unwrap();
	let (host, homes) = (root.join("Steam"), root.join("profiles"));
	steam(&host);
	let library = Library::start(
		Vec::new(),
		vec![ApplicationScannerConfig::Steam(config(&host))],
		LibraryConfig::default(),
		LibraryPaths {
			profiles: Some(ProfileFiles {
				state: root.join("state.toml"),
				config: Default::default(),
			}),
			..Default::default()
		},
	);
	assert!(library.ready(Duration::from_secs(10)).await);
	let folders = ProfileFolders {
		id: "alex".into(),
		host_home: root.join("home"),
		home: homes.join("alex"),
		layers: None,
		shared: None,
		visible: None,
	};
	let alex = folders.home.join(".local/share/Steam");
	steam(&alex);
	let (secret, sams) = (root.join("home/Pictures/secret.png"), homes.join("sam/secret.png"));
	picture(&secret, HOST);
	picture(&sams, SAM);
	let cache = alex.join("appcache/librarycache/7001");
	let cover = cache.join("library_600x900.jpg");
	let own = folders.home.join("Pictures/own.png");
	picture(&own, ALEX);
	let look = async || shown(&library, &library.profile(folders.clone()).await.catalog).await;

	picture(&cover, ALEX);
	assert_eq!(look().await, Some(ALEX));
	// The picture itself, a folder above it, and a chain of links.
	link(&own, &cover);
	assert_eq!(look().await, Some(ALEX), "a link to its own is the profile's business");
	for target in [&secret, &sams] {
		link(target, &cover);
		assert_eq!(look().await, None, "{target:?}");
	}
	// A folder with pictures under the names that Steam's have.
	let covers = root.join("home/covers");
	for name in ["library_600x900.jpg", "7001p.png"] {
		picture(&covers.join(name), HOST);
	}
	link(&covers, &cache);
	assert_eq!(look().await, None);
	std::fs::remove_file(&cache).unwrap();
	let grid = alex.join("userdata/1/config/grid");
	link(&covers, &grid);
	assert_eq!(look().await, None);
	std::fs::remove_file(&grid).unwrap();

	// Changed after the list was made.
	picture(&cover, ALEX);
	let list = library.profile(folders.clone()).await.catalog;
	link(&secret, &cover);
	assert_eq!(shown(&library, &list).await, None);

	// The game's cover on this PC is there for every profile, by its own path.
	picture(&host.join("appcache/librarycache/7001/library_600x900.jpg"), [9, 9, 9]);
	library.rescan().unwrap();
	let mut views = library.subscribe();
	let has_art = |catalog: &CatalogSnapshot| !catalog.find_key("steam:7001").unwrap().artwork.is_empty();
	let changed = views.wait_for(|view| has_art(&view.catalog));
	tokio::time::timeout(Duration::from_secs(10), changed)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(look().await, Some([9, 9, 9]));
}

/// A launcher's files in a profile can name any path, such as a desktop entry its icon.
#[test]
fn a_launcher_in_a_profile_names_only_its_own_pictures() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().canonicalize().unwrap();
	let (home, system) = (root.join("profiles/alex"), root.join("applications"));
	let (secret, own) = (root.join("home/secret.png"), home.join("own.png"));
	let disk = root.join("disk/installed.png");
	picture(&disk, ALEX);
	let sams = root.join("profiles/sam/secret.png");
	picture(&secret, HOST);
	picture(&sams, SAM);
	picture(&own, ALEX);
	let folder = home.join("applications");
	for (place, name, icon) in [
		(&folder, "secret", &secret),
		(&folder, "own", &own),
		(&system, "installed", &disk),
		(&system, "hosts", &secret),
		(&system, "sams", &sams),
	] {
		std::fs::create_dir_all(place).unwrap();
		let text = format!(
			"[Desktop Entry]\nType=Application\nName={name}\nExec=/bin/true\nIcon={}\n",
			icon.display()
		);
		std::fs::write(place.join(format!("{name}.desktop")), text).unwrap();
	}
	let config: DesktopApplicationScannerConfig =
		toml::from_str(&format!("directories = [{folder:?}, {system:?}]")).unwrap();
	let scanner = ApplicationScannerConfig::Desktop(config);
	let mut scan = scanner.scan(&mut super::super::icons::IconIndex::with_roots(Vec::new()));
	keep_own(entries(&mut scan), &alex(&root));
	let mut found: Vec<(String, Option<PathBuf>)> = scan
		.applications()
		.into_iter()
		.map(|application| (application.title, application.boxart))
		.collect();
	found.sort();
	assert_eq!(
		found,
		[
			("hosts".to_string(), None),
			("installed".to_string(), Some(disk)),
			("own".to_string(), Some(own)),
			("sams".to_string(), None),
			("secret".to_string(), None),
		]
	);
}

/// A profile that sees the whole disk can make links anywhere, and change them after a scan.
#[test]
fn an_accepted_icon_is_no_way_to_another_picture() {
	use super::super::artwork::ArtworkCache;
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().canonicalize().unwrap();
	let icons = root.join("icons");
	let (icon, secret, named) = (
		icons.join("game.png"),
		root.join("home/secret.png"),
		root.join("tmp/x.png"),
	);
	picture(&icon, ALEX);
	picture(&secret, HOST);
	link(&icon, &named);
	let application = crate::session::application::ApplicationConfig {
		boxart: Some(named.clone()),
		..Default::default()
	};
	let mut found = vec![Discovered::new("game", application)];
	// Also when a scan's result is looked at again after a restart.
	for _ in 0..2 {
		keep_own_and(std::iter::once(&mut found), &alex(&root), vec![icons.clone()]);
	}
	assert_eq!(found[0].application.boxart.as_ref(), Some(&icon));
	assert_eq!(found[0].icons_in_place, std::slice::from_ref(&icon));

	let cache = ArtworkCache::new(None);
	let shown = |path: &Path| {
		let picture = Picture {
			path: path.into(),
			in_place: true,
		};
		let png = cache.render(&[picture]).ok()?.into_bytes();
		Some(image::load_from_memory(&png).unwrap().to_rgb8().get_pixel(5, 5).0)
	};
	link(&secret, &named);
	assert_eq!(shown(&icon), Some(ALEX), "the link has no part in it any more");
	link(&secret, &icon);
	assert_eq!(shown(&icon), None);
	// A folder above it.
	std::fs::remove_file(&icon).unwrap();
	picture(&root.join("home/pictures/game.png"), HOST);
	link(&root.join("home/pictures"), &icons);
	assert_eq!(shown(&icon), None);
}

/// A profile can have its launchers' files on another disk, by the path in the configuration or by a
/// link in its home.
#[tokio::test]
async fn covers_on_another_disk_are_shown() {
	use sha2::Digest;
	let directory = super::super::tests::outside_home();
	let root = directory.path().canonicalize().unwrap();
	let cover = |steam: &Path| steam.join("appcache/librarycache/7001/library_600x900.jpg");
	let (disk, linked) = (root.join("disk/Steam"), root.join("other/Steam"));
	for (place, color) in [(&disk, ALEX), (&linked, SAM)] {
		steam(place);
		picture(&cover(place), color);
	}
	let in_home = root.join("profiles/alex/.local/share/Steam");
	link(&linked, &in_home);

	let heroic = root.join("disk/heroic");
	let art = "https://example.com/lantern.jpg";
	picture(
		&heroic.join("images-cache").join(hex::encode(sha2::Sha256::digest(art))),
		ALEX,
	);
	std::fs::create_dir_all(heroic.join("store_cache")).unwrap();
	let game = serde_json::json!({
		"app_name": "lantern", "title": "Lantern", "runner": "legendary", "is_installed": true, "art_square": art,
	});
	std::fs::write(
		heroic.join("store_cache/legendary_library.json"),
		serde_json::json!({ "library": [game] }).to_string(),
	)
	.unwrap();

	let scanner = |kind: &str, folder: &str, path: &Path| -> ApplicationScannerConfig {
		let text =
			format!("type = '{kind}'\n{folder} = {path:?}\ncommand = ['{kind}', '{{game_id}}']\nprofile = 'alex'");
		toml::from_str(&text).unwrap()
	};
	for (scanner, key, color) in [
		(scanner("steam", "library", &disk), "steam:7001", ALEX),
		(scanner("steam", "library", &in_home), "steam:7001", SAM),
		(
			scanner("heroic", "config_dir", &heroic),
			"heroic:legendary/lantern",
			ALEX,
		),
	] {
		let paths = LibraryPaths {
			profiles: Some(ProfileFiles {
				state: root.join("state.toml"),
				config: Default::default(),
			}),
			..Default::default()
		};
		let library = Library::start(Vec::new(), vec![scanner.clone()], LibraryConfig::default(), paths);
		assert!(library.ready(Duration::from_secs(10)).await);
		let entry = library.catalog().find_key(key).unwrap().clone();
		let png = library.render_artwork(entry.pictures()).await;
		let png = png.unwrap_or_else(|error| panic!("{scanner:?}: {error}"));
		let shown = image::load_from_memory(&png).unwrap().to_rgb8().get_pixel(5, 5).0;
		assert_eq!(shown, color, "{scanner:?}");
	}
}

#[test]
fn a_profile_names_only_what_it_sees() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path().canonicalize().unwrap();
	let kept = |owner: &Owner, path: &str| {
		let picture = root.join(path);
		if !picture.is_symlink() {
			self::picture(&picture, ALEX);
		}
		let application = crate::session::application::ApplicationConfig {
			boxart: Some(picture),
			..Default::default()
		};
		let mut found = vec![Discovered::new("game", application)];
		keep_own_and(std::iter::once(&mut found), owner, vec![root.join("flatpak")]);
		found[0].application.boxart.is_some()
	};
	let whole = alex(&root);
	let short = Owner {
		visible: Some(vec![root.join("extra")]),
		data: vec![root.join("disk/data"), root.join("profiles/alex/apps")],
		..alex(&root)
	};
	// A program in the profile made a link of its own scanned folder.
	link(&root.join("disk/photos"), &root.join("profiles/alex/apps"));
	// As Flatpak exports the icon of a program.
	picture(&root.join("flatpak/app/game/files/icon.png"), ALEX);
	link(
		Path::new("../../app/game/files/icon.png"),
		&root.join("flatpak/exports/icons/icon.png"),
	);
	for (path, by_whole, by_short) in [
		("profiles/alex/a.png", true, true),
		("profile-layers/alex/layers/a.png", true, true),
		("flatpak/exports/icons/icon.png", true, true),
		("extra/a.png", true, true),
		("disk/data/a.png", true, true),
		("disk/photos/a.png", true, false),
		("home/a.png", false, false),
		("profiles/sam/a.png", false, false),
		("profile-layers/sam/layers/x/a.png", false, false),
		// `layers_dir` may hold other things.
		("profile-layers/covers/a.png", true, false),
	] {
		assert_eq!((kept(&whole, path), kept(&short, path)), (by_whole, by_short), "{path}");
	}
}

#[test]
fn only_files_in_the_folders_are_opened() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	std::fs::create_dir_all(root.join("real/sub")).unwrap();
	std::fs::write(root.join("real/sub/a"), "").unwrap();
	std::fs::write(root.join("other"), "").unwrap();
	symlink(root.join("real"), root.join("home")).unwrap();
	symlink("../../other", root.join("real/sub/out")).unwrap();
	let open = |path: &str| {
		open_in(&root.join(path), &[root.join("home")])
			.map(|_| ())
			.map_err(|e| e.kind())
	};
	assert_eq!(open("home/sub/a"), Ok(()), "a home on another disk");
	for path in ["home/sub/out", "home/../other", "other"] {
		assert_eq!(open(path), Err(io::ErrorKind::PermissionDenied), "{path}");
	}
	assert_eq!(open("home/none"), Err(io::ErrorKind::NotFound));

	let places = ProfilePlaces::new(Some(&ProfileFiles {
		state: "/data/state.toml".into(),
		config: Default::default(),
	}));
	let folders = |path: &str| places.folders_of(Path::new(path));
	let alex = ["/data/profiles/alex", "/data/profile-layers/alex"]
		.map(PathBuf::from)
		.to_vec();
	assert_eq!(folders("/data/profiles/alex/a.png"), Some(alex.clone()));
	assert_eq!(folders("/data/profile-layers/alex/layers/x/a.png"), Some(alex));
	assert_eq!(folders("/data/profiles/../a.png"), Some(Vec::new()));
	assert_eq!(folders("/data/a.png"), None);
}
