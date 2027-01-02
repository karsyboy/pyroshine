//! Takes the pinned files out of the wheel, which is a zip archive.
//!
//! The names come from the pin, never from the archive: each listed file is
//! looked up by its exact name, and whatever else the archive has is not
//! touched. So no entry can choose where it is written or how much.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

use aws_lc_rs::digest;
use zip::ZipArchive;

use super::{Pin, PinnedFile, RuntimeError, file_error};

/// Write the pin's files below `folder`, which exists and is empty, and sync them.
pub(super) fn unpack(
	archive: File,
	pin: &Pin,
	folder: &Path,
	cancelled: &dyn Fn() -> bool,
) -> Result<(), RuntimeError> {
	let mut archive = ZipArchive::new(archive).map_err(|error| RuntimeError::Archive(error.to_string()))?;
	for file in pin.files() {
		unpack_file(&mut archive, file, folder, cancelled)?;
	}
	Ok(())
}

fn unpack_file(
	archive: &mut ZipArchive<File>,
	file: &PinnedFile,
	folder: &Path,
	cancelled: &dyn Fn() -> bool,
) -> Result<(), RuntimeError> {
	let problem = |what: String| RuntimeError::Archive(format!("{}: {what}", file.path));
	let mut entry = archive
		.by_name(&file.path)
		.map_err(|error| problem(error.to_string()))?;
	if !entry.is_file() || entry.size() != file.size {
		return Err(problem(format!(
			"it has {} bytes instead of {}",
			entry.size(),
			file.size
		)));
	}
	let path = folder.join(&file.path);
	DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(crate::durable::directory(&path))
		.map_err(file_error("make a folder"))?;
	let mut output = OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&path)
		.map_err(file_error("unpack a file"))?;
	let mut hash = digest::Context::new(&digest::SHA256);
	let mut buffer = vec![0; 256 * 1024];
	let mut left = file.size;
	loop {
		if cancelled() {
			return Err(RuntimeError::Cancelled);
		}
		let read = entry.read(&mut buffer).map_err(|error| problem(error.to_string()))?;
		if read == 0 {
			break;
		}
		// The size that the archive names need not be what comes out of it.
		left = left
			.checked_sub(read as u64)
			.ok_or_else(|| problem("it is larger than it should be".into()))?;
		hash.update(&buffer[..read]);
		output.write_all(&buffer[..read]).map_err(file_error("unpack a file"))?;
	}
	if left != 0 || hex::encode(hash.finish()) != file.sha256 {
		return Err(problem("it is not the expected file".into()));
	}
	output.sync_all().map_err(file_error("unpack a file"))
}
