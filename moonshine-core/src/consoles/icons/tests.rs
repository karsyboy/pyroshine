use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use moonshine_management::dto::{ConsoleSettings, NewConsole};

use super::*;
use crate::config::Config;
use crate::state::PersistentState;

struct Pc {
	consoles: Consoles,
	folder: tempfile::TempDir,
}

fn pc() -> Pc {
	let folder = tempfile::tempdir().unwrap();
	let path = folder.path().join("state.toml");
	std::fs::write(&path, "unique_id = 'u'\n").unwrap();
	let consoles = Consoles::open(&PersistentState::load(path).unwrap(), &Config::default());
	Pc { consoles, folder }
}

impl Pc {
	/// A new console, by its id.
	fn console(&self, name: &str, icon: Option<&str>) -> String {
		let new = serde_json::json!({ "name": name, "color": "#3f7fd0", "icon": icon });
		let new: NewConsole = serde_json::from_value(new).unwrap();
		self.consoles.create(new).unwrap().id
	}

	fn give(&self, id: &str, icon: Option<&str>) -> Result<(), ConsoleError> {
		let settings = ConsoleSettings {
			icon: icon.map(str::to_owned),
			..self.consoles.record(id).unwrap().settings
		};
		self.consoles.change(id, settings).map(drop)
	}

	/// The names of the stored files.
	fn files(&self) -> Vec<String> {
		let files = std::fs::read_dir(self.folder.path().join(FOLDER));
		let mut files: Vec<_> = files
			.into_iter()
			.flatten()
			.map(|file| file.unwrap().file_name().into_string().unwrap())
			.collect();
		files.sort();
		files
	}

	fn path(&self, icon: &str) -> PathBuf {
		self.folder.path().join(FOLDER).join(file(icon))
	}

	fn age(&self, icon: &str, by: Duration) {
		let file = std::fs::File::options().write(true).open(self.path(icon)).unwrap();
		file.set_modified(SystemTime::now() - by).unwrap();
	}
}

/// The file name of an uploaded icon.
fn file(icon: &str) -> String {
	format!("{}.png", icon.strip_prefix(PICTURE).unwrap())
}

fn picture(width: u32, height: u32, color: [u8; 4]) -> DynamicImage {
	RgbaImage::from_pixel(width, height, Rgba(color)).into()
}

fn encoded(picture: &DynamicImage, format: ImageFormat) -> Vec<u8> {
	let mut file = Cursor::new(Vec::new());
	picture.write_to(&mut file, format).unwrap();
	file.into_inner()
}

const RED: [u8; 4] = [200, 10, 10, 255];

fn red(side: u32) -> Vec<u8> {
	encoded(&picture(side, side, RED), ImageFormat::Png)
}

fn decoded(png: &[u8]) -> RgbaImage {
	assert_eq!(image::guess_format(png).unwrap(), ImageFormat::Png);
	let icon = image::load_from_memory(png).unwrap().into_rgba8();
	assert_eq!(icon.dimensions(), (SIZE, SIZE));
	icon
}

fn close(a: Rgba<u8>, b: [u8; 4]) -> bool {
	a.0.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 6)
}

/// A part of a PNG file.
fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
	let content = [&kind[..], data].concat();
	let sum = content.iter().fold(u32::MAX, |sum, byte| {
		(0..8).fold(sum ^ u32::from(*byte), |sum, _| {
			(sum >> 1) ^ (0xedb8_8320 & (sum & 1).wrapping_neg())
		})
	});
	[&(data.len() as u32).to_be_bytes()[..], &content, &(!sum).to_be_bytes()].concat()
}

/// The chunks of a PNG file.
fn chunks(png: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
	let (mut rest, mut found) = (&png[8..], Vec::new());
	while let Some((length, after)) = rest.split_first_chunk::<4>() {
		let length = u32::from_be_bytes(*length) as usize;
		found.push((after[..4].try_into().unwrap(), after[4..4 + length].to_vec()));
		rest = &after[8 + length..];
	}
	found
}

/// `png` with another size, and as many bits for a color, in its header.
fn claiming(png: &[u8], width: u32, height: u32, bits: u8) -> Vec<u8> {
	let mut changed = png[..8].to_vec();
	for (kind, mut data) in chunks(png) {
		if &kind == b"IHDR" {
			data[..4].copy_from_slice(&width.to_be_bytes());
			data[4..8].copy_from_slice(&height.to_be_bytes());
			data[8] = bits;
		}
		changed.extend(chunk(&kind, &data));
	}
	changed
}

#[test]
fn built_in_icons_are_complete_and_keep_their_names() {
	// These are in people's records and backups: only ever add one.
	let names = [
		"gamepad", "joystick", "tv", "couch", "house", "guest", "family", "crown", "star", "heart", "rocket", "planet",
		"moon", "sun", "bolt", "ghost", "robot", "cat", "paw", "fish", "tree", "flower", "music", "trophy",
	];
	let icons = builtin();
	assert_eq!(icons.iter().map(|icon| icon.name.as_str()).collect::<Vec<_>>(), names);
	let labels: HashSet<_> = icons.iter().map(|icon| &icon.label).collect();
	assert_eq!(labels.len(), names.len());
	let pc = pc();
	let mut pictures = HashSet::new();
	for icon in builtin::BUILTIN {
		assert!(is_icon(icon.name), "{}", icon.name);
		for row in icon.dots {
			assert!(
				row.len() == 16 && row.bytes().all(|dot| b"#+.".contains(&dot)),
				"{}",
				icon.name
			);
		}
		let png = pc.consoles.picture_of(icon.name, Some("#3f7fd0")).unwrap();
		decoded(&png);
		assert!(pictures.insert(png), "{} is the same as another", icon.name);
	}
}

#[test]
fn a_built_in_icon_is_drawn_on_the_color_of_its_console() {
	let pc = pc();
	let shown = |color| decoded(&pc.consoles.picture_of("star", color).unwrap());
	// The middle of a dot in the star, and the corner.
	let middle = |icon: &RgbaImage| icon.get_pixel(SIZE / 2, SIZE / 2).0;
	let blue = shown(Some("#3f7fd0"));
	assert_eq!(
		(blue.get_pixel(0, 0).0, middle(&blue)),
		([0x3f, 0x7f, 0xd0, 255], [0, 0, 0, 255])
	);
	let dark = shown(Some("#101020"));
	assert_eq!(
		(dark.get_pixel(0, 0).0, middle(&dark)),
		([0x10, 0x10, 0x20, 255], [255; 4])
	);
	let [red, green, blue] = NO_COLOR;
	for color in [None, Some("blue"), Some("#12345é"), Some("")] {
		assert_eq!(shown(color).get_pixel(0, 0).0, [red, green, blue, 255], "{color:?}");
	}

	let id = pc.console("Alex", Some("star"));
	assert_eq!(pc.consoles.icon(&id), pc.consoles.picture_of("star", Some("#3f7fd0")));
	assert!(pc.files().is_empty());
}

#[test]
fn an_uploaded_picture_is_made_new_and_fits() {
	let pc = pc();
	for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
		let wide = DynamicImage::from(picture(600, 300, RED).into_rgb8());
		let upload = encoded(&wide, format);
		let icon = pc.consoles.add_picture(&upload).unwrap();
		let png = pc.consoles.picture_of(&icon, Some("#3f7fd0")).unwrap();
		assert_ne!(png, upload);
		let icon = decoded(&png);
		assert_eq!(icon.get_pixel(128, 60).0[3], 0, "{format:?}: nothing above it");
		assert!(close(*icon.get_pixel(128, 128), RED), "{format:?}");
		assert!(close(*icon.get_pixel(0, 128), RED), "{format:?}: as wide as it fits");
	}
	// Whatever its shape, and a small one is made larger.
	for (width, height) in [(1, 1), (1, 8000), (8000, 1), (SIZE, SIZE), (3, 5)] {
		let png = convert(&encoded(&picture(width, height, RED), ImageFormat::Png)).unwrap();
		assert!(close(*decoded(&png).get_pixel(127, 127), RED), "{width} x {height}");
	}
}

#[test]
fn the_edges_of_a_picture_have_no_color_that_nobody_sees() {
	let half = RgbaImage::from_fn(
		1000,
		1000,
		|x, _| if x < 500 { Rgba([0, 255, 0, 0]) } else { Rgba(RED) },
	);
	let icon = decoded(&convert(&encoded(&half.into(), ImageFormat::Png)).unwrap());
	for pixel in icon.pixels().filter(|pixel| pixel.0[3] > 20) {
		assert!(pixel.0[1] < 40, "{pixel:?}");
	}
}

#[test]
fn a_photo_is_turned_as_the_camera_was_held() {
	let photo = halves();
	let mut file = encoded(&photo, ImageFormat::Jpeg);
	// Exif with an orientation only: to be turned to the right.
	let exif = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
	let segment = [&[0xff, 0xe1][..], &(exif.len() as u16 + 2).to_be_bytes(), exif].concat();
	assert!(close(*decoded(&convert(&file).unwrap()).get_pixel(10, 128), RED));
	file.splice(2..2, segment);
	let turned = decoded(&convert(&file).unwrap());
	assert!(close(*turned.get_pixel(128, 10), RED), "what was left is at the top");
	assert!(!close(*turned.get_pixel(10, 246), RED));
}

/// Red on the left, blue on the right.
fn halves() -> DynamicImage {
	image::RgbImage::from_fn(400, 400, |x, _| {
		image::Rgb(if x < 200 { [200, 10, 10] } else { [10, 10, 200] })
	})
	.into()
}

#[test]
fn other_and_damaged_files_are_refused() {
	let sample = DynamicImage::from(picture(20, 20, RED).into_rgb8());
	let others = [
		ImageFormat::Gif,
		ImageFormat::Bmp,
		ImageFormat::Tiff,
		ImageFormat::Qoi,
		ImageFormat::Pnm,
	];
	// A name says nothing, only the content does.
	let mut files: Vec<_> = others.map(|format| encoded(&sample, format)).into();
	files.push(encoded(&picture(20, 20, RED), ImageFormat::Ico));
	files.extend([
		Vec::new(),
		b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>".to_vec(),
		b"<html>".to_vec(),
		vec![0; 100],
	]);
	for file in files {
		let refused = convert(&file).unwrap_err();
		assert!(matches!(refused, IconError::Format), "{refused:?}: {:?}", file.get(..8));
	}
	let noise = RgbaImage::from_fn(300, 300, |x, y| {
		Rgba([(x * y) as u8, (x ^ y) as u8, (x * 7) as u8, 255])
	});
	for format in [ImageFormat::Png, ImageFormat::WebP] {
		let whole = encoded(&noise.clone().into(), format);
		for end in [16, 40, whole.len() / 2] {
			let refused = convert(&whole[..end]).unwrap_err();
			assert!(
				matches!(refused, IconError::Broken(_)),
				"{format:?}, {end}: {refused:?}"
			);
		}
	}
	// One picture in the clothes of another.
	let disguised = [b"\x89PNG\r\n\x1a\n", &encoded(&sample, ImageFormat::Gif)[..]].concat();
	assert!(matches!(convert(&disguised), Err(IconError::Broken(_))));
}

#[test]
fn a_picture_that_would_take_too_much_memory_is_refused_unread() {
	let small = red(8);
	for (width, height, bits) in [
		(MAX_SIDE + 1, 1, 8),
		(1, MAX_SIDE + 1, 8),
		(u32::MAX >> 1, u32::MAX >> 1, 8),
		(8000, 5001, 8),
		// Twice the bytes for each pixel.
		(6000, 5000, 16),
	] {
		let refused = convert(&claiming(&small, width, height, bits)).unwrap_err();
		assert!(
			matches!(refused, IconError::TooLarge),
			"{width} x {height}: {refused:?}"
		);
	}
	// The size is fine, and the content is not there.
	assert!(matches!(
		convert(&claiming(&small, 8000, 5000, 8)),
		Err(IconError::Broken(_))
	));
}

#[test]
fn an_animation_shows_its_first_picture() {
	let (first, second) = (red(40), encoded(&picture(40, 40, [10, 200, 10, 255]), ImageFormat::Png));
	let pixels = |png: &[u8]| -> Vec<u8> {
		let parts = chunks(png).into_iter().filter(|(kind, _)| kind == b"IDAT");
		parts.flat_map(|(_, data)| data).collect()
	};
	let number = |number: u32| number.to_be_bytes();
	let frame = |sequence: u32| {
		let sizes = [number(sequence), number(40), number(40), number(0), number(0)].concat();
		chunk(b"fcTL", &[&sizes[..], &[0, 10, 0, 100, 0, 0]].concat())
	};
	let file = [
		first[..8].to_vec(),
		chunk(b"IHDR", &chunks(&first)[0].1),
		chunk(b"acTL", &[number(2), number(0)].concat()),
		frame(0),
		chunk(b"IDAT", &pixels(&first)),
		frame(1),
		chunk(b"fdAT", &[&number(2)[..], &pixels(&second)].concat()),
		chunk(b"IEND", b""),
	]
	.concat();
	let icon = decoded(&convert(&file).unwrap());
	assert!(icon.pixels().all(|pixel| close(*pixel, RED)));
}

#[test]
fn only_what_pyroshine_stored_is_shown() {
	let pc = pc();
	let icon = pc.consoles.add_picture(&red(50)).unwrap();
	let id = pc.console("Alex", Some(&icon));
	let png = pc.consoles.icon(&id).unwrap();
	let mode = |path: &Path| path.symlink_metadata().unwrap().permissions().mode() & 0o777;
	let path = pc.path(&icon);
	assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));

	// Another picture, a longer file and a link, in its place.
	let other = convert(&encoded(&picture(9, 9, [1, 2, 3, 255]), ImageFormat::Png)).unwrap();
	for content in [other, vec![0; LONGEST as usize + 1], Vec::new()] {
		std::fs::write(&path, content).unwrap();
		assert_eq!(pc.consoles.icon(&id), None);
	}
	let elsewhere = pc.folder.path().join("elsewhere.png");
	std::fs::write(&elsewhere, &png).unwrap();
	std::fs::remove_file(&path).unwrap();
	std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
	assert_eq!(pc.consoles.icon(&id), None);

	// Uploaded again, it is there again, and what the link led to is untouched.
	assert_eq!(pc.consoles.add_picture(&red(50)).unwrap(), icon);
	assert_eq!(pc.consoles.icon(&id).as_ref(), Some(&png));
	assert!(!path.is_symlink() && std::fs::read(&elsewhere).unwrap() == png);

	for wrong in [
		"picture:",
		"picture:../state",
		"../state",
		"Star",
		"",
		&format!("{PICTURE}{}", "A".repeat(64)),
	] {
		assert!(
			!is_icon(wrong) && pc.consoles.picture_of(wrong, None).is_none(),
			"{wrong}"
		);
	}
}

#[test]
fn a_link_in_the_place_of_the_folder_is_not_followed() {
	let pc = pc();
	let elsewhere = pc.folder.path().join("elsewhere");
	std::fs::create_dir(&elsewhere).unwrap();
	let png = convert(&red(50)).unwrap();
	let hash = hex::encode(Sha256::digest(&png));
	std::fs::write(elsewhere.join(format!("{hash}.png")), &png).unwrap();
	std::os::unix::fs::symlink(&elsewhere, pc.folder.path().join(FOLDER)).unwrap();
	assert_eq!(pc.consoles.picture_of(&format!("{PICTURE}{hash}"), None), None);
	assert!(matches!(pc.consoles.add_picture(&red(60)), Err(IconError::Storage(_))));
	pc.consoles.drop_pictures(None);
	assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
}

#[test]
fn nothing_that_a_program_in_a_console_writes_is_an_icon() {
	let pc = pc();
	let id = pc.console("Alex", None);
	let png = convert(&red(50)).unwrap();
	let name = format!("{}.png", hex::encode(Sha256::digest(&png)));
	let home = pc.consoles.home(&id);
	let own = [
		home.clone(),
		home.join(FOLDER),
		pc.consoles.layers(&id),
		pc.consoles.layers(&id).join(FOLDER),
	];
	for folder in own {
		std::fs::create_dir_all(&folder).unwrap();
		for name in [name.as_str(), "icon.png", "icon", "alex.png"] {
			std::fs::write(folder.join(name), &png).unwrap();
		}
	}
	assert_eq!(pc.consoles.icon(&id), None);
	let named = format!("{PICTURE}{}", name.trim_end_matches(".png"));
	assert_eq!(pc.consoles.picture_of(&named, None), None);
	assert!(pc.give(&id, Some(&named)).is_err());
	assert!(pc.files().is_empty());
}

#[test]
fn a_picture_goes_with_the_last_console_that_has_it() {
	let pc = pc();
	let (first, second) = (
		pc.consoles.add_picture(&red(50)).unwrap(),
		pc.consoles
			.add_picture(&encoded(&picture(9, 9, [1, 2, 3, 255]), ImageFormat::Png))
			.unwrap(),
	);
	let id = pc.console("Alex", Some(&first));
	let shown = pc.consoles.icon(&id);
	assert!(shown.is_some());

	// It stays through a reset and another name, and a copy has it too, from when it began.
	pc.consoles.reset(&id, true).unwrap().delete();
	let mut settings = pc.consoles.record(&id).unwrap().settings;
	settings.name = "Alexis".into();
	pc.consoles.change(&id, settings).unwrap();
	assert_eq!(pc.consoles.icon(&id), shown);
	let copy = serde_json::from_value(serde_json::json!({ "name": "Copy" })).unwrap();
	let copy = pc.consoles.begin_copy(&id, copy).unwrap();
	pc.give(&id, Some(&second)).unwrap();
	let (copied, removed) = copy.run(&|| false);
	removed.delete();
	let copied = copied.unwrap().id;
	assert_eq!(pc.consoles.icon(&copied), shown);
	assert_ne!(pc.consoles.icon(&id), shown);
	assert_eq!(pc.files().len(), 2);

	pc.consoles.set_main_icon(Some(first.clone())).unwrap();
	pc.consoles.remove(&copied, false).unwrap().delete();
	assert_eq!(pc.consoles.icon(HOST_CONSOLE), shown, "somebody still has it");
	pc.consoles.set_main_icon(None).unwrap();
	assert_eq!(pc.files(), [file(&second)]);
	pc.give(&id, None).unwrap();
	assert_eq!((pc.files().len(), pc.consoles.icon(&id)), (0, None));

	let third = pc.consoles.add_picture(&red(50)).unwrap();
	pc.give(&id, Some(&third)).unwrap();
	pc.consoles.remove(&id, false).unwrap().delete();
	assert!(pc.files().is_empty());
}

#[test]
fn a_picture_that_nobody_chose_goes_after_a_while() {
	let pc = pc();
	let upload = |shade: u8| {
		let picture = picture(9, 9, [shade, 0, 0, 255]);
		pc.consoles.add_picture(&encoded(&picture, ImageFormat::Png)).unwrap()
	};
	let used = upload(1);
	let id = pc.console("Alex", Some(&used));
	let (old, new, odd) = (upload(2), upload(3), upload(4));
	pc.age(&used, 2 * PENDING);
	pc.age(&old, 2 * PENDING);
	// From before the clock was set back.
	let ahead = std::fs::File::options().write(true).open(pc.path(&odd)).unwrap();
	ahead.set_modified(SystemTime::now() + 2 * PENDING).unwrap();
	std::fs::write(pc.path(&used).with_file_name(".pyroshine-half"), "x").unwrap();
	assert!(pc.consoles.leftovers().is_empty());
	let mut left = [file(&used), file(&new)];
	left.sort();
	assert_eq!(pc.files(), left);
	// Too late for the dialog that it was uploaded for.
	assert!(
		pc.give(&id, Some(&old))
			.unwrap_err()
			.to_string()
			.contains("Choose it again")
	);
	for shade in 10..60 {
		upload(shade);
	}
	assert_eq!(pc.files().len(), MAX_PENDING + 1);
	assert!(pc.consoles.icon(&id).is_some());
}

#[test]
fn an_icon_that_this_version_does_not_know_is_kept_and_shows_the_letter() {
	let pc = pc();
	let gone = format!("{PICTURE}{}", "a".repeat(64));
	for unknown in ["volcano-2", &gone] {
		let settings = ConsoleSettings {
			icon: Some(unknown.into()),
			..serde_json::from_value(
				serde_json::json!({ "name": unknown[..9], "view": "short", "shared_games": "all" }),
			)
			.unwrap()
		};
		// As a backup of another PC, or of a newer version.
		pc.consoles.restore("alex", &settings, None).unwrap();
		assert_eq!(pc.consoles.icon("alex"), None);
		let renamed = ConsoleSettings {
			name: "Alex".into(),
			..pc.consoles.record("alex").unwrap().settings
		};
		pc.consoles.change("alex", renamed).unwrap();
		let text = std::fs::read_to_string(pc.folder.path().join("state.toml")).unwrap();
		assert!(text.contains(&format!("icon = \"{unknown}\"")), "{text}");
	}
	pc.consoles.restore_main_icon("volcano-2").unwrap();
	assert_eq!(pc.consoles.icon(HOST_CONSOLE), None);
	assert!(pc.consoles.restore_main_icon("../x").is_err() && pc.consoles.set_main_icon(Some("../x".into())).is_err());
	assert!(pc.consoles.icon("nobody").is_none());
	// Something that is no icon at all.
	pc.consoles
		.state
		.change_console("alex", |record| {
			record.insert("icon".into(), 5.into());
			Ok(())
		})
		.unwrap();
	assert_eq!(pc.consoles.record("alex").unwrap().settings.icon, None);
}
