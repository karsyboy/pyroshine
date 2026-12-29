//! The icon of a console: the first letter of its name on its color, a [`builtin`] one on its color, or a picture
//! that the operator uploaded.
//!
//! The console's record says which: nothing, the name of a built-in one, or [`PICTURE`] with the SHA-256 of the
//! stored file. A name that this version does not know stays in the record, and the console shows its letter.
//!
//! An upload is not trusted. It is only read here, within bounds, and what is stored is a new picture that
//! Pyroshine made of it. The files are beside the state file, in [`FOLDER`], and never among a console's own
//! files. One that does not have the content that the state names is not shown, so whatever writes into that folder
//! gives no console another icon.
//!
//! Who shows an icon, a page or the stream, gets the same finished picture: [`Consoles::icon`].

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgba, RgbaImage};
use moonshine_management::dto::{BuiltinIcon, HOST_CONSOLE};
use sha2::{Digest, Sha256};

use super::{ConsoleError, Consoles, is_color};
use crate::state::StateError;
use crate::untrusted::Folder;

mod builtin;
#[cfg(test)]
mod tests;

/// The width and height of every icon.
pub(crate) const SIZE: u32 = 256;
/// The longest upload, in bytes.
pub(crate) const MAX_UPLOAD: usize = 8 << 20;
/// The largest picture that is decoded.
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 40_000_000;
const MAX_DECODED: u64 = 4 * MAX_PIXELS;
/// Beside the state file: the uploaded pictures, as `<SHA-256>.png`.
const FOLDER: &str = "console-icons";
/// In a record, before the SHA-256 of a stored picture.
const PICTURE: &str = "picture:";
/// The longest stored picture that is read, in bytes. One that cannot be compressed at all is half as long.
const LONGEST: u64 = 512 << 10;
/// The longest name of a built-in icon, of any version.
const MAX_NAME: usize = 32;
/// How long a picture that no console has yet is kept for a dialog that is still open, and how many.
const PENDING: Duration = Duration::from_secs(60 * 60);
const MAX_PENDING: usize = 16;
/// Behind a built-in icon of a console without a color.
const NO_COLOR: [u8; 3] = [0x7a, 0x7f, 0x8c];
/// How many pixels a dot of a built-in icon has, and the space around all of them.
const DOT: u32 = 12;
const MARGIN: u32 = (SIZE - 16 * DOT) / 2;

/// Why a picture cannot be an icon. Each is a sentence for the operator.
#[derive(Debug, thiserror::Error)]
pub(crate) enum IconError {
	#[error("This file cannot be used. Choose a PNG, JPEG or WebP picture.")]
	Format,
	#[error("This picture is too large. It can have 40 megapixels, and 8192 pixels on each side.")]
	TooLarge,
	#[error("This picture is damaged and cannot be read.")]
	Broken(#[source] image::ImageError),
	#[error("The icon cannot be stored: {0}.")]
	Storage(#[from] io::Error),
}

/// The built-in icons, in the order in which they are offered.
pub(crate) fn builtin() -> Vec<BuiltinIcon> {
	let icons = builtin::BUILTIN.iter();
	icons
		.map(|icon| BuiltinIcon {
			name: icon.name.into(),
			label: icon.label.into(),
		})
		.collect()
}

/// Whether `icon` can be in a record, also if only a newer version knows it.
pub(crate) fn is_icon(icon: &str) -> bool {
	let is_name = |name: &str| {
		name.len() <= MAX_NAME
			&& name
				.bytes()
				.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
	};
	match icon.strip_prefix(PICTURE) {
		Some(hash) => is_hash(hash),
		None => !icon.is_empty() && is_name(icon),
	}
}

fn is_hash(hash: &str) -> bool {
	hash.len() == 64 && hash.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

/// The hash in the name of a stored picture.
fn stored_hash(name: &OsStr) -> Option<&str> {
	name.to_str()?.strip_suffix(".png").filter(|hash| is_hash(hash))
}

/// The icon that Pyroshine makes of the uploaded picture: all of it, as large as it fits, with nothing around
/// it. The first picture of an animation. Slow for a large one.
fn convert(upload: &[u8]) -> Result<Vec<u8>, IconError> {
	let mut reader = ImageReader::new(Cursor::new(upload)).with_guessed_format()?;
	if !matches!(
		reader.format(),
		Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP)
	) {
		return Err(IconError::Format);
	}
	let mut limits = Limits::default();
	limits.max_image_width = Some(MAX_SIDE);
	limits.max_image_height = Some(MAX_SIDE);
	limits.max_alloc = Some(MAX_DECODED);
	reader.limits(limits);
	let failed = |error| match error {
		image::ImageError::Limits(_) => IconError::TooLarge,
		error => IconError::Broken(error),
	};
	let mut decoder = reader.into_decoder().map_err(failed)?;
	let (width, height) = decoder.dimensions();
	// Not every decoder looks at all of the limits.
	if width.max(height) > MAX_SIDE
		|| u64::from(width) * u64::from(height) > MAX_PIXELS
		|| decoder.total_bytes() > MAX_DECODED
	{
		return Err(IconError::TooLarge);
	}
	// How a camera was held.
	let orientation = decoder.orientation().map_err(failed)?;
	let mut picture = DynamicImage::from_decoder(decoder).map_err(failed)?;
	picture.apply_orientation(orientation);
	encode(&fit(picture))
}

/// `picture` in the middle of a square of [`SIZE`].
fn fit(mut picture: DynamicImage) -> RgbaImage {
	let (width, height) = (picture.width(), picture.height());
	let scale = |side: u32| {
		let scaled = u64::from(side) * u64::from(SIZE) / u64::from(width.max(height)).max(1);
		(scaled as u32).clamp(1, SIZE)
	};
	let has_alpha = picture.color().has_alpha();
	if has_alpha {
		// So that the color of what nobody sees does not get into the edges.
		let mut pixels = picture.into_rgba8();
		for Rgba([red, green, blue, alpha]) in pixels.pixels_mut() {
			for part in [red, green, blue] {
				*part = (u16::from(*part) * u16::from(*alpha) / 255) as u8;
			}
		}
		picture = pixels.into();
	}
	let mut scaled = picture
		.resize_exact(scale(width), scale(height), FilterType::Lanczos3)
		.into_rgba8();
	if has_alpha {
		for Rgba([red, green, blue, alpha]) in scaled.pixels_mut() {
			for part in [red, green, blue] {
				*part = (u16::from(*part) * 255 / u16::from(*alpha).max(1)).min(255) as u8;
			}
		}
	}
	let mut icon = RgbaImage::new(SIZE, SIZE);
	let (x, y) = ((SIZE - scaled.width()) / 2, (SIZE - scaled.height()) / 2);
	image::imageops::replace(&mut icon, &scaled, x.into(), y.into());
	icon
}

fn encode(icon: &RgbaImage) -> Result<Vec<u8>, IconError> {
	let mut png = Cursor::new(Vec::new());
	icon.write_to(&mut png, ImageFormat::Png).map_err(IconError::Broken)?;
	Ok(png.into_inner())
}

/// Black or white, whichever is easier to read on `color`: the rule of the letters on the pages.
fn on(color: [u8; 3]) -> [u8; 3] {
	let [red, green, blue] = color.map(|part| {
		let part = f64::from(part) / 255.0;
		match part <= 0.04045 {
			true => part / 12.92,
			false => ((part + 0.055) / 1.055).powf(2.4),
		}
	});
	match 0.2126 * red + 0.7152 * green + 0.0722 * blue > 0.179 {
		true => [0; 3],
		false => [255; 3],
	}
}

/// The built-in icon `name` on `color`.
fn draw(name: &str, color: Option<&str>) -> Option<RgbaImage> {
	let icon = builtin::BUILTIN.iter().find(|icon| icon.name == name)?;
	let part = |color: &str, at: usize| u8::from_str_radix(&color[at..at + 2], 16).ok();
	let color = color
		.filter(|color| is_color(color))
		.and_then(|color| Some([part(color, 1)?, part(color, 3)?, part(color, 5)?]))
		.unwrap_or(NO_COLOR);
	let ink = on(color);
	let mix = |back: u8, ink: u8| ((u16::from(back) + u16::from(ink)) / 2) as u8;
	Some(RgbaImage::from_fn(SIZE, SIZE, |x, y| {
		let dot = |at: u32| at.checked_sub(MARGIN).map(|at| (at / DOT) as usize);
		let found = dot(y)
			.zip(dot(x))
			.and_then(|(row, column)| icon.dots.get(row)?.as_bytes().get(column));
		let [red, green, blue] = match found {
			Some(b'#') => ink,
			Some(b'+') => std::array::from_fn(|part| mix(color[part], ink[part])),
			_ => color,
		};
		Rgba([red, green, blue, 255])
	}))
}

impl Consoles {
	fn icons_path(&self) -> PathBuf {
		crate::durable::directory(self.state.path()).join(FOLDER)
	}

	/// The folder with the uploaded pictures. `None` without one, and for a link in its place.
	fn icons_folder(&self) -> io::Result<Option<Folder>> {
		Folder::open(crate::durable::directory(self.state.path()))?.folder(FOLDER.as_ref())
	}

	/// The icon of the console `id`, or with [`HOST_CONSOLE`] of the Main console: a square PNG of [`SIZE`]
	/// that Pyroshine made, which covers the console's color if it is a built-in one, and may be see-through
	/// if it is an uploaded one. `None` for a console that shows the first letter of its name on its color.
	///
	/// It reads the state and at most one short file.
	#[allow(
		dead_code,
		reason = "for the selection of a console in the stream; the pages ask for picture_of"
	)]
	pub(crate) fn icon(&self, id: &str) -> Option<Vec<u8>> {
		if id == HOST_CONSOLE {
			return self.picture_of(&self.state.main_console_icon().ok()??, None);
		}
		let settings = self.record(id).ok()?.settings;
		self.picture_of(&settings.icon?, settings.color.as_deref())
	}

	/// What a console with `icon` in its record and this color shows, if that is a picture.
	pub(crate) fn picture_of(&self, icon: &str, color: Option<&str>) -> Option<Vec<u8>> {
		let Some(hash) = icon.strip_prefix(PICTURE) else {
			return encode(&draw(icon, color)?).ok();
		};
		if !is_hash(hash) {
			return None;
		}
		let read = || {
			self.icons_folder()?
				.map_or(Ok(None), |folder| folder.read(format!("{hash}.png").as_ref(), LONGEST))
		};
		let png = read()
			.inspect_err(|error| tracing::warn!(%error, "Cannot read the icon of a console"))
			.ok()??;
		if hex::encode(Sha256::digest(&png)) != hash {
			tracing::warn!(icon, "Ignoring the icon of a console, which something else has changed");
			return None;
		}
		Some(png)
	}

	/// Store the uploaded picture as an icon, and return what a record names it by. No console has it yet: one
	/// that nobody chooses is deleted later. Blocking, and slow for a large picture.
	pub(crate) fn add_picture(&self, upload: &[u8]) -> Result<String, IconError> {
		let png = convert(upload)?;
		let hash = hex::encode(Sha256::digest(&png));
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		self.drop_pictures(None);
		let data = Folder::open(crate::durable::directory(self.state.path()))?;
		let folder = match data.folder(FOLDER.as_ref())? {
			Some(folder) => folder,
			None => data.make_new(FOLDER.as_ref())?,
		};
		let name = format!("{hash}.png");
		folder.write(name.as_ref(), &png, 0o600, true)?;
		crate::durable::sync_parent(&self.icons_path().join(name))?;
		Ok(format!("{PICTURE}{hash}"))
	}

	/// An error if `icon` is a picture that is not there (any more). A name is not looked up: it may be one of a
	/// newer version, which the console keeps.
	pub(super) fn check_picture(&self, icon: Option<&str>) -> Result<(), ConsoleError> {
		match icon.filter(|icon| icon.starts_with(PICTURE)) {
			Some(icon) if self.picture_of(icon, None).is_none() => Err(ConsoleError::Invalid(
				"The picture for the icon is not on this PC any more. Choose it again.".into(),
			)),
			_ => Ok(()),
		}
	}

	/// Set the icon of the Main console.
	pub(crate) fn set_main_icon(&self, icon: Option<String>) -> Result<bool, ConsoleError> {
		if icon.as_deref().is_some_and(|icon| !is_icon(icon)) {
			return Err(ConsoleError::Invalid(super::NO_ICON.into()));
		}
		let _changes = self.changes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let before = self.state.main_console_icon()?;
		if before == icon {
			return Ok(false);
		}
		self.check_picture(icon.as_deref())?;
		self.state.set_main_console_icon(icon)?;
		self.drop_pictures(before.as_deref());
		Ok(true)
	}

	/// Set the icon of the Main console as a backup has it, also a picture that this PC does not have.
	pub(crate) fn restore_main_icon(&self, icon: &str) -> Result<(), ConsoleError> {
		if !is_icon(icon) {
			return Err(ConsoleError::Invalid(super::NO_ICON.into()));
		}
		self.state.set_main_console_icon(Some(icon.into()))?;
		Ok(())
	}

	/// The stored pictures that a console has, or a copy in the making, by their hashes.
	fn pictures_in_use(&self) -> Result<HashSet<String>, StateError> {
		let records = self.state.consoles()?;
		let icons = records
			.values()
			.filter_map(|record| record.get("icon")?.as_str().map(str::to_owned));
		let copied = self.turns.copy().as_ref().and_then(|copy| copy.icon.clone());
		let icons = icons.chain(self.state.main_console_icon()?).chain(copied);
		Ok(icons
			.filter_map(|icon| Some(icon.strip_prefix(PICTURE)?.to_owned()))
			.collect())
	}

	/// Delete the pictures that no console has: `left`, which one had until now, at once, and those that were
	/// uploaded for a dialog after a while. The caller holds [`Consoles::changes`].
	pub(super) fn drop_pictures(&self, left: Option<&str>) {
		let left = left.and_then(|icon| icon.strip_prefix(PICTURE));
		let drop = || -> io::Result<()> {
			let Some(folder) = self.icons_folder()? else {
				return Ok(());
			};
			let used = self.pictures_in_use().map_err(io::Error::other)?;
			let now = SystemTime::now()
				.duration_since(SystemTime::UNIX_EPOCH)
				.map_or(0, |time| time.as_secs() as i64);
			let mut pending = Vec::new();
			for name in folder.names()? {
				let name = name?;
				let hash = stored_hash(&name);
				if hash.is_some_and(|hash| used.contains(hash)) {
					continue;
				}
				let age = match folder.find(&name)? {
					Some(found) if found.is_file() || found.is_link() => now.saturating_sub(found.written().0),
					_ => continue,
				};
				// A clock that was set back must not keep one for ever.
				if hash.is_none() || hash == left || !(0..PENDING.as_secs() as i64).contains(&age) {
					folder.remove_file(&name)?;
				} else {
					pending.push((age, name));
				}
			}
			pending.sort();
			for (_, name) in pending.iter().skip(MAX_PENDING - 1) {
				folder.remove_file(name)?;
			}
			Ok(())
		};
		if let Err(error) = drop() {
			tracing::warn!(%error, "Cannot delete icons that no console has any more");
		}
	}
}
