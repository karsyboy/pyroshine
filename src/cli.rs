//! The command line.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[clap(version)]
pub struct Args {
	/// Path to the configuration file.
	pub config: Option<PathBuf>,

	/// Skip health checks on startup.
	#[arg(long)]
	pub no_health_check: bool,

	#[command(subcommand)]
	pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
	/// Inspect, authorize, or recover managed Desktop Mode.
	Desktop {
		#[command(subcommand)]
		action: DesktopCommand,
	},
	/// Run health checks and report results, then exit.
	Healthcheck,
	/// Pair a Moonlight or Pyrolight device with the running server.
	Pair {
		/// Optional name for the paired device.
		#[arg(long)]
		name: Option<String>,
	},
	/// Write a redacted support bundle (.tar.gz) for a bug report.
	///
	/// Asks the running server for it; without a reachable server, collects
	/// the configuration, host and GPU details, the service log and a health
	/// check itself.
	Diag {
		/// File or directory to write to (default: the current directory).
		#[arg(long, short)]
		output: Option<PathBuf>,
		/// Do not ask the running server; collect locally.
		#[arg(long)]
		offline: bool,
		/// Skip the health check when collecting locally.
		#[arg(long)]
		no_health_check: bool,
	},
	/// The web management interface of the running server.
	Web {
		#[command(subcommand)]
		action: WebCommand,
	},
	/// Open the web interface in the default browser.
	Open {
		/// Page to open: dashboard, library, clients, history, settings,
		/// diagnostics, updates or maintenance.
		#[arg(default_value = "dashboard")]
		page: String,
	},
	/// Show the desktop tray (the server starts it in desktop sessions).
	#[command(hide = true)]
	Tray {
		/// Exit when standard input closes (started by the server).
		#[arg(long)]
		attached: bool,
	},
	/// Run startup health/GPU probes in a short-lived child process so probe
	/// drivers (EGL, Gallium, unused Vulkan ICDs) do not stay mapped in the daemon.
	#[command(hide = true)]
	Probe {
		/// Run only the lightweight GPU capability probe (`--no-health-check`).
		#[arg(long)]
		capabilities_only: bool,
		/// Write the JSON probe payload to this file instead of stdout.
		#[arg(long)]
		output: PathBuf,
	},
}

#[derive(Subcommand, Debug)]
pub enum DesktopCommand {
	/// Inspect native output capabilities and takeover state.
	Status,
	/// Restore displays and audio even when the streaming daemon is stopped.
	Restore,
	/// Authorize remote keyboard and pointer control on this desktop.
	Authorize,
	/// Independently supervised desktop owner (started automatically).
	#[command(hide = true)]
	Guard,
}

#[derive(Subcommand, Debug)]
pub enum WebCommand {
	/// Print the web interface's address.
	Url,
	/// Print a one-time code that sets the administrator password in the browser.
	Setup {
		/// Replace a forgotten password (signs out every browser).
		#[arg(long)]
		reset: bool,
	},
}

impl Args {
	/// The configuration file to use: the argument, or the per-user default.
	pub fn config_path(&self) -> PathBuf {
		self.config.clone().unwrap_or_else(default_config_path)
	}
}

fn default_config_path() -> PathBuf {
	match std::env::var("XDG_CONFIG_HOME") {
		Ok(dir) if !dir.is_empty() => PathBuf::from(dir).join("moonshine/config.toml"),
		_ => {
			let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
			PathBuf::from(home).join(".config/moonshine/config.toml")
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn pairing_subcommand_needs_no_config_and_accepts_a_device_name() {
		let args = Args::try_parse_from(["pyroshine", "pair"]).unwrap();
		assert!(args.config.is_none());
		assert!(matches!(args.command, Some(Command::Pair { name: None })));
		let args = Args::try_parse_from(["pyroshine", "pair", "--name", "Living room"]).unwrap();
		assert!(matches!(args.command, Some(Command::Pair { name: Some(name) }) if name == "Living room"));
	}

	#[test]
	fn diag_takes_an_output_and_the_positional_config_path() {
		let args = Args::try_parse_from(["pyroshine", "diag"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Diag {
				output: None,
				offline: false,
				no_health_check: false
			})
		));
		let args = Args::try_parse_from([
			"pyroshine",
			"/tmp/config.toml",
			"diag",
			"-o",
			"/tmp",
			"--offline",
			"--no-health-check",
		])
		.unwrap();
		assert_eq!(args.config, Some(PathBuf::from("/tmp/config.toml")));
		assert!(matches!(
			args.command,
			Some(Command::Diag { output: Some(output), offline: true, no_health_check: true }) if output == std::path::Path::new("/tmp")
		));
	}

	#[test]
	fn web_setup_takes_an_optional_reset() {
		let args = Args::try_parse_from(["pyroshine", "web", "setup"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Web {
				action: WebCommand::Setup { reset: false }
			})
		));
		let args = Args::try_parse_from(["pyroshine", "web", "setup", "--reset"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Web {
				action: WebCommand::Setup { reset: true }
			})
		));
		let args = Args::try_parse_from(["pyroshine", "web", "url"]).unwrap();
		assert!(matches!(
			args.command,
			Some(Command::Web {
				action: WebCommand::Url
			})
		));
	}

	#[test]
	fn healthcheck_keeps_its_positional_config_path() {
		let args = Args::try_parse_from(["pyroshine", "/tmp/config.toml", "healthcheck"]).unwrap();
		assert_eq!(args.config, Some(PathBuf::from("/tmp/config.toml")));
		assert!(matches!(args.command, Some(Command::Healthcheck)));
	}

	#[test]
	fn open_defaults_to_the_dashboard_and_the_tray_runs_attached_for_the_server() {
		let args = Args::try_parse_from(["pyroshine", "open"]).unwrap();
		assert!(matches!(args.command, Some(Command::Open { page }) if page == "dashboard"));
		let args = Args::try_parse_from(["pyroshine", "open", "clients"]).unwrap();
		assert!(matches!(args.command, Some(Command::Open { page }) if page == "clients"));
		let args = Args::try_parse_from(["pyroshine", "tray", "--attached"]).unwrap();
		assert!(matches!(args.command, Some(Command::Tray { attached: true })));
	}
}
