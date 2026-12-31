//! Test the sandbox without a GPU: run a command in a sandbox, add an Xbox and a DualSense test
//! pad after a delay, and remove them again.
//!
//! ```sh
//! moonshine-sandbox-test --add-after 2 --remove-after 6 -- sh -c 'ls /dev/input; sleep 10'
//! ```
//!
//! With a home folder of its own, the short view and a layer over a shared folder, as a profile has:
//!
//! ```sh
//! moonshine-sandbox-test --no-pads --home /tmp/home --short --extra /mnt/films \
//!   --layer /mnt/games/common,/tmp/layer/own,/tmp/layer/work,/mnt/games/common -- sh -c 'ls /mnt'
//! ```

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use moonshine_core::sandbox::layers::LayerMount;
use moonshine_core::sandbox::view::{ExtraFolder, OwnFolder, View};

#[derive(Parser)]
struct Args {
	/// Seconds after the start to add the test pads.
	#[arg(long, default_value_t = 2)]
	add_after: u64,

	/// Seconds after the add to remove the test pads.
	#[arg(long, default_value_t = 6)]
	remove_after: u64,

	/// Do not create test pads.
	#[arg(long)]
	no_pads: bool,

	/// Also give the sandbox the computer's own controllers (`host_gamepads = true`).
	#[arg(long)]
	host_gamepads: bool,

	/// Add Pyroshine's `steamos-session-select` first in `PATH`, as for a Steam command.
	#[arg(long)]
	steam_integration: bool,

	/// A pre command (a shell command line). Can be given more than once.
	#[arg(long)]
	pre: Vec<String>,

	/// A post command (a shell command line). Can be given more than once.
	#[arg(long)]
	post: Vec<String>,

	/// A home folder of its own for the command, as a profile has. Made when it does not exist.
	#[arg(long)]
	home: Option<PathBuf>,

	/// Keep the command from the services of the PC, as a profile is. Needs `--home`.
	#[arg(long, requires = "home")]
	kept_apart: bool,

	/// Show only the system's files, the home folder and the folders below. Needs `--home`.
	#[arg(long, requires = "home")]
	short: bool,

	/// A folder that the short view also shows: `/path` (read-only) or `/path:rw`. Can be given more
	/// than once.
	#[arg(long, requires = "short", value_parser = ExtraFolder::parse)]
	extra: Vec<ExtraFolder>,

	/// A folder of the command's own at another path: `OWN,AT`. Can be given more than once.
	#[arg(long, value_parser = parse_folder)]
	folder: Vec<OwnFolder>,

	/// A shared folder that the command changes only for itself: `SHARED,OWN,WORK,AT`. Can be given
	/// more than once.
	#[arg(long, value_parser = parse_layer)]
	layer: Vec<LayerMount>,

	/// Only check whether this computer can layer folders.
	#[arg(long, exclusive = true)]
	check_layers: bool,

	/// The command to run in the sandbox.
	#[arg(trailing_var_arg = true, required_unless_present = "check_layers")]
	command: Vec<String>,
}

/// Exactly `N` absolute paths, separated by commas.
fn paths<const N: usize>(text: &str) -> Result<[PathBuf; N], String> {
	let paths: Vec<PathBuf> = text.split(',').map(PathBuf::from).collect();
	if let Some(path) = paths.iter().find(|path| !path.is_absolute()) {
		return Err(format!("{path:?} is not an absolute path"));
	}
	paths
		.try_into()
		.map_err(|_| format!("expected {N} paths, separated by commas"))
}

fn parse_folder(text: &str) -> Result<OwnFolder, String> {
	let [own, at] = paths(text)?;
	Ok(OwnFolder { own, at })
}

fn parse_layer(text: &str) -> Result<LayerMount, String> {
	let [shared, own, work, at] = paths(text)?;
	Ok(LayerMount { shared, own, work, at })
}

const SESSION: &str = "moonshine-sandbox-test";

fn main() -> std::process::ExitCode {
	// The sandbox's helper processes are this binary too (see `moonshine_core::sandbox`).
	moonshine_core::sandbox::run_helper_if_requested();

	tracing_subscriber::fmt()
		.with_env_filter(
			tracing_subscriber::EnvFilter::try_from_env("MOONSHINE_LOG")
				.unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
		)
		.init();
	let args = Args::parse();

	if args.check_layers {
		return match moonshine_core::sandbox::layers::supported() {
			Ok(()) => {
				println!("This computer can layer folders.");
				std::process::ExitCode::SUCCESS
			},
			Err(reason) => {
				println!("{reason}");
				std::process::ExitCode::FAILURE
			},
		};
	}

	if !args.no_pads {
		let (add, remove) = (args.add_after, args.remove_after);
		// The pads live on a thread of their own, which removes them after a while.
		std::thread::spawn(move || {
			std::thread::sleep(Duration::from_secs(add));
			let pads: Vec<_> = [false, true]
				.into_iter()
				.enumerate()
				.filter_map(|(index, playstation)| {
					moonshine_core::sandbox::TestGamepad::new(SESSION, index as u8, playstation)
						.map_err(|e| tracing::warn!(playstation, "Failed to create a test pad: {e}"))
						.ok()
				})
				.collect();
			tracing::info!("Created {} test pads.", pads.len());
			std::thread::sleep(Duration::from_secs(remove));
			drop(pads);
			tracing::info!("Removed the test pads.");
		});
	}

	let runtime = tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.expect("tokio runtime");
	let shell = |lines: &[String]| -> Vec<Vec<String>> {
		lines
			.iter()
			.map(|line| vec!["sh".to_string(), "-c".to_string(), line.clone()])
			.collect()
	};
	let test = moonshine_core::sandbox::TestSandbox {
		host_gamepads: args.host_gamepads,
		steam_integration: args.steam_integration,
		pre_commands: shell(&args.pre),
		post_commands: shell(&args.post),
		command: args.command,
		home: args.home,
		kept_apart: args.kept_apart || args.short,
		view: if args.short {
			View::Short { extra: args.extra }
		} else {
			View::Whole
		},
		folders: args.folder,
		layers: args.layer,
	};
	let stop = async_shutdown::ShutdownManager::new();
	let result = runtime.block_on(async {
		let interrupt = stop.clone();
		tokio::spawn(async move {
			if tokio::signal::ctrl_c().await.is_ok() {
				let _ = interrupt.trigger_shutdown(());
			}
		});
		moonshine_core::sandbox::run_test_sandbox(SESSION, test, stop).await
	});
	match result {
		Ok(()) => std::process::ExitCode::SUCCESS,
		Err(()) => std::process::ExitCode::FAILURE,
	}
}
