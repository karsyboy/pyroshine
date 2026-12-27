//! Small changes to Steam's text files in a console: the list of its library folders, and the
//! manifest of a shared game. What Steam or a newer version of it wrote stays as it is.
//!
//! The format is Valve's KeyValues: quoted names, each with a quoted value or a block in braces.

use std::borrow::Cow;
use std::ops::Range;

/// A name in a block, by its place in the text.
#[derive(Clone, Debug)]
struct Entry {
	name: Range<usize>,
	value: Value,
	/// From the name to the end of the value.
	all: Range<usize>,
}

#[derive(Clone, Debug)]
enum Value {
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
		match bytes.get(at)? {
			b'/' if bytes.get(at + 1) == Some(&b'/') => {
				at += text[at..].find('\n')?;
			},
			b'{' => return Some((Token::Open, at..at + 1)),
			b'}' => return Some((Token::Close, at..at + 1)),
			b'"' => {
				let start = at + 1;
				let mut end = start;
				while *bytes.get(end)? != b'"' {
					end += if bytes[end] == b'\\' { 2 } else { 1 };
				}
				return Some((Token::Text(start..end), at..end + 1));
			},
			byte if byte.is_ascii_whitespace() => at += 1,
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

/// The entries from `at` to the end of their block, and where that is. `None` when the text is
/// not complete.
fn entries(text: &str, at: usize) -> Option<(Vec<Entry>, usize)> {
	block(text, at, DEEPEST)
}

fn block(text: &str, mut at: usize, deeper: usize) -> Option<(Vec<Entry>, usize)> {
	let mut entries = Vec::new();
	loop {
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
fn file(text: &str) -> Option<(Vec<Entry>, usize)> {
	let (Token::Text(_), name) = token(text, 0)? else {
		return None;
	};
	let (Token::Open, open) = token(text, name.end)? else {
		return None;
	};
	entries(text, open.end)
}

fn unescaped(text: &str) -> Cow<'_, str> {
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

fn escaped(text: &str) -> String {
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
/// update that the shared library's Steam has begun is not the console's: its download is not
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
