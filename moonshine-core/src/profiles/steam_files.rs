//! Steam's files in a profile: reading them, and small changes to the list of library folders
//! and the manifest of a shared game. What Steam or a newer version of it wrote stays as it is.
//!
//! The text format is Valve's KeyValues: quoted names, each with a quoted value or a block in
//! braces. A game can write anything into these files, so each step of reading them goes on in
//! the text or ends, and there are limits to what is read.

use std::borrow::Cow;
use std::ops::Range;
use std::path::PathBuf;

/// The longest manifest that is read, in bytes. Usual ones have a few KiB.
pub(crate) const LONGEST_MANIFEST: u64 = 1 << 20;
/// The same for the list of library folders, which names every app.
pub(crate) const LONGEST_LIST: u64 = 4 << 20;
/// The same for the list of non-Steam games.
pub(crate) const LONGEST_SHORTCUTS: u64 = 16 << 20;

/// The most apps that are read of one library.
pub(crate) const MOST_APPS: usize = 20_000;

/// The most bytes of manifests that are read of one library. Real ones have some 10 MiB together.
pub(crate) const MOST_MANIFEST_BYTES: u64 = 256 << 20;

/// The app whose manifest is called `name`. Only as Steam writes the number, so that an app has one
/// manifest.
pub(crate) fn app_of(name: &str) -> Option<u32> {
	let text = name.strip_prefix("appmanifest_")?.strip_suffix(".acf")?;
	let app: u32 = text.parse().ok()?;
	(app.to_string() == text).then_some(app)
}

/// A name in a block, by its place in the text.
#[derive(Clone, Debug)]
pub(super) struct Entry {
	pub name: Range<usize>,
	pub value: Value,
	/// From the name to the end of the value.
	pub all: Range<usize>,
}

#[derive(Clone, Debug)]
pub(super) enum Value {
	/// Between the quotes.
	Text(Range<usize>),
	/// Between the braces.
	Block(Range<usize>),
}

enum Token {
	Text(Range<usize>),
	Open,
	Close,
}

/// The next token in `text` from `at`, with where it starts and ends.
fn token(text: &str, mut at: usize) -> Option<(Token, Range<usize>)> {
	let bytes = text.as_bytes();
	loop {
		match text[at..].chars().next()? {
			'/' if bytes.get(at + 1) == Some(&b'/') => {
				at += text[at..].find('\n')?;
			},
			'{' => return Some((Token::Open, at..at + 1)),
			'}' => return Some((Token::Close, at..at + 1)),
			'"' => {
				let start = at + 1;
				let mut end = start;
				while *bytes.get(end)? != b'"' {
					end += if bytes[end] == b'\\' { 2 } else { 1 };
				}
				return Some((Token::Text(start..end), at..end + 1));
			},
			space if space.is_whitespace() => at += space.len_utf8(),
			// Neither a space nor a sign, so the word has at least this character.
			_ => {
				let length = text[at..].find(|c: char| c.is_whitespace() || "{}\"".contains(c));
				let end = length.map_or(text.len(), |length| at + length);
				return Some((Token::Text(at..end), at..end));
			},
		}
	}
}

/// Steam's files have a handful of blocks inside each other.
const DEEPEST: usize = 16;
/// The most entries of one block. The largest is the list of a library's apps.
const MOST_ENTRIES: usize = 100_000;

/// The entries from `at` to the end of their block, and where that is. `None` when the text is
/// not complete.
pub(super) fn entries(text: &str, at: usize) -> Option<(Vec<Entry>, usize)> {
	block(text, at, DEEPEST)
}

fn block(text: &str, mut at: usize, deeper: usize) -> Option<(Vec<Entry>, usize)> {
	let mut entries = Vec::new();
	loop {
		if entries.len() == MOST_ENTRIES {
			return None;
		}
		let (name, place) = match token(text, at) {
			Some((Token::Text(name), place)) => (name, place),
			Some((Token::Close, place)) => return Some((entries, place.start)),
			Some((Token::Open, _)) | None => return None,
		};
		let (value, end) = match token(text, place.end)? {
			(Token::Text(value), place) => (Value::Text(value), place.end),
			(Token::Open, place) => {
				let (_, close) = block(text, place.end, deeper.checked_sub(1)?)?;
				(Value::Block(place.end..close), close + 1)
			},
			(Token::Close, _) => return None,
		};
		entries.push(Entry {
			name,
			value,
			all: place.start..end,
		});
		at = end;
	}
}

/// The entries of the one block that such a file holds, and where the block ends.
pub(super) fn file(text: &str) -> Option<(Vec<Entry>, usize)> {
	let (Token::Text(_), name) = token(text, 0)? else {
		return None;
	};
	let (Token::Open, open) = token(text, name.end)? else {
		return None;
	};
	entries(text, open.end)
}

pub(super) fn unescaped(text: &str) -> Cow<'_, str> {
	if !text.contains('\\') {
		return text.into();
	}
	let mut result = String::new();
	let mut characters = text.chars();
	while let Some(character) = characters.next() {
		match character {
			'\\' => result.extend(characters.next()),
			character => result.push(character),
		}
	}
	result.into()
}

pub(super) fn escaped(text: &str) -> String {
	text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The library folders in a `libraryfolders.vdf`: the number that is each one's name, its path,
/// and where its entry is. `None` when the text is not such a file.
fn libraries(text: &str) -> Option<(Vec<(Entry, String)>, usize)> {
	let (all, end) = file(text)?;
	let mut libraries = Vec::new();
	for entry in all {
		// Older versions of Steam kept other values beside the folders.
		let Value::Block(block) = &entry.value else {
			continue;
		};
		if text[entry.name.clone()].parse::<u32>().is_err() {
			continue;
		}
		let (fields, _) = entries(text, block.start)?;
		let path = fields.iter().find_map(|field| match &field.value {
			Value::Text(value) if text[field.name.clone()].eq_ignore_ascii_case("path") => {
				Some(unescaped(&text[value.clone()]).into_owned())
			},
			_ => None,
		});
		libraries.push((entry, path?));
	}
	Some((libraries, end))
}

/// The paths in a `libraryfolders.vdf`, as Steam knows them. `None` when the text is not such a
/// file.
pub(crate) fn library_paths(text: &str) -> Option<Vec<PathBuf>> {
	let (libraries, _) = libraries(text)?;
	Some(libraries.into_iter().map(|(_, path)| path.into()).collect())
}

/// What a manifest says about an installed app.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Manifest {
	pub name: Option<String>,
	/// The name of its folder in `common`.
	pub folder: String,
	pub flags: u64,
	pub build: u64,
	pub size: Option<u64>,
	pub to_download: Option<u64>,
	pub downloaded: Option<u64>,
	/// The parts that are installed, with their versions, by ID.
	pub depots: Vec<(u64, u64)>,
}

impl Manifest {
	/// The longest name of a game. Clients show them.
	const LONGEST_NAME: usize = 512;

	/// `None` when `text` is not a manifest.
	pub fn read(text: &str) -> Option<Self> {
		let (fields, _) = file(text)?;
		let named = |field: &Entry, name: &str| text[field.name.clone()].eq_ignore_ascii_case(name);
		let value = |name: &str| {
			fields.iter().find_map(|field| match &field.value {
				Value::Text(value) if named(field, name) => Some(unescaped(&text[value.clone()])),
				_ => None,
			})
		};
		let number = |name: &str| value(name)?.parse().ok();
		let mut depots = Vec::new();
		let installed = fields.iter().find(|field| named(field, "InstalledDepots"));
		if let Some(Value::Block(block)) = installed.map(|field| &field.value) {
			for depot in entries(text, block.start)?.0 {
				let (Ok(id), Value::Block(block)) = (text[depot.name.clone()].parse(), &depot.value) else {
					continue;
				};
				let (parts, _) = entries(text, block.start)?;
				depots.extend(parts.iter().find_map(|part| match &part.value {
					Value::Text(value) if named(part, "manifest") => Some((id, text[value.clone()].parse().ok()?)),
					_ => None,
				}));
			}
			depots.sort_unstable();
		}
		let name = value("name").map(Cow::into_owned);
		if name.as_ref().is_some_and(|name| name.len() > Self::LONGEST_NAME) {
			return None;
		}
		Some(Self {
			name,
			folder: value("installdir")?.into_owned(),
			flags: number("StateFlags").unwrap_or_default(),
			build: number("buildid").unwrap_or_default(),
			size: number("SizeOnDisk"),
			to_download: number("BytesToDownload"),
			downloaded: number("BytesDownloaded"),
			depots,
		})
	}
}

/// The non-Steam games in a `shortcuts.vdf`: the ID and name of each. `None` when the bytes are
/// not such a file. It has the same structure as the text files, in binary.
pub(crate) fn shortcuts(bytes: &[u8]) -> Option<Vec<(u32, String)>> {
	const BLOCK: u8 = 0;
	const TEXT: u8 = 1;
	const NUMBER: u8 = 2;
	const LONG: u8 = 7;
	const END: u8 = 8;
	fn text<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
		let end = memchr::memchr(0, rest)?;
		let (text, after) = rest.split_at(end);
		*rest = &after[1..];
		Some(text)
	}
	let mut rest = bytes;
	let (mut depth, mut shortcuts) = (0, Vec::new());
	let (mut id, mut name) = (None, None);
	while let Some((&kind, after)) = rest.split_first() {
		rest = after;
		if kind == END {
			// Every shortcut is a block in the one block of the file.
			if depth == 2
				&& let (Some(id), Some(name)) = (id.take(), name.take())
			{
				shortcuts.push((id, name));
			}
			depth = usize::checked_sub(depth, 1).unwrap_or_default();
			continue;
		}
		let field = text(&mut rest)?;
		match kind {
			BLOCK => {
				depth += 1;
				if depth == 2 {
					(id, name) = (None, None);
				}
			},
			TEXT => {
				let value = text(&mut rest)?;
				if depth == 2 && field.eq_ignore_ascii_case(b"appname") {
					name = Some(String::from_utf8_lossy(value).into_owned());
				}
			},
			NUMBER => {
				let (value, after) = rest.split_first_chunk()?;
				rest = after;
				if depth == 2 && field.eq_ignore_ascii_case(b"appid") {
					id = Some(u32::from_le_bytes(*value));
				}
			},
			LONG => rest = rest.get(8..)?,
			_ => return None,
		}
	}
	(depth == 0).then_some(shortcuts)
}

fn library_entry(number: usize, path: &str) -> String {
	format!(
		"\t\"{number}\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t\t\"label\"\t\t\"\"\n\t\t\"apps\"\n\t\t{{\n\t\t}}\n\t}}\n",
		escaped(path)
	)
}

/// A `libraryfolders.vdf` with only Steam's own folder.
pub(super) fn new_library_list(steam: &str) -> String {
	format!("\"libraryfolders\"\n{{\n{}}}\n", library_entry(0, steam))
}

/// `text`, a `libraryfolders.vdf`, with the libraries at `add` and without the ones at `remove`.
/// The first library is Steam's own and always stays. `None` when the text is not such a file.
pub(super) fn change_library_list(text: &str, add: &[String], remove: &[String]) -> Option<String> {
	let (listed, end) = libraries(text)?;
	let mut result = String::new();
	let (mut copied, mut number) = (0, 0);
	for (index, (entry, path)) in listed.iter().enumerate() {
		if index > 0 && remove.contains(path) {
			result.push_str(text[copied..entry.all.start].trim_end_matches([' ', '\t']));
			copied = entry.all.end;
			// The rest of its line.
			let rest = &text[copied..];
			copied += rest.len() - rest.trim_start_matches([' ', '\t', '\r']).len();
			copied += usize::from(text[copied..].starts_with('\n'));
			continue;
		}
		// Steam counts them without a gap.
		result.push_str(&text[copied..entry.name.start]);
		result.push_str(&number.to_string());
		copied = entry.name.end;
		number += 1;
	}
	result.push_str(&text[copied..end]);
	for path in add {
		if !listed.iter().any(|(_, known)| known == path) {
			if !result.ends_with('\n') {
				result.push('\n');
			}
			result.push_str(&library_entry(number, path));
			number += 1;
		}
	}
	result.push_str(&text[end..]);
	Some(result)
}

/// The manifest `text` of an installed game as Steam writes it when nothing is left to do. An
/// update that the shared library's Steam has begun is not the profile's: its download is not
/// there. `None` when the text is not a manifest.
pub(super) fn settled(text: &str) -> Option<String> {
	const INSTALLED: &str = "4";
	let (fields, _) = file(text)?;
	let value = |name: &str| {
		fields.iter().find_map(|field| match &field.value {
			Value::Text(value) if text[field.name.clone()].eq_ignore_ascii_case(name) => Some(value.clone()),
			_ => None,
		})
	};
	let flags = value("StateFlags")?;
	if &text[flags.clone()] == INSTALLED {
		return Some(text.to_string());
	}
	let build = value("buildid").map_or("0", |build| &text[build]);
	let mut changes = vec![(flags, INSTALLED)];
	changes.extend(value("TargetBuildID").map(|target| (target, build)));
	for size in [
		"BytesToDownload",
		"BytesDownloaded",
		"BytesToStage",
		"BytesStaged",
		"StagingSize",
	] {
		changes.extend(value(size).map(|size| (size, "0")));
	}
	let staged = fields
		.iter()
		.find(|field| text[field.name.clone()].eq_ignore_ascii_case("StagedDepots"));
	changes.extend(staged.map(|field| (field.all.clone(), "")));
	changes.sort_by_key(|(place, _)| place.start);
	let mut result = text.to_string();
	for (place, new) in changes.into_iter().rev() {
		result.replace_range(place, new);
	}
	Some(result)
}

#[cfg(test)]
mod tests {
	use super::*;

	const LIST: &str = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"/home/admin/.local/share/Steam\"\n\t\t\"contentid\"\t\t\"85\"\n\t\t\"apps\"\n\t\t{\n\t\t\t\"10\"\t\t\"7\"\n\t\t}\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"/mnt/a\"\n\t}\n\t\"2\"\n\t{\n\t\t\"path\"\t\t\"/mnt/b\"\n\t}\n}\n";

	fn paths(text: &str) -> Vec<(String, String)> {
		let (listed, _) = libraries(text).unwrap();
		listed
			.into_iter()
			.map(|(entry, path)| (text[entry.name].to_string(), path))
			.collect()
	}

	fn numbered(paths: &[&str]) -> Vec<(String, String)> {
		let numbers = 0..paths.len();
		numbers
			.map(|number| (number.to_string(), paths[number].to_string()))
			.collect()
	}

	#[test]
	fn an_app_has_one_manifest() {
		assert_eq!(app_of("appmanifest_7.acf"), Some(7));
		assert_eq!(app_of("appmanifest_0.acf"), Some(0));
		for name in ["007", "+7", "-7", " 7", "", "4294967296", "7.acf"] {
			assert_eq!(app_of(&format!("appmanifest_{name}.acf")), None, "{name}");
		}
	}

	#[test]
	fn libraries_are_added_once_and_removed_without_a_gap() {
		let own = "/home/admin/.local/share/Steam";
		assert_eq!(paths(LIST), numbered(&[own, "/mnt/a", "/mnt/b"]));
		assert_eq!(change_library_list(LIST, &["/mnt/a".into()], &[]).unwrap(), LIST);

		let added = change_library_list(LIST, &["/mnt/\"c\"\\d".into()], &["/mnt/a".into()]).unwrap();
		assert_eq!(paths(&added), numbered(&[own, "/mnt/b", "/mnt/\"c\"\\d"]));
		// What Steam knows of the others stays.
		assert!(added.starts_with(&LIST[..LIST.find("\t\"1\"").unwrap()]), "{added}");
		let back = change_library_list(&added, &[], &["/mnt/\"c\"\\d".into()]).unwrap();
		assert_eq!(paths(&back), numbered(&[own, "/mnt/b"]));
		assert_eq!(change_library_list(&back, &[], &[own.into()]).unwrap(), back);

		let new = change_library_list(&new_library_list(own), &["/mnt/a".into()], &[]).unwrap();
		assert_eq!(paths(&new), numbered(&[own, "/mnt/a"]));
		// The scanners read it too.
		let folder = tempfile::tempdir().unwrap();
		std::fs::create_dir(folder.path().join("steamapps")).unwrap();
		std::fs::write(folder.path().join("steamapps/libraryfolders.vdf"), new).unwrap();
		let steam = steamlocate::SteamDir::from_dir(folder.path()).unwrap();
		assert_eq!(steam.library_paths().unwrap().len(), 2);
	}

	#[test]
	fn an_unfinished_file_is_refused() {
		for length in 0..LIST.len() - 2 {
			assert_eq!(change_library_list(&LIST[..length], &["/mnt/c".into()], &[]), None);
		}
		for text in [
			"",
			"{",
			"\"a\"",
			"\"a\" { } }",
			"\"libraryfolders\" { \"0\" { \"label\" \"\" } }",
		] {
			let changed = change_library_list(text, &[], &[]);
			assert!(
				changed.is_none() || changed.as_deref() == Some(text),
				"{text}: {changed:?}"
			);
		}
		let deep = format!("\"a\" {}", "{ \"0\" ".repeat(100_000));
		assert_eq!(change_library_list(&deep, &[], &[]), None);
	}

	/// Games can write these files. Whatever is in them, reading them ends, and soon.
	#[test]
	fn hostile_files_are_read_to_an_end() {
		let mut hostile = Vec::new();
		// White space that is no ASCII white space, or none for Rust.
		for space in ["\u{a0}", "\u{0b}", "\u{85}", "\u{2003}", "\u{feff}", "\0"] {
			hostile.push(format!("\"libraryfolders\" {{ {space} }}"));
			hostile.push(format!(
				"{space}\"libraryfolders\"{space}{{{space}\"0\"{space}{{{space}"
			));
			hostile.push(format!("a{space}{{ b{space}c{space}}}"));
		}
		hostile.push("{".repeat(1_000_000));
		hostile.push("}".repeat(1_000_000));
		hostile.push(format!("\"a\" {{ {}", "\"b\" { ".repeat(300_000)));
		hostile.push(format!("\"a\" {{ {} }}", "b c ".repeat(500_000)));
		hostile.push(format!(
			"\"a\" {{ \"0\" {{ \"path\" \"{}\" }} }}",
			"x".repeat(3_000_000)
		));
		hostile.push("x".repeat(3_000_000));
		hostile.push(format!("\"{}", "\\".repeat(3_000_001)));
		hostile.push("/".repeat(1_000_000));
		hostile.push("\"a\" { // no end".into());
		let (done, finished) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			for text in hostile {
				let _ = change_library_list(&text, &["/mnt/a".into()], &["/mnt/b".into()]);
				let _ = settled(&text);
			}
			done.send(())
		});
		finished
			.recv_timeout(std::time::Duration::from_secs(20))
			.expect("every one of them ends");
	}

	#[test]
	fn an_update_that_waits_stays_with_the_shared_library() {
		let manifest = |flags, target, sizes: &str| {
			format!(
				"\"AppState\"\n{{\n\t\"appid\"\t\t\"10\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"buildid\"\t\t\"7\"\n{sizes}\t\"TargetBuildID\"\t\t\"{target}\"\n\t\"InstalledDepots\"\n\t{{\n\t}}\n}}\n"
			)
		};
		let installed = manifest("4", "7", "\t\"BytesToDownload\"\t\t\"3\"\n");
		assert_eq!(settled(&installed).unwrap(), installed);
		let updating = manifest(
			"1030",
			"8",
			"\t\"BytesToDownload\"\t\t\"900\"\n\t\"BytesDownloaded\"\t\t\"300\"\n\t\"StagedDepots\"\n\t{\n\t\t\"11\"\n\t\t{\n\t\t\t\"manifest\"\t\t\"5\"\n\t\t}\n\t}\n",
		);
		let expected = manifest(
			"4",
			"7",
			"\t\"BytesToDownload\"\t\t\"0\"\n\t\"BytesDownloaded\"\t\t\"0\"\n\t\n",
		);
		assert_eq!(settled(&updating).unwrap(), expected);
		assert_eq!(settled(&updating[..60]), None);
	}
}
