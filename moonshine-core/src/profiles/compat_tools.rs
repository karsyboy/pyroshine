//! Which Proton version, or other compatibility tool, Steam runs a shared game with.
//!
//! A person can force one for a game in Steam's properties of it. Steam then installs the game's
//! Windows files, also of a game that has a Linux version. The shared library has the files that go
//! with the choice in the PC's Steam, so the profile's Steam needs the same choice: without it, it
//! would download the other version of the whole game.
//!
//! Both have the choices in `config/config.vdf`, which programs in the sandbox can write. A choice in
//! the profile is only changed while it is the one that Pyroshine wrote.
//!
//! The PC's choice for all other games (the entry `0`) is not carried over. Steam uses it only for games
//! without a Linux version that Valve has not tested, and these have the same files with every Proton. As a
//! choice for one game it would count for more than Steam's own, and make Steam replace the files of
//! games that have a Linux version.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};

use super::libraries::{STEAM_FOLDERS, digest};
use super::steam_files::{Entry, Value, entries, escaped, file, unescaped};
use crate::untrusted::{Folder, is_inside, read_text};

const CONFIG: &str = "config.vdf";
/// The longest one that is read, in bytes. Usual ones have some 100 KiB.
const LONGEST_CONFIG: u64 = 16 << 20;
/// Where the choices are in it, below the block of the file.
const MAPPING: [&str; 4] = ["Software", "Valve", "Steam", "CompatToolMapping"];
/// The longest name or setting of a tool, in bytes.
const LONGEST_VALUE: usize = 512;
/// A file without choices. Steam adds the rest when it first writes it.
const NEW_CONFIG: &str = "\"InstallConfigStore\"\n{\n}\n";

/// The description of a custom tool, in its folder.
const TOOL_FILE: &str = "compatibilitytool.vdf";
const LONGEST_TOOL_FILE: u64 = 1 << 20;
/// Where Steam looks for custom tools of the system. Every profile sees `/usr`.
const SYSTEM_TOOLS: [&str; 2] = [
	"/usr/share/steam/compatibilitytools.d",
	"/usr/local/share/steam/compatibilitytools.d",
];

/// The choice for one game.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Choice {
	name: String,
	#[serde(default)]
	config: String,
	/// How much it counts beside Steam's own choices. A person's has 250.
	priority: u32,
}

impl Choice {
	/// Steam may write the priority anew.
	fn is(&self, other: &Self) -> bool {
		self.name == other.name && self.config == other.config
	}
}

/// By app ID, as Steam writes it.
type Choices = BTreeMap<String, Choice>;

/// What Pyroshine wrote to a profile's file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Given {
	/// Stands for the whole file, if Pyroshine made it and has not seen it changed by Steam since.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	created: Option<String>,
	/// Also of games whose choice the player changed or removed since, so that it stays like that.
	#[serde(default)]
	games: Choices,
}

impl Given {
	pub fn is_empty(&self) -> bool {
		*self == Self::default()
	}
}

/// The entry `name` in a block. Steam does not tell capital letters apart.
fn named<'a>(text: &str, entries: &'a [Entry], name: &str) -> Option<&'a Entry> {
	entries
		.iter()
		.find(|entry| text[entry.name.clone()].eq_ignore_ascii_case(name))
}

fn value(text: &str, entries: &[Entry], name: &str) -> Option<String> {
	match &named(text, entries, name)?.value {
		Value::Text(value) => Some(unescaped(&text[value.clone()]).into_owned()),
		Value::Block(_) => None,
	}
}

/// How far a file has the blocks of [`MAPPING`].
struct Mapping {
	/// How many of them are there.
	depth: usize,
	/// What is in the last one, and where that ends.
	entries: Vec<Entry>,
	end: usize,
}

/// `None` when the text is not such a file.
fn mapping(text: &str) -> Option<Mapping> {
	let (mut inside, mut end) = file(text)?;
	for (depth, name) in MAPPING.into_iter().enumerate() {
		let Some(entry) = named(text, &inside, name) else {
			return Some(Mapping {
				depth,
				entries: inside,
				end,
			});
		};
		let Value::Block(block) = &entry.value else {
			return None;
		};
		(inside, end) = entries(text, block.start)?;
	}
	Some(Mapping {
		depth: MAPPING.len(),
		entries: inside,
		end,
	})
}

/// The choices in a `config.vdf`. `None` when the text is not such a file.
fn choices(text: &str) -> Option<Choices> {
	let mapping = mapping(text)?;
	let mut choices = Choices::new();
	if mapping.depth < MAPPING.len() {
		return Some(choices);
	}
	for entry in &mapping.entries {
		let Value::Block(block) = &entry.value else {
			continue;
		};
		let (fields, _) = entries(text, block.start)?;
		let choice = Choice {
			name: value(text, &fields, "name").unwrap_or_default(),
			config: value(text, &fields, "config").unwrap_or_default(),
			priority: value(text, &fields, "priority")
				.and_then(|priority| priority.parse().ok())
				.unwrap_or_default(),
		};
		// Steam goes by the first one too.
		choices.entry(text[entry.name.clone()].to_string()).or_insert(choice);
	}
	Some(choices)
}

/// Whether the choice can be written to another file: it names a tool, in a usual way.
fn is_usable(choice: &Choice) -> bool {
	let is_plain = |value: &str| value.len() <= LONGEST_VALUE && !value.contains(char::is_control);
	!choice.name.is_empty() && is_plain(&choice.name) && is_plain(&choice.config)
}

/// The text of a block with `content`, as Steam writes it `depth` blocks deep.
fn block(name: &str, content: &str, depth: usize) -> String {
	let tabs = "\t".repeat(depth);
	format!("{tabs}\"{name}\"\n{tabs}{{\n{content}{tabs}}}\n")
}

fn choice_block(app: &str, choice: &Choice) -> String {
	let depth = MAPPING.len() + 1;
	let tabs = "\t".repeat(depth + 1);
	let content = format!(
		"{tabs}\"name\"\t\t\"{}\"\n{tabs}\"config\"\t\t\"{}\"\n{tabs}\"priority\"\t\t\"{}\"\n",
		escaped(&choice.name),
		escaped(&choice.config),
		choice.priority
	);
	block(app, &content, depth)
}

/// `text`, a `config.vdf`, with these choices, and without the ones that are `None`. All else stays
/// as it is. `None` when the text is not such a file.
fn change(text: &str, changes: &BTreeMap<String, Option<Choice>>) -> Option<String> {
	let mapping = mapping(text)?;
	let mut edits: Vec<(Range<usize>, String)> = Vec::new();
	let mut added = String::new();
	for (app, choice) in changes {
		let known = (mapping.depth == MAPPING.len()).then(|| named(text, &mapping.entries, app));
		match (known.flatten(), choice) {
			(Some(entry), Some(choice)) => {
				edits.push((entry.all.clone(), choice_block(app, choice).trim().to_string()));
			},
			(Some(entry), None) => {
				// With the rest of its lines.
				let start = text[..entry.all.start].trim_end_matches([' ', '\t']).len();
				let rest = text[entry.all.end..].trim_start_matches([' ', '\t', '\r']);
				let end = text.len() - rest.len() + usize::from(rest.starts_with('\n'));
				edits.push((start..end, String::new()));
			},
			(None, Some(choice)) => added.push_str(&choice_block(app, choice)),
			(None, None) => {},
		}
	}
	if !added.is_empty() {
		for depth in (mapping.depth..MAPPING.len()).rev() {
			added = block(MAPPING[depth], &added, depth + 1);
		}
		// Before the line that ends the block.
		let line = text[..mapping.end].trim_end_matches([' ', '\t']).len();
		if text[..line].ends_with('\n') {
			edits.push((line..line, added));
		} else {
			edits.push((mapping.end..mapping.end, format!("\n{added}")));
		}
	}
	edits.sort_by_key(|(place, _)| place.start);
	let mut result = text.to_string();
	for (place, new) in edits.into_iter().rev() {
		result.replace_range(place, &new);
	}
	Some(result)
}

/// Whether Steam installs the tool itself, in a profile as on the PC.
fn is_valves(name: &str) -> bool {
	if let Some(version) = name.strip_prefix("proton_") {
		let is_number = !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit());
		return is_number || ["experimental", "hotfix", "next"].contains(&version);
	}
	name == "legacysteamruntime" || name == "steamlinuxruntime" || name.starts_with("steamlinuxruntime_")
}

/// The names of the tools that a file describes and that are in the file's own folder.
fn described(text: &str) -> Option<Vec<String>> {
	let (inside, _) = file(text)?;
	let Value::Block(block) = &named(text, &inside, "compat_tools")?.value else {
		return None;
	};
	let mut names = Vec::new();
	for tool in entries(text, block.start)?.0 {
		let Value::Block(block) = &tool.value else {
			continue;
		};
		let path = value(text, &entries(text, block.start)?.0, "install_path");
		if path.is_some_and(|path| path == "." || is_inside(Path::new(&path))) {
			names.push(unescaped(&text[tool.name]).into_owned());
		}
	}
	Some(names)
}

/// The names of the custom tools in these folders. One behind a link is not among them, as the link
/// may lead nowhere in the profile.
fn custom_tools(folders: &[PathBuf]) -> BTreeSet<String> {
	let mut names = BTreeSet::new();
	for folder in folders {
		let Ok(real) = folder.canonicalize() else {
			continue;
		};
		for entry in std::fs::read_dir(&real).into_iter().flatten().flatten() {
			let path = entry.path().join(TOOL_FILE);
			if path.canonicalize().is_ok_and(|found| found.starts_with(&real))
				&& let Ok(text) = read_text(&path, LONGEST_TOOL_FILE)
			{
				names.extend(described(&text).unwrap_or_default());
			}
		}
	}
	names
}

/// Said once for each tool, and not with every sync.
fn report_invisible(app: &str, tool: &str) {
	static REPORTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
	let mut reported = REPORTED.lock().unwrap_or_else(PoisonError::into_inner);
	if reported.insert(tool.to_string()) {
		tracing::info!(
			app,
			tool,
			"Profiles do not see the compatibility tool that this PC's Steam uses for a shared game, so Steam chooses one there"
		);
	}
}

/// A profile whose choices are to be brought in step.
pub(super) struct Profile<'a> {
	pub home: &'a Path,
	pub host_home: &'a Path,
	/// Steam's folder, relative to `home`.
	pub steam: &'a Path,
	/// The folder with the PC's custom tools that the profile sees.
	pub tools: Option<PathBuf>,
	/// The shared games that the profile was given, by app ID.
	pub games: BTreeSet<String>,
	/// Whether the profile still has a game as it was given. If its Steam installed another version of
	/// it, a new choice would make Steam replace that.
	pub has_as_given: &'a dyn Fn(&str) -> bool,
}

impl Profile<'_> {
	/// Give the profile's Steam the PC's choices for its shared games. `known` is what this returned the
	/// last time. No session may run in the profile, as Steam writes the file when it ends. A file that
	/// cannot be read or written stays as it is: the games can be played without.
	pub fn carry(&self, known: &Given) -> Given {
		if self.games.is_empty() && known.is_empty() {
			return Given::default();
		}
		let unchanged = |file: &str, error: io::Error| {
			tracing::warn!("Cannot carry over the compatibility tools of shared games: {file}: {error}");
			known.clone()
		};
		let pc = match self.of_the_pc() {
			Ok(Some(pc)) => pc,
			Ok(None) => return known.clone(),
			Err(error) => return unchanged("this PC's Steam settings", error),
		};
		self.bring_in_step(&pc, known)
			.unwrap_or_else(|error| unchanged("the profile's Steam settings", error))
	}

	/// The choices in the PC's Steam. `None` when it has no settings.
	fn of_the_pc(&self) -> io::Result<Option<Choices>> {
		if self.games.is_empty() {
			return Ok(Some(Choices::new()));
		}
		let mut folders = STEAM_FOLDERS.iter().map(|folder| self.host_home.join(folder));
		let Some(steam) = folders.find(|folder| folder.join("steamapps").is_dir()) else {
			return Ok(None);
		};
		match read_text(&steam.join("config").join(CONFIG), LONGEST_CONFIG) {
			Ok(text) => choices(&text).map(Some).ok_or_else(incomplete),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(error) => Err(error),
		}
	}

	fn bring_in_step(&self, pc: &Choices, known: &Given) -> io::Result<Given> {
		let name = OsStr::new(CONFIG);
		let path = self.steam.join("config");
		let home = Folder::open(self.home)?;
		let folder = home.walk(&path)?;
		let found = folder.as_ref().map(|folder| folder.find(name)).transpose()?.flatten();
		let text = match &folder {
			Some(folder) => folder.read(name, LONGEST_CONFIG)?,
			None => None,
		};
		let text = text.map(String::from_utf8).transpose().map_err(io::Error::other)?;
		let (new, given) = self.changed(pc, text.as_deref(), known).ok_or_else(incomplete)?;
		if let Some(new) = new {
			let folder = match folder {
				Some(folder) => folder,
				None => home.make(&path)?,
			};
			// It has the sign-in, so a crash must not leave half of it.
			let mode = found.map_or(0o600, |found| found.mode() & 0o777);
			folder.write(name, new.as_bytes(), mode, true)?;
		}
		Ok(given)
	}

	/// The new text of the profile's file, if it is to be written, and what is given then. `None` when
	/// `text` is not such a file.
	fn changed(&self, pc: &Choices, text: Option<&str>, known: &Given) -> Option<(Option<String>, Given)> {
		// Before Steam first ran, the file is Pyroshine's alone and is made anew.
		let text = text.filter(|text| known.created.as_ref() != Some(&digest(text)));
		let Some(text) = text else {
			let (changes, games) = self.decide(pc, &Choices::new(), &Choices::new());
			if games.is_empty() && known.created.is_none() {
				return Some((None, Given::default()));
			}
			let new = change(NEW_CONFIG, &changes)?;
			let created = Some(digest(&new));
			return Some((Some(new), Given { created, games }));
		};
		let own = choices(text)?;
		// Nothing is left of the file that Pyroshine made: Steam did not take it, and the player did
		// not remove the choices.
		let is_dropped = known.created.is_some() && !known.games.keys().any(|app| own.contains_key(app));
		let (changes, games) = if is_dropped {
			self.decide(pc, &own, &Choices::new())
		} else {
			self.decide(pc, &own, &known.games)
		};
		let new = if changes.is_empty() {
			None
		} else {
			Some(change(text, &changes)?)
		};
		Some((new, Given { created: None, games }))
	}

	/// What to change in a file with the choices `own`, and what is given then.
	fn decide(&self, pc: &Choices, own: &Choices, known: &Choices) -> (BTreeMap<String, Option<Choice>>, Choices) {
		let custom = OnceCell::new();
		let is_visible = |choice: &Choice| {
			let folders = || {
				let system = SYSTEM_TOOLS.iter().map(PathBuf::from);
				custom_tools(&self.tools.iter().cloned().chain(system).collect::<Vec<_>>())
			};
			is_valves(&choice.name) || custom.get_or_init(folders).contains(&choice.name)
		};
		let (mut changes, mut given) = (BTreeMap::new(), Choices::new());
		for app in self.games.iter().chain(known.keys()).collect::<BTreeSet<_>>() {
			let (mine, noted) = (own.get(app), known.get(app));
			let is_players = match (mine, noted) {
				(Some(mine), Some(noted)) => !mine.is(noted),
				(None, None) => false,
				_ => true,
			};
			if is_players {
				given.extend(noted.map(|noted| (app.clone(), noted.clone())));
				continue;
			}
			let theirs = pc
				.get(app)
				.filter(|choice| self.games.contains(app) && is_usable(choice));
			let wanted = theirs.and_then(|choice| {
				if is_visible(choice) {
					return Some(choice);
				}
				report_invisible(app, &choice.name);
				// The one from before keeps the same kind of files.
				noted.filter(|noted| is_visible(noted))
			});
			match (mine, wanted) {
				(Some(mine), Some(wanted)) if mine.is(wanted) => {},
				(None, None) => continue,
				(None, Some(_)) if !(self.has_as_given)(app) => continue,
				(_, wanted) => {
					changes.insert(app.clone(), wanted.cloned());
				},
			}
			given.extend(wanted.map(|wanted| (app.clone(), wanted.clone())));
		}
		(changes, given)
	}
}

fn incomplete() -> io::Error {
	io::Error::other("the file is not complete")
}

#[cfg(test)]
#[path = "compat_tools_tests.rs"]
mod tests;
