//! Reading, validating and persisting `config.toml` for the management API.
//!
//! Pyroshine never rewrites the configuration on its own (it only creates a
//! default file), so the file is user-authored and may carry comments and
//! formatting. A save therefore edits the user's TOML document in place:
//! only settings whose typed value changed are touched, unchanged
//! applications and scanners keep their original tables, and everything else
//! (comments, ordering, unknown keys) is preserved byte for byte.
//!
//! Every save is checked end to end before anything is written: the edited
//! document must parse back into exactly the configuration that was
//! submitted, and that configuration must pass the same validation as
//! startup. The file is then replaced atomically (synced staging file,
//! rename, directory sync) with its previous permissions.
//!
//! Configuration is read once at startup; nothing here reloads it. A save
//! reports whether the file now differs from the running configuration so the
//! UI can ask for a restart.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use moonshine_management::ManagementError;
use moonshine_management::dto::{ConfigDocument, ConfigIssue, FieldKind, SaveOutcome, ValidationReport};
use serde_json::Value;
use sha2::{Digest, Sha256};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike};

use super::schema::{APPLICATIONS, OVERRIDES, SCANNERS, config_schema};
use crate::config::Config;

/// Tables whose struct has no field defaults: when a save has to create one,
/// it is written complete or the file would no longer parse.
const COMPLETE_TABLES: &[&str] = &["webserver"];

pub(crate) struct ConfigStore {
	/// Path the daemon was started with.
	path: PathBuf,
	/// The configuration the daemon is running with, as read at startup.
	running: Value,
	/// Serializes saves so a revision check and its write cannot interleave.
	save: tokio::sync::Mutex<()>,
}

/// `[profiles]` as the prereleases of 0.27 called it. It is still read; a save gives it today's
/// name, because a file with both tables does not parse.
const FORMER_PROFILES: (&str, &str) = ("consoles", "profiles");

/// The file's current content.
struct Snapshot {
	text: String,
	revision: String,
	values: Value,
}

impl ConfigStore {
	pub(crate) fn open(path: PathBuf) -> Self {
		let running = read_snapshot(&path)
			.map(|snapshot| snapshot.values)
			.unwrap_or(Value::Null);
		Self {
			path,
			running,
			save: tokio::sync::Mutex::new(()),
		}
	}

	/// The configuration file as the daemon would read it now.
	pub(crate) fn document(&self) -> Result<ConfigDocument, ManagementError> {
		let snapshot = read_snapshot(&self.path).map_err(ManagementError::Failed)?;
		let (writable, read_only_reason) = writability(&self.path);
		Ok(ConfigDocument {
			path: self.path.display().to_string(),
			revision: snapshot.revision,
			writable,
			read_only_reason,
			restart_required: snapshot.values != self.running,
			values: snapshot.values,
			defaults: config_json(&Config::default()),
		})
	}

	/// Validate `values` against the file without writing it.
	pub(crate) fn validate(&self, values: &str) -> Result<ValidationReport, ManagementError> {
		let current = read_snapshot(&self.path).map_err(ManagementError::Failed)?;
		Ok(match prepare(&current, values) {
			Ok(prepared) => ValidationReport {
				valid: true,
				issues: Vec::new(),
				restart_required: prepared.values != self.running,
				changed_paths: prepared.changed_paths,
			},
			Err(issues) => ValidationReport {
				valid: false,
				issues,
				changed_paths: Vec::new(),
				restart_required: false,
			},
		})
	}

	/// Validate and persist `values`. `base_revision` must be the revision the
	/// caller edited; a file changed since then is never overwritten.
	pub(crate) async fn save(&self, values: &str, base_revision: &str) -> Result<SaveOutcome, ManagementError> {
		let _save = self.save.lock().await;
		let (writable, reason) = writability(&self.path);
		if !writable {
			return Err(ManagementError::ReadOnly(
				reason.unwrap_or_else(|| "The configuration file cannot be written.".into()),
			));
		}
		let current = read_snapshot(&self.path).map_err(ManagementError::Failed)?;
		if current.revision != base_revision {
			return Err(ManagementError::Conflict(
				"The configuration file changed since it was loaded. Reload it and apply your changes again.".into(),
			));
		}
		let prepared = prepare(&current, values).map_err(|issues| {
			ManagementError::Invalid(
				issues
					.iter()
					.map(|issue| match &issue.path {
						Some(path) => format!("{path}: {}", issue.message),
						None => issue.message.clone(),
					})
					.collect::<Vec<_>>()
					.join("\n"),
			)
		})?;
		if prepared.changed_paths.is_empty() {
			return Ok(SaveOutcome {
				revision: current.revision,
				changed_paths: Vec::new(),
				restart_required: current.values != self.running,
			});
		}
		let path = self.path.clone();
		let text = prepared.text.clone();
		tokio::task::spawn_blocking(move || write_preserving_mode(&path, text.as_bytes()))
			.await
			.map_err(|e| ManagementError::Failed(format!("Saving the configuration failed: {e}")))?
			.map_err(|e| ManagementError::Failed(format!("Saving the configuration failed: {e}")))?;
		tracing::info!(
			path = %self.path.display(),
			changed = ?prepared.changed_paths,
			"Configuration saved through the management interface; restart Pyroshine to apply it"
		);
		Ok(SaveOutcome {
			revision: revision(&prepared.text),
			changed_paths: prepared.changed_paths,
			restart_required: prepared.values != self.running,
		})
	}
}

/// A validated edit, ready to be written.
#[derive(Debug)]
struct Prepared {
	text: String,
	values: Value,
	changed_paths: Vec<String>,
}

fn issue(path: Option<String>, message: impl Into<String>) -> ConfigIssue {
	ConfigIssue {
		path,
		message: message.into(),
	}
}

/// Check submitted values against the current file and produce the edited
/// document.
fn prepare(current: &Snapshot, values: &str) -> Result<Prepared, Vec<ConfigIssue>> {
	let submitted: Value =
		serde_json::from_str(values).map_err(|e| vec![issue(None, format!("Malformed configuration: {e}"))])?;
	let config: Config =
		serde_json::from_value(submitted).map_err(|e| vec![issue(None, format!("Invalid configuration: {e}"))])?;
	let values = config_json(&config);
	let changed_paths = changed_paths(&current.values, &values);

	let mut issues = Vec::new();
	if let Err(reason) = config.validate() {
		issues.push(issue(None, reason));
	}
	issues.extend(check_changed(&current.values, &values, &changed_paths));
	if !issues.is_empty() {
		return Err(issues);
	}

	let text = render(&current.text, &current.values, &config, &values).map_err(|e| vec![issue(None, e)])?;
	// The document is only written if it reads back as exactly what was
	// submitted; anything else would be silent corruption.
	let reread = parse(&text).map(|config| config_json(&config)).map_err(|e| {
		vec![issue(
			None,
			format!("Internal error: the edited file does not parse: {e}"),
		)]
	})?;
	if reread != values {
		return Err(vec![issue(
			None,
			"Internal error: the edited file does not reproduce the submitted configuration; nothing was written.",
		)]);
	}
	Ok(Prepared {
		text,
		values,
		changed_paths,
	})
}

fn parse(text: &str) -> Result<Config, String> {
	toml::from_str(text).map_err(|e| e.to_string())
}

fn config_json(config: &Config) -> Value {
	serde_json::to_value(config).expect("configuration serializes to JSON")
}

fn revision(text: &str) -> String {
	hex::encode(&Sha256::digest(text.as_bytes())[..16])
}

fn read_snapshot(path: &Path) -> Result<Snapshot, String> {
	let text = match std::fs::read_to_string(path) {
		Ok(text) => text,
		// Startup creates the file; a missing file reads as the defaults.
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
		Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
	};
	let config = parse(&text).map_err(|e| {
		format!(
			"{} is not a valid configuration; fix it in a text editor first: {e}",
			path.display()
		)
	})?;
	Ok(Snapshot {
		revision: revision(&text),
		values: config_json(&config),
		text,
	})
}

/// Settings whose values differ. List entries are reported per index.
fn changed_paths(old: &Value, new: &Value) -> Vec<String> {
	fn walk(old: &Value, new: &Value, prefix: &str, out: &mut Vec<String>) {
		match (old, new) {
			(Value::Object(a), Value::Object(b))
				if prefix != APPLICATIONS && prefix != SCANNERS && prefix != OVERRIDES =>
			{
				let mut keys: Vec<_> = a.keys().chain(b.keys()).collect();
				keys.sort();
				keys.dedup();
				for key in keys {
					let path = if prefix.is_empty() {
						key.clone()
					} else {
						format!("{prefix}.{key}")
					};
					walk(
						a.get(key).unwrap_or(&Value::Null),
						b.get(key).unwrap_or(&Value::Null),
						&path,
						out,
					);
				}
			},
			(Value::Array(a), Value::Array(b))
				if prefix == APPLICATIONS || prefix == SCANNERS || prefix == OVERRIDES =>
			{
				for index in 0..a.len().max(b.len()) {
					if a.get(index) != b.get(index) {
						out.push(format!("{prefix}[{index}]"));
					}
				}
			},
			(a, b) if a != b => out.push(prefix.to_string()),
			_ => {},
		}
	}
	let mut out = Vec::new();
	walk(old, new, "", &mut out);
	out
}

fn lookup<'a>(value: &'a Value, path: &str) -> &'a Value {
	path.split('.')
		.fold(value, |value, segment| value.get(segment).unwrap_or(&Value::Null))
}

fn check_range(path: String, value: &Value, kind: &FieldKind, issues: &mut Vec<ConfigIssue>) {
	let (min, max, optional) = match kind {
		FieldKind::Integer { min, max, optional, .. } | FieldKind::Number { min, max, optional, .. } => {
			(*min, *max, *optional)
		},
		FieldKind::Port => (1.0, 65535.0, false),
		_ => return,
	};
	match value.as_f64() {
		Some(number) if number.is_finite() && (min..=max).contains(&number) => {},
		Some(_) => issues.push(issue(Some(path), format!("must be between {min} and {max}"))),
		None if value.is_null() && optional => {},
		None => issues.push(issue(Some(path), "must be a number")),
	}
}

fn check_command(path: String, command: &Value, issues: &mut Vec<ConfigIssue>) {
	let first = command
		.as_array()
		.and_then(|command| command.first())
		.and_then(Value::as_str);
	if first.is_none_or(|program| program.trim().is_empty()) {
		issues.push(issue(Some(path), "needs an executable"));
	}
}

/// Checks applied to settings the edit changed. Values already in the file are
/// left alone: they are what the daemon accepts today.
fn check_changed(old: &Value, new: &Value, changed: &[String]) -> Vec<ConfigIssue> {
	let schema = config_schema();
	let mut issues = Vec::new();
	for field in &schema.fields {
		if changed.contains(&field.path) {
			check_range(field.path.clone(), lookup(new, &field.path), &field.kind, &mut issues);
		}
	}
	if changed.iter().any(|path| path.starts_with("stream.video.fec_"))
		&& lookup(new, "stream.video.fec_mode") == "auto"
		&& lookup(new, "stream.video.fec_min_percentage").as_u64()
			> lookup(new, "stream.video.fec_max_percentage").as_u64()
	{
		issues.push(issue(
			Some("stream.video.fec_max_percentage".into()),
			"must be at least the automatic minimum",
		));
	}

	let field_kind = |path: &str| {
		schema
			.fields
			.iter()
			.find(|field| field.path == path)
			.map(|field| &field.kind)
	};
	let old_items = |key: &str| old[key].as_array().cloned().unwrap_or_default();

	// Applications: changed entries are complete and their titles (which
	// derive client-visible IDs) are unique.
	let applications = new[APPLICATIONS].as_array().cloned().unwrap_or_default();
	let previous = old_items(APPLICATIONS);
	if let Some(FieldKind::Applications { item }) = field_kind(APPLICATIONS) {
		for (index, application) in applications.iter().enumerate() {
			if previous.contains(application) {
				continue;
			}
			let at = |key: &str| format!("{APPLICATIONS}[{index}].{key}");
			if application["title"]
				.as_str()
				.is_none_or(|title| title.trim().is_empty())
			{
				issues.push(issue(Some(at("title")), "is required"));
			}
			check_command(at("command"), &application["command"], &mut issues);
			for field in item {
				check_range(at(&field.path), &application[&field.path], &field.kind, &mut issues);
			}
		}
	}
	let mut titles: Vec<_> = applications
		.iter()
		.filter_map(|application| application["title"].as_str())
		.collect();
	titles.sort_unstable();
	for pair in titles.windows(2) {
		if pair[0] == pair[1] && changed.iter().any(|path| path.starts_with(APPLICATIONS)) {
			issues.push(issue(
				Some(APPLICATIONS.into()),
				format!("the title \"{}\" is used more than once", pair[0]),
			));
		}
	}

	// Scanners: changed entries have what their type needs to discover and launch.
	let previous = old_items(SCANNERS);
	if let Some(FieldKind::Scanners { variants }) = field_kind(SCANNERS) {
		for (index, scanner) in new[SCANNERS].as_array().cloned().unwrap_or_default().iter().enumerate() {
			if previous.contains(scanner) {
				continue;
			}
			let at = |key: &str| format!("{SCANNERS}[{index}].{key}");
			let Some(variant) = variants.iter().find(|variant| scanner["type"] == variant.id.as_str()) else {
				continue;
			};
			for field in &variant.fields {
				let value = &scanner[&field.path];
				match &field.kind {
					FieldKind::Command { .. } if field.required => check_command(at(&field.path), value, &mut issues),
					FieldKind::PathList { .. } if field.required => {
						if value.as_array().is_none_or(|paths| {
							paths.is_empty() || paths.iter().any(|path| path.as_str().is_none_or(str::is_empty))
						}) {
							issues.push(issue(Some(at(&field.path)), "needs at least one directory"));
						}
					},
					FieldKind::Path { .. } if field.required => {
						if value.as_str().is_none_or(|path| path.trim().is_empty()) {
							issues.push(issue(Some(at(&field.path)), "is required"));
						}
					},
					kind => check_range(at(&field.path), value, kind, &mut issues),
				}
			}
		}
	}
	issues
}

/// Apply the typed difference between `old` and `new` to the user's document.
fn render(original: &str, old: &Value, config: &Config, new: &Value) -> Result<String, String> {
	let mut document: DocumentMut = original
		.parse()
		.map_err(|e| format!("The configuration file is not valid TOML: {e}"))?;
	let serialized: DocumentMut = toml::to_string(config)
		.map_err(|e| format!("Cannot serialize the configuration: {e}"))?
		.parse()
		.map_err(|e| format!("Cannot serialize the configuration: {e}"))?;
	let (former, today) = FORMER_PROFILES;
	if !document.contains_key(today)
		&& let Some(table) = document.remove(former)
	{
		document.insert(today, table);
	}

	merge_table(document.as_table_mut(), false, serialized.as_item(), old, new, "")?;
	for key in [APPLICATIONS, SCANNERS, OVERRIDES] {
		let serialized = serialized.get(key).and_then(Item::as_array_of_tables);
		merge_list(document.as_table_mut(), false, serialized, key, &old[key], &new[key]);
	}
	Ok(document.to_string())
}

/// `inline` tells whether `target` is (inside) an inline table, where nested
/// tables must be inline too.
fn merge_table(
	target: &mut dyn TableLike,
	inline: bool,
	serialized: &Item,
	old: &Value,
	new: &Value,
	prefix: &str,
) -> Result<(), String> {
	let (Some(old_map), Some(new_map)) = (old.as_object(), new.as_object()) else {
		return Ok(());
	};
	let mut keys: Vec<_> = old_map.keys().chain(new_map.keys()).cloned().collect();
	keys.sort();
	keys.dedup();
	for key in keys {
		if prefix.is_empty() && (key == APPLICATIONS || key == SCANNERS || key == OVERRIDES) {
			continue;
		}
		let old_value = old_map.get(&key).unwrap_or(&Value::Null);
		let new_value = new_map.get(&key).unwrap_or(&Value::Null);
		if old_value == new_value {
			continue;
		}
		let path = if prefix.is_empty() {
			key.clone()
		} else {
			format!("{prefix}.{key}")
		};
		let serialized_item = serialized.get(key.as_str()).unwrap_or(&Item::None);
		if old_value.is_object() && new_value.is_object() {
			if target.get(&key).is_none() {
				let complete = COMPLETE_TABLES.contains(&path.as_str());
				let table = if complete {
					serialized_item.as_table().cloned().ok_or("missing serialized table")?
				} else {
					let mut table = Table::new();
					table.set_implicit(true);
					table
				};
				insert_table(target, inline, &key, table);
				if complete {
					continue;
				}
			}
			let child_inline = inline || target.get(&key).is_some_and(Item::is_inline_table);
			let child = target
				.get_mut(&key)
				.and_then(Item::as_table_like_mut)
				.ok_or_else(|| format!("{path} is not a table in the configuration file"))?;
			merge_table(child, child_inline, serialized_item, old_value, new_value, &path)?;
			continue;
		}
		if let Some(tables) = serialized_item.as_array_of_tables() {
			merge_list(target, inline, Some(tables), &key, old_value, new_value);
			continue;
		}
		match serialized_item.as_value() {
			None => {
				target.remove(&key);
			},
			Some(value) => {
				let mut value = value.clone();
				value.decor_mut().clear();
				match target.get_mut(&key) {
					// Replace only the value: the key keeps its comments and
					// the value its surrounding whitespace and trailing comment.
					Some(existing) if !existing.is_array_of_tables() => {
						if let Some(old) = existing.as_value() {
							*value.decor_mut() = old.decor().clone();
						}
						*existing = Item::Value(value);
					},
					_ => {
						target.insert(&key, Item::Value(value));
					},
				}
			},
		}
	}
	Ok(())
}

/// Insert a new table in the parent's style: inline inside inline tables,
/// dotted keys inside dotted tables, otherwise its own `[header]`.
fn insert_table(target: &mut dyn TableLike, inline: bool, key: &str, mut table: Table) {
	if inline {
		target.insert(
			key,
			Item::Value(toml_edit::Value::InlineTable(table.into_inline_table())),
		);
	} else {
		if target.is_dotted() {
			table.set_dotted(true);
		}
		target.insert(key, Item::Table(table));
	}
}

/// Replace a list of tables, reusing the original table (comments and
/// formatting) for every entry that is unchanged.
///
/// The list keeps the form it has in the file: `[[header]]` tables, or an array
/// of inline tables. A new one gets headers where the parent allows them.
fn merge_list(
	target: &mut dyn TableLike,
	inline: bool,
	serialized: Option<&ArrayOfTables>,
	key: &str,
	old: &Value,
	new: &Value,
) {
	if old == new {
		return;
	}
	let new_items = new.as_array().cloned().unwrap_or_default();
	if new_items.is_empty() {
		// An omitted list means the default entries; an empty list must be explicit.
		target.insert(key, toml_edit::value(toml_edit::Array::new()));
		return;
	}
	let old_items = old.as_array().cloned().unwrap_or_default();
	let written = target.get(key);
	let written_array = written.and_then(Item::as_array).cloned().unwrap_or_default();
	let written_tables: Vec<Table> = written
		.and_then(Item::as_array_of_tables)
		.map(|tables| tables.iter().cloned().collect())
		.unwrap_or_default();
	// Defaults of a list that the file omits are in `old`, but not in the file.
	let written_items = old_items.len().min(written_array.len().max(written_tables.len()));

	// For each new entry, its place in the file if it is unchanged.
	let mut used = vec![false; written_items];
	let find_unchanged = |item: &Value| {
		let index = (0..written_items).find(|&index| !used[index] && old_items[index] == *item)?;
		used[index] = true;
		Some(index)
	};
	let reused: Vec<Option<usize>> = new_items.iter().map(find_unchanged).collect();
	let new_table = |index: usize| {
		serialized
			.and_then(|tables| tables.get(index))
			.cloned()
			.unwrap_or_default()
	};

	if !written_array.is_empty() || written_tables.is_empty() && (inline || target.is_dotted()) {
		let mut array = written_array.clone();
		array.clear();
		for (index, reused) in reused.iter().enumerate() {
			if let Some(entry) = reused.and_then(|index| written_array.get(index)) {
				array.push_formatted(entry.clone());
				continue;
			}
			let mut entry = toml_edit::Value::InlineTable(new_table(index).into_inline_table());
			// The space before an entry can hold a comment on the previous one, so a
			// changed entry keeps it.
			if new_items.len() == written_array.len()
				&& let Some(changed) = written_array.get(index)
			{
				*entry.decor_mut() = changed.decor().clone();
			}
			array.push_formatted(entry);
		}
		match target.get_mut(key) {
			// The key keeps its comments.
			Some(existing) => *existing = toml_edit::value(array),
			None => {
				target.insert(key, toml_edit::value(array));
			},
		}
		return;
	}

	let first_position = written_tables.iter().filter_map(Table::position).min();
	let mut tables = ArrayOfTables::new();
	for (index, reused) in reused.into_iter().enumerate() {
		let mut table = match reused {
			Some(index) => written_tables[index].clone(),
			None => new_table(index),
		};
		// Keep the list together where it was in the file: tables with the same
		// position are written in the order of the list.
		set_entry_position(&mut table, first_position);
		tables.push(table);
	}
	if let Some(comments) = comments_of_value(target, key)
		&& let Some(first) = tables.get_mut(0)
	{
		first.decor_mut().set_prefix(comments);
	}
	target.insert(key, Item::ArrayOfTables(tables));
}

/// The comments before and after `key = value`, as lines to put above a table
/// header, which replaces them.
fn comments_of_value(target: &dyn TableLike, key: &str) -> Option<String> {
	let before = target.key(key)?.leaf_decor().prefix().and_then(|text| text.as_str());
	let after = target
		.get(key)?
		.as_value()?
		.decor()
		.suffix()
		.and_then(|text| text.as_str());
	let lines: Vec<_> = [before, after]
		.into_iter()
		.flatten()
		.flat_map(str::lines)
		.map(str::trim)
		.filter(|line| !line.is_empty())
		.collect();
	(!lines.is_empty()).then(|| format!("\n{}\n", lines.join("\n")))
}

/// Keep a list entry and its nested tables together when reordering it.
/// In particular, a prep_command array of tables belongs to the preceding
/// application/scanner, and must not retain an old independent document position.
fn set_entry_position(table: &mut Table, position: Option<isize>) {
	table.set_position(position);
	for (_, item) in table.iter_mut() {
		match item {
			Item::Table(child) => set_entry_position(child, position),
			Item::ArrayOfTables(children) => {
				for child in children.iter_mut() {
					set_entry_position(child, position);
				}
			},
			_ => {},
		}
	}
}

/// Whether the daemon can replace the file, and why not.
fn writability(path: &Path) -> (bool, Option<String>) {
	let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
	if target.starts_with("/nix/store") {
		return (
			false,
			Some("The configuration is generated by NixOS. Change services.moonshine.settings instead.".into()),
		);
	}
	let directory = crate::durable::directory(&target);
	let writable = |path: &Path| {
		CString::new(path.as_os_str().as_bytes())
			.map(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
			.unwrap_or(false)
	};
	if target.exists() && !writable(&target) {
		return (
			false,
			Some(format!(
				"{} is not writable by the Pyroshine service user.",
				target.display()
			)),
		);
	}
	if !writable(directory) {
		return (
			false,
			Some(format!(
				"{} is not writable by the Pyroshine service user, so the file cannot be replaced safely.",
				directory.display()
			)),
		);
	}
	(true, None)
}

/// Atomically replace the file behind `path` (following symlinks, so a linked
/// configuration stays linked), keeping its permission bits.
fn write_preserving_mode(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
	let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
	let mode = std::fs::metadata(&target)
		.ok()
		.map(|metadata| metadata.permissions().mode() & 0o7777);
	crate::durable::replace_with_mode(&target, bytes, mode)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;
	use crate::session::stream::encryption::EncryptionMode;

	const COMMENTED: &str = r#"# Pyroshine on the living-room PC.
name = "Den" # shown in Moonlight

# Keep the defaults for everything else.
application_scanner = []

[stream]
timeout = 30 # seconds

[stream.video]
# Tunnel MTU 1420.
max_packet_size = 1376
fec_mode = "fixed"

[compositor]
hdr = true

[compositor.keyboard]
layout = "de"
custom_unknown_key = "kept"

# Main entry.
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"] # big picture

# Desktop session.
[[application]]
title = "Plasma"
command = ["/usr/bin/startplasma-wayland"]
output_scale = 1.5
pre_command = [["/usr/bin/true", "--flag with space"]]
"#;

	fn snapshot(text: &str) -> Snapshot {
		let config = parse(text).unwrap();
		Snapshot {
			text: text.into(),
			revision: revision(text),
			values: config_json(&config),
		}
	}

	fn edit(text: &str, change: impl FnOnce(&mut Value)) -> Result<Prepared, Vec<ConfigIssue>> {
		let current = snapshot(text);
		let mut values = current.values.clone();
		change(&mut values);
		prepare(&current, &values.to_string())
	}

	#[test]
	fn unchanged_values_leave_the_file_untouched() {
		let prepared = edit(COMMENTED, |_| {}).unwrap();
		assert!(prepared.changed_paths.is_empty());
		assert_eq!(prepared.text, COMMENTED);
	}

	#[test]
	fn edits_preserve_comments_formatting_and_unknown_keys() {
		let prepared = edit(COMMENTED, |values| {
			values["name"] = json!("Den PC");
			values["stream"]["video"]["fec_mode"] = json!("auto");
			values["compositor"]["keyboard"]["options"] = json!("caps:escape");
		})
		.unwrap();
		assert_eq!(
			prepared.changed_paths,
			vec!["compositor.keyboard.options", "name", "stream.video.fec_mode"]
		);
		let expected = COMMENTED
			.replace("name = \"Den\" # shown", "name = \"Den PC\" # shown")
			.replace("fec_mode = \"fixed\"", "fec_mode = \"auto\"")
			.replace(
				"custom_unknown_key = \"kept\"\n",
				"custom_unknown_key = \"kept\"\noptions = \"caps:escape\"\n",
			);
		assert_eq!(prepared.text, expected);
	}

	#[test]
	fn a_save_gives_the_profiles_table_of_a_prerelease_its_name() {
		let text = "name = \"Host\"\n\n# Ours.\n[consoles]\nlayers_dir = \"/srv/layers\" # big disk\n\n[sandbox]\nstop_timeout_secs = 7\n";
		let unchanged = edit(text, |values| values["name"] = json!("Den")).unwrap();
		let expected = text.replace("Host", "Den").replace("[consoles]", "[profiles]");
		assert_eq!(unchanged.text, expected);

		let prepared = edit(text, |values| {
			assert_eq!(values["profiles"]["layers_dir"], "/srv/layers");
			values["profiles"]["extra_folders"] = json!(["/srv/music"]);
		})
		.unwrap();
		let expected = text.replace(
			"[consoles]\nlayers_dir = \"/srv/layers\" # big disk\n",
			"[profiles]\nlayers_dir = \"/srv/layers\" # big disk\nextra_folders = [\"/srv/music\"]\n",
		);
		assert_eq!(prepared.text, expected);
	}

	#[test]
	fn missing_tables_are_created_and_optional_settings_removed() {
		let text = "name = \"Host\"\n\n[compositor]\ngpu = \"/dev/dri/renderD128\"\n";
		let prepared = edit(text, |values| {
			values["compositor"]["gpu"] = Value::Null;
			values["stream"]["control"]["gamepad"]["home_button"]["hold_ms"] = json!(750);
			values["stream"]["control"]["gamepad"]["home_button"]["trigger"] = json!("back_start");
		})
		.unwrap();
		assert!(!prepared.text.contains("gpu"));
		assert!(prepared.text.contains("[stream.control.gamepad.home_button]"));
		// Intermediate tables without their own settings get no header.
		assert!(!prepared.text.contains("[stream]\n"));
		assert!(prepared.text.starts_with("name = \"Host\"\n"));
	}

	#[test]
	fn a_created_webserver_table_is_complete() {
		// `[webserver]` fields have no individual defaults.
		let prepared = edit("name = \"Host\"\n", |values| {
			values["webserver"]["enable_pairing"] = json!(false);
		})
		.unwrap();
		assert!(prepared.text.contains("[webserver]"));
		for key in [
			"port",
			"port_https",
			"certificate",
			"private_key",
			"enable_pairing = false",
		] {
			assert!(prepared.text.contains(key), "{key}");
		}
	}

	#[test]
	fn application_edits_keep_unchanged_entries_verbatim() {
		let prepared = edit(COMMENTED, |values| {
			let applications = values[APPLICATIONS].as_array_mut().unwrap();
			applications.swap(0, 1);
			applications.push(json!({
				"title": "Shell script",
				"command": ["/usr/bin/bash", "-c", "echo \"quoted\" && exit 0"],
				"launch_timeout_secs": 10,
			}));
		})
		.unwrap();
		let text = &prepared.text;
		// Reordered entries carry their comments along and keep their
		// formatting; the new entry follows them.
		let plasma = text.find("# Desktop session.").unwrap();
		let steam = text.find("# Main entry.").unwrap();
		let script = text.find("Shell script").unwrap();
		assert!(plasma < steam && steam < script, "{text}");
		assert!(
			text.contains("command = [\"/usr/bin/steam\", \"-steamos3\", \"steam://open/bigpicture\"] # big picture")
		);
		assert!(text.contains("pre_command = [[\"/usr/bin/true\", \"--flag with space\"]]"));
		let reread = config_json(&parse(text).unwrap());
		assert_eq!(reread[APPLICATIONS][2]["command"][2], "echo \"quoted\" && exit 0");
		assert_eq!(reread[APPLICATIONS][0]["output_scale"], 1.5);
	}

	#[test]
	fn prep_commands_survive_config_edits_and_reordering() {
		let prepared = edit(COMMENTED, |values| {
			values[APPLICATIONS][0]["prep_command"] = json!([{"do": ["/bin/true"], "undo": []}]);
			values[APPLICATIONS][1]["prep_command"] = json!([{"do": [], "undo": ["/bin/true", ""]}]);
			values[APPLICATIONS][1]["env"] = json!({"TEST": "Plasma"});
			values[SCANNERS] = json!([{
				"type": "lutris", "command": ["/usr/bin/lutris", "lutris:rungame/{slug}"],
				"prep_command": [{"do": ["/bin/true"], "undo": ["/bin/false"]}]
			}]);
		})
		.unwrap();
		let reordered = edit(&prepared.text, |values| {
			values[APPLICATIONS].as_array_mut().unwrap().swap(0, 1);
			values[APPLICATIONS][0]["launch_timeout_secs"] = json!(5);
		})
		.unwrap();
		let values = config_json(&parse(&reordered.text).unwrap());
		assert_eq!(
			values[APPLICATIONS][0]["prep_command"],
			json!([{"do": [], "undo": ["/bin/true", ""]}])
		);
		assert_eq!(
			values[APPLICATIONS][1]["prep_command"],
			json!([{"do": ["/bin/true"], "undo": []}])
		);
		assert_eq!(values[APPLICATIONS][0]["env"]["TEST"], "Plasma");
		assert_eq!(
			values[SCANNERS][0]["prep_command"],
			json!([{"do": ["/bin/true"], "undo": ["/bin/false"]}])
		);
	}

	#[test]
	fn application_overrides_survive_unrelated_edits_reordering_and_reset() {
		let prepared = edit(COMMENTED, |values| {
			values[OVERRIDES] = json!([
				{"key": "lutris:absent", "pre_command_mode": "replace", "host_gamepads": false,
				 "launch_timeout_secs": 0, "clear": ["profile"], "env": {"TEST": "private"},
				 "prep_command_mode": "append", "prep_command": [{"do": ["/bin/true", ""], "undo": []}]},
				{"key": "steam:620", "post_command_mode": "replace", "env_remove": ["OLD"]},
			]);
		})
		.unwrap();
		let unrelated = edit(&prepared.text, |values| values["name"] = json!("Another name")).unwrap();
		assert_eq!(unrelated.values[OVERRIDES], prepared.values[OVERRIDES]);
		let reordered = edit(&unrelated.text, |values| {
			values[OVERRIDES].as_array_mut().unwrap().swap(0, 1);
			values[OVERRIDES][0]["title"] = json!("Renamed");
		})
		.unwrap();
		assert_eq!(reordered.values[OVERRIDES][1], prepared.values[OVERRIDES][0]);
		assert_eq!(reordered.values[OVERRIDES][0]["key"], "steam:620");
		let reset = edit(&reordered.text, |values| values[OVERRIDES] = json!([])).unwrap();
		assert_eq!(reset.values[OVERRIDES], json!([]));
		assert!(!reset.text.contains("[[application_override]]"));
		assert_eq!(reset.values[APPLICATIONS], prepared.values[APPLICATIONS]);
		assert_eq!(reset.values[SCANNERS], prepared.values[SCANNERS]);
	}

	#[test]
	fn emptied_lists_are_written_explicitly() {
		// An omitted list would bring back the default Steam entry.
		let prepared = edit(COMMENTED, |values| values[APPLICATIONS] = json!([])).unwrap();
		assert!(prepared.text.contains("application = []"));
		assert!(!prepared.text.contains("[[application]]"));
		assert_eq!(config_json(&parse(&prepared.text).unwrap())[APPLICATIONS], json!([]));
	}

	#[test]
	fn scanners_round_trip_every_type() {
		let prepared = edit(COMMENTED, |values| {
			values[SCANNERS] = json!([
				{"type": "steam", "library": "$HOME/.local/share/Steam", "command": ["/usr/bin/steam", "steam://rungameid/{game_id}"]},
				{"type": "desktop", "directories": ["~/.local/share/applications"], "include_terminal": false, "resolve_icons": true, "stdout": "journal"},
				{"type": "lutris", "pga_db": "/home/u/.local/share/lutris/pga.db", "command": ["/usr/bin/lutris", "lutris:rungame/{slug}"]},
				{"type": "heroic", "config_dir": "/home/u/.config/heroic", "command": ["/usr/bin/heroic", "heroic://launch?appName={app_name}&runner={runner}"], "post_command": [["/usr/bin/notify-send", "done"]]},
			]);
		})
		.unwrap();
		assert!(!prepared.text.contains("application_scanner = []"));
		let reread = config_json(&parse(&prepared.text).unwrap());
		assert_eq!(reread[SCANNERS].as_array().unwrap().len(), 4);
		assert_eq!(
			reread[SCANNERS][3]["command"][1],
			"heroic://launch?appName={app_name}&runner={runner}"
		);
	}

	#[test]
	fn invalid_values_are_rejected_with_paths() {
		let issues = edit(COMMENTED, |values| {
			values["stream"]["video"]["fec_mode"] = json!("sometimes")
		})
		.unwrap_err();
		assert!(issues[0].message.contains("unknown variant"), "{issues:?}");

		let issues = edit(COMMENTED, |values| {
			values["stream"]["audio"]["port"] = values["stream"]["control"]["port"].clone();
		})
		.unwrap_err();
		assert!(issues[0].message.contains("UDP port"), "{issues:?}");

		let issues = edit(COMMENTED, |values| values["address"] = json!("localhost")).unwrap_err();
		assert!(issues[0].message.contains("not an IP address"));

		let issues = edit(COMMENTED, |values| {
			values["stream"]["control"]["gamepad"]["home_button"]["rumble_intensity"] = json!(1.5);
			values["webserver"]["port"] = json!(0);
		})
		.unwrap_err();
		let paths: Vec<_> = issues.iter().filter_map(|issue| issue.path.clone()).collect();
		assert!(paths.contains(&"stream.control.gamepad.home_button.rumble_intensity".to_string()));
		assert!(paths.contains(&"webserver.port".to_string()));

		let issues = edit(COMMENTED, |values| {
			values[APPLICATIONS]
				.as_array_mut()
				.unwrap()
				.push(json!({"title": "Steam", "command": []}));
		})
		.unwrap_err();
		let paths: Vec<_> = issues.iter().filter_map(|issue| issue.path.clone()).collect();
		assert!(paths.contains(&"application[2].command".to_string()), "{issues:?}");
		assert!(
			paths.contains(&"application".to_string()),
			"duplicate title: {issues:?}"
		);

		let issues = edit(COMMENTED, |values| {
			values[SCANNERS] = json!([{"type": "desktop", "directories": []}]);
		})
		.unwrap_err();
		assert_eq!(issues[0].path.as_deref(), Some("application_scanner[0].directories"));

		let issues = edit(COMMENTED, |values| {
			values["stream"]["video"]["fec_mode"] = json!("auto");
			values["stream"]["video"]["fec_min_percentage"] = json!(30);
		})
		.unwrap_err();
		assert_eq!(issues[0].path.as_deref(), Some("stream.video.fec_max_percentage"));
	}

	#[test]
	fn values_the_file_already_had_are_not_newly_rejected() {
		// The daemon accepts this file; editing an unrelated setting must work.
		let text = "[[application]]\ntitle = \"Empty\"\ncommand = []\n\n[[application]]\ntitle = \"Empty\"\ncommand = [\"x\"]\n";
		let prepared = edit(text, |values| values["name"] = json!("Other")).unwrap();
		assert_eq!(prepared.changed_paths, vec!["name"]);
	}

	#[tokio::test]
	async fn saves_are_atomic_conflict_checked_and_keep_permissions() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("config.toml");
		std::fs::write(&path, COMMENTED).unwrap();
		std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
		let store = ConfigStore::open(path.clone());

		let document = store.document().unwrap();
		assert!(document.writable);
		assert!(!document.restart_required);
		let mut values = document.values.clone();
		values["name"] = json!("Saved");

		let stale = store.save(&values.to_string(), "not-the-revision").await.unwrap_err();
		assert_eq!(stale.kind(), "conflict");
		assert_eq!(std::fs::read_to_string(&path).unwrap(), COMMENTED);

		let invalid = {
			let mut values = values.clone();
			values["address"] = json!("nowhere");
			store.save(&values.to_string(), &document.revision).await.unwrap_err()
		};
		assert_eq!(invalid.kind(), "invalid");
		assert_eq!(std::fs::read_to_string(&path).unwrap(), COMMENTED);

		let saved = store.save(&values.to_string(), &document.revision).await.unwrap();
		assert!(saved.restart_required);
		assert_eq!(saved.changed_paths, vec!["name"]);
		let text = std::fs::read_to_string(&path).unwrap();
		assert!(text.contains("name = \"Saved\" # shown in Moonlight"));
		assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
		assert_eq!(
			std::fs::read_dir(directory.path()).unwrap().count(),
			1,
			"no staging file left"
		);

		let reloaded = store.document().unwrap();
		assert_eq!(reloaded.revision, saved.revision);
		assert!(reloaded.restart_required);
		assert_eq!(reloaded.values["name"], "Saved");

		// Saving the running values again clears the restart requirement.
		let restored = store
			.save(&document.values.to_string(), &reloaded.revision)
			.await
			.unwrap();
		assert!(!restored.restart_required);
	}

	#[tokio::test]
	async fn a_file_with_a_removed_setting_can_be_saved() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("config.toml");
		for (setting, text) in crate::config::removed::tests::files() {
			std::fs::write(&path, &text).unwrap();
			let store = ConfigStore::open(path.clone());
			let document = store.document().unwrap();
			let mut values = document.values;
			values["name"] = json!("Saved");
			// A page or a backup of an older version still sends the setting.
			let (table, key) = setting.rsplit_once('.').unwrap();
			values.pointer_mut(&format!("/{}", table.replace('.', "/"))).unwrap()[key] = json!("old");
			let values = values.to_string();
			assert!(store.validate(&values).unwrap().valid, "{setting}");
			let saved = store.save(&values, &document.revision).await.unwrap();
			assert_eq!(saved.changed_paths, ["name"], "{setting}");
			assert_eq!(std::fs::read_to_string(&path).unwrap(), text.replace("Den", "Saved"));
		}
	}

	#[test]
	fn a_save_keeps_the_lan_encryption_of_an_older_file() {
		let lan = "192.168.1.2".parse().unwrap();
		let mode = |text: &str| parse(text).unwrap().stream.encryption_policy().mode_for(lan);
		let text = "name = \"Den\"\n\n[stream.video]\nencrypt = true # since 0.18\n";
		assert_eq!(mode(text), EncryptionMode::Opportunistic);
		let renamed = edit(text, |values| values["name"] = json!("Saved")).unwrap().text;
		assert_eq!(renamed, text.replace("Den", "Saved"));
		assert_eq!(mode(&renamed), EncryptionMode::Opportunistic);
		// The setting that replaced it wins.
		let off = edit(text, |values| values["stream"]["lan_encryption_mode"] = json!(0)).unwrap();
		assert_eq!(mode(&off.text), EncryptionMode::Never);
		// A file that turns it off needs no conversion, and a new one does not have it.
		let text = text.replace("true", "false");
		assert_eq!(edit(&text, |_| {}).unwrap().text, text);
		assert_eq!(mode(&text), EncryptionMode::Never);
		let defaults = config_json(&Config::default());
		assert!(defaults["stream"]["video"].get("encrypt").is_none());
	}

	#[tokio::test]
	async fn read_only_and_symlinked_files() {
		let directory = tempfile::tempdir().unwrap();
		let real = directory.path().join("real.toml");
		let link = directory.path().join("config.toml");
		std::fs::write(&real, "name = \"Linked\"\n").unwrap();
		std::os::unix::fs::symlink(&real, &link).unwrap();
		let store = ConfigStore::open(link.clone());
		let document = store.document().unwrap();
		let mut values = document.values.clone();
		values["name"] = json!("Still linked");
		store.save(&values.to_string(), &document.revision).await.unwrap();
		assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
		assert!(std::fs::read_to_string(&real).unwrap().contains("Still linked"));

		std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o444)).unwrap();
		// Root bypasses permission bits; the check is meaningful for users only.
		if unsafe { libc::geteuid() } != 0 {
			let document = store.document().unwrap();
			assert!(!document.writable);
			assert!(document.read_only_reason.is_some());
			let error = store.save(&values.to_string(), &document.revision).await.unwrap_err();
			assert_eq!(error.kind(), "read_only");
		}
	}

	#[test]
	fn an_unparsable_file_is_reported_not_overwritten() {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("config.toml");
		std::fs::write(&path, "name = \n").unwrap();
		let store = ConfigStore::open(path);
		let error = store.document().unwrap_err();
		assert!(error.message().contains("not a valid configuration"));
	}

	/// Every list of tables in the configuration, with three different entries.
	fn lists_of_tables() -> Vec<(&'static str, [Value; 3])> {
		let prep = || {
			[
				json!({"do": ["/bin/first", "a b"], "undo": []}),
				json!({"do": [], "undo": ["/bin/second", ""]}),
				json!({"do": ["/bin/third"], "undo": ["/bin/third", "\"quoted\""]}),
			]
		};
		let command = |name: &str| json!({"name": name, "command": ["/bin/echo", name, "a \"quoted\" word"]});
		vec![
			(
				"/stream/control/command",
				[command("Lock"), command("Mute"), command("Lamp")],
			),
			(
				"/application",
				[
					json!({"title": "Moss Harbor", "command": ["/bin/moss"], "env": {"A": "1"}}),
					json!({"title": "Tin Comet", "command": ["/bin/tin"], "prep_command": prep()}),
					json!({"title": "Paper Reef", "command": ["/bin/paper"], "output_scale": 1.5}),
				],
			),
			(
				"/application_scanner",
				[
					json!({"type": "desktop", "directories": ["/srv/a"], "include_terminal": false, "resolve_icons": true}),
					json!({"type": "lutris", "command": ["/bin/lutris", "{slug}"], "prep_command": prep()}),
					json!({"type": "desktop", "directories": ["/srv/b"], "include_terminal": true, "resolve_icons": true,
						"env": {"B": "2"}}),
				],
			),
			(
				"/application_override",
				[
					json!({"key": "steam:1", "title": "Moss Harbor", "env": {"C": "3"}}),
					json!({"key": "steam:2", "prep_command_mode": "append", "prep_command": prep()}),
					json!({"key": "steam:3", "clear": ["profile"]}),
				],
			),
			("/application/0/prep_command", prep()),
			("/application_scanner/0/prep_command", prep()),
			("/application_override/0/prep_command", prep()),
		]
	}

	/// The lists of tables of a serialized configuration, with the first entry standing for all.
	fn paths_of_tables(table: &dyn TableLike, prefix: &str, out: &mut std::collections::BTreeSet<String>) {
		for (key, item) in table.iter() {
			let path = format!("{prefix}/{key}");
			if let Some(tables) = item.as_array_of_tables() {
				out.insert(path.clone());
				for table in tables.iter() {
					paths_of_tables(table, &format!("{path}/0"), out);
				}
			} else if let Some(table) = item.as_table_like() {
				paths_of_tables(table, &path, out);
			}
		}
	}

	/// Settings around the lists, which no edit of a list may change.
	const AROUND: [&str; 4] = [
		"# Pyroshine on the living-room PC.\nname   = 'Den' # shown in Moonlight\n",
		"[stream]   # the stream\ntimeout = 30 # seconds\n",
		"[stream.control]\n# Forwarded in the router.\nport=47999\n",
		"# The desk.\n[compositor.keyboard]\nlayout = \"de\"\ncustom_unknown_key = \"kept\"\n",
	];

	/// [`AROUND`] with one entry in each list that holds a list of its own.
	fn file_with_lists() -> String {
		format!(
			"{}\n{}\n{}\n[[application]]\ntitle = \"Base\"\ncommand = [\"/bin/base\"]\n\n\
			 [[application_scanner]]\ntype = \"desktop\"\ndirectories = [\"/srv\"]\n\n\
			 [[application_override]]\nkey = \"steam:9\"\nprep_command_mode = \"append\"\n\n{}",
			AROUND[0], AROUND[1], AROUND[2], AROUND[3]
		)
	}

	#[test]
	fn the_tests_know_every_list_of_tables() {
		let mut complete = crate::management::schema::tests::complete_config();
		complete["stream"]["control"]["command"] = json!([{"name": "Lock", "command": ["/bin/lock"]}]);
		let config: Config = serde_json::from_value(complete).unwrap();
		let document: DocumentMut = toml::to_string(&config).unwrap().parse().unwrap();
		let mut found = std::collections::BTreeSet::new();
		paths_of_tables(document.as_table(), "", &mut found);
		let known = lists_of_tables().iter().map(|(path, _)| path.to_string()).collect();
		assert_eq!(found, known);
	}

	/// A save checks itself that the file reads back as what was submitted; this checks the rest.
	#[test]
	fn entries_of_every_list_of_tables_can_be_added_changed_reordered_and_removed() {
		for (path, [first, second, third]) in lists_of_tables() {
			let set = |text: &str, entries: &[&Value]| {
				let (parent, key) = path.rsplit_once('/').unwrap();
				let prepared = edit(text, |values| values.pointer_mut(parent).unwrap()[key] = json!(entries))
					.unwrap_or_else(|issues| panic!("{path}: {issues:?}\n{text}"));
				let list = prepared.values.pointer(path).and_then(Value::as_array).cloned();
				let list = list.unwrap_or_default();
				assert_eq!(list.len(), entries.len(), "{path}");
				for (saved, entry) in list.iter().zip(entries) {
					for (key, value) in entry.as_object().unwrap() {
						assert_eq!(&saved[key], value, "{path}");
					}
				}
				for around in AROUND {
					assert!(
						prepared.text.contains(around),
						"{path}: {around} is gone:\n{}",
						prepared.text
					);
				}
				prepared.text
			};
			let mut text = file_with_lists();
			for entries in [
				vec![&first],
				vec![&first, &second],
				vec![&third, &second],
				vec![&second, &third],
				vec![&first, &second, &third],
				vec![&third, &first, &second],
				vec![&third, &second],
				vec![],
				vec![&second, &first],
			] {
				text = set(&text, &entries);
			}
		}
	}

	#[test]
	fn a_pc_command_can_be_added() {
		let commands = json!([{"name": "Lock", "command": ["loginctl", "lock-sessions"]}]);
		let entry = "[[stream.control.command]]\nname = \"Lock\"\ncommand = [\"loginctl\", \"lock-sessions\"]\n";
		let add = |text: &str| {
			let prepared = edit(text, |values| values["stream"]["control"]["command"] = commands.clone())
				.unwrap_or_else(|issues| panic!("{issues:?}\n{text}"));
			assert_eq!(prepared.changed_paths, vec!["stream.control.command"]);
			prepared.text
		};
		// Without [stream.control], in an empty file, and in the file that Pyroshine creates.
		assert!(add(COMMENTED).contains(entry));
		assert!(add("").contains(entry));
		assert!(add(&toml::to_string_pretty(&Config::default()).unwrap()).contains(entry));
		// Comments on an empty list go to its first entry.
		assert_eq!(
			add(
				"[stream.control]\nport = 47999\n# For the tablet.\ncommand = [] # none yet\n\n[compositor]\nhdr = true\n"
			),
			format!(
				"[stream.control]\nport = 47999\n\n# For the tablet.\n# none yet\n{entry}\n[compositor]\nhdr = true\n"
			)
		);
	}

	#[test]
	fn pc_commands_keep_their_comments_and_place() {
		let lock = "# From the couch.\n[[stream.control.command]]\nname = 'Lock' # short\ncommand = [\"/bin/lock\"]\n";
		let mute = "# At night.\n[[stream.control.command]]\nname = \"Mute\"\ncommand = [ \"/bin/mute\" ]\n";
		let after = "# The desk.\n[compositor]\nhdr = true\n";
		let text = format!("{lock}\n{mute}\n{after}");
		let change = |change: &dyn Fn(&mut Vec<Value>)| {
			let prepared = edit(&text, |values| {
				change(values["stream"]["control"]["command"].as_array_mut().unwrap());
			});
			prepared.unwrap().text
		};
		let new = "[[stream.control.command]]\nname = \"Lamp\"\ncommand = [\"/bin/lamp\"]\n";

		assert_eq!(
			edit(&text, |values| values["name"] = json!("Den")).unwrap().text,
			format!("name = \"Den\"\n{text}")
		);
		let lamp = || json!({"name": "Lamp", "command": ["/bin/lamp"]});
		assert_eq!(
			change(&|list| list.extend([lamp(), lamp()])),
			format!("{lock}\n{mute}\n{new}\n{new}\n{after}")
		);
		assert_eq!(change(&|list| list[1] = lamp()), format!("{lock}\n{new}\n{after}"));
		assert_eq!(change(&|list| drop(list.remove(1))), format!("{lock}\n{after}"));
		assert_eq!(change(&|list| list.swap(0, 1)), format!("\n{mute}{lock}\n{after}"));
		assert_eq!(
			change(&|list| list.clear()),
			format!("[stream.control]\ncommand = []\n\n{after}")
		);
	}

	#[test]
	fn a_list_of_tables_written_as_an_array_stays_one() {
		let text = "[stream.control]\n# For the tablet.\ncommand = [\n  { name = 'Lock', command = ['/bin/lock'] }, # couch\n  { name = 'Mute', command = ['/bin/mute'] },\n] # two\nport = 47999\n";
		let prepared = edit(text, |values| {
			let list = values["stream"]["control"]["command"].as_array_mut().unwrap();
			list[1]["name"] = json!("Quiet");
		})
		.unwrap();
		assert_eq!(
			prepared.text,
			text.replace(
				"{ name = 'Mute', command = ['/bin/mute'] }",
				"{ name = \"Quiet\", command = [\"/bin/mute\"] }"
			)
		);

		// Inside inline tables and dotted keys a header is not possible, or not the file's style.
		for (text, expected) in [
			(
				"stream = { control = { port = 47999 } }\n",
				"stream = { control = { port = 47999 , command = [{ name = \"Lock\", command = [\"/bin/lock\"] }] } }\n",
			),
			(
				"[stream]\ncontrol.port = 47999\n",
				"[stream]\ncontrol.port = 47999\ncontrol.command = [{ name = \"Lock\", command = [\"/bin/lock\"] }]\n",
			),
		] {
			let prepared = edit(text, |values| {
				values["stream"]["control"]["command"] = json!([{"name": "Lock", "command": ["/bin/lock"]}]);
			})
			.unwrap();
			assert_eq!(prepared.text, expected);
		}

		// Lists inside the entries become arrays with them.
		let text = "application = [{ title = 'Base', command = ['/bin/base'] }] # one\n";
		let prepared = edit(text, |values| {
			values[APPLICATIONS].as_array_mut().unwrap().push(json!({
				"title": "Tin Comet", "command": ["/bin/tin"], "env": {"A": "1"}, "prep_command": [{"do": ["/bin/on"]}],
			}));
		})
		.unwrap();
		assert!(
			prepared
				.text
				.starts_with("application = [{ title = 'Base', command = ['/bin/base'] }, {"),
			"{}",
			prepared.text
		);
		assert!(prepared.text.ends_with("}] # one\n"), "{}", prepared.text);
	}
}
