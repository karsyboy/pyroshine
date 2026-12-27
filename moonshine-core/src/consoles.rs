//! Consoles: a home folder of its own per person, for example with their own Steam.

pub(crate) mod config;

pub use self::config::{ConsolesConfig, ExtraFolder, SharedLibraries};

/// Check a console's id. It names the console's folder, so the rules are the ones of a sandbox
/// profile. The error is a sentence.
pub(crate) fn validate_id(id: &str) -> Result<(), String> {
	crate::sandbox::profiles::validate_name(id).map_err(|error| error.replacen("profile name", "console ID", 1))
}
