use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::task::JoinHandle;

use crate::sandbox::{LaunchError, LaunchSpec, SandboxConfig, SandboxedApplication};

use crate::session::failure::{SessionFailure, StopCauseSlot};
use crate::session::manager::SessionShutdownReason;

mod config;
mod environment;
mod exit;
mod limits;

use self::config::check_commands;
pub(crate) use self::config::validate_prep_commands;
pub use self::config::{ApplicationConfig, PrepCommand, SessionMode, default_launch_timeout, validate_environment};
pub(crate) use self::environment::make_envs;
use self::environment::{base_environment, env_value, frame_limit_environment};
use self::exit::{ExitReport, ExitStatus, output_hint, spawn_exit_monitor};
pub(crate) use self::limits::{ScreenSize, StreamLimits};

/// Upper bound of [`stop_application_unit`]. The session manager's teardown allows exactly this
/// long.
pub(crate) const APPLICATION_STOP_DEADLINE: Duration = crate::sandbox::STOP_DEADLINE;

/// Runtime context required to launch an application.
pub(crate) struct ApplicationContext {
	/// The sandbox's registry name (see [`super::application_unit_name`]): one application
	/// runs under it at a time, and the session's teardown stops it by this name.
	pub unit_name: String,
	/// Names the session's folder in `$XDG_RUNTIME_DIR`.
	pub session_name: String,
	/// Names the session's input devices (see [`crate::sandbox::unique_device_name`]).
	pub device_name: String,
	/// The `[sandbox]` settings.
	pub sandbox: SandboxConfig,
	/// Game Mode: the compositor's input channel, for the keyboards and mice the
	/// application creates through the uinput proxy.
	pub seat_input: Option<calloop::channel::Sender<crate::session::capture::input::CaptureInputEvent>>,
	/// The session's sound server.
	pub audio: crate::session::stream::audio::AudioSockets,
	/// X11 display number reported by XWayland (e.g. `0` → `":0"`).
	pub xdisplay: u32,
	/// Wayland socket name reported by the compositor.
	pub wayland_display: String,
	/// Effective HDR mode — `true` only when the compositor confirmed an HDR-capable DMA-BUF format is in use.
	pub hdr: bool,
	/// Environment variables to pass on.
	pub extra_env: HashMap<String, String>,
	/// Frame limit for this launch (`None`: the application launches unchanged).
	pub frame_limit: Option<crate::session::frame_limit::FrameLimit>,
}

/// A launched application in its sandbox, and its exit monitor.
///
/// Dropping this only stops observing the application. Stopping the sandbox is owned by the
/// session manager's teardown (see [`stop_application_unit`]), which records the sandbox's name
/// before the launch starts, so a cancelled launch is cleaned up as well.
pub(crate) struct Application {
	config: ApplicationConfig,
	exit_monitor: Option<JoinHandle<()>>,
}

impl Application {
	/// Launch the application in a sandbox. `cause` receives the application's exit status if
	/// it ends the session.
	pub async fn spawn(
		config: ApplicationConfig,
		context: ApplicationContext,
		stop: ShutdownManager<SessionShutdownReason>,
		cause: StopCauseSlot,
	) -> Result<Self, SessionFailure> {
		if config.command.is_empty() {
			tracing::error!("Application command is empty.");
			return Err(SessionFailure::new(
				"application_command_empty",
				format!("The application \"{}\" has no command.", config.title),
			)
			.with_hint("Set its command in the Pyroshine configuration."));
		}
		let working_directory = config
			.working_directory
			.as_deref()
			.map(|directory| resolve_working_directory(&config.title, directory))
			.transpose()?;
		let profile_home = config
			.profile
			.as_deref()
			.map(|name| {
				crate::sandbox::profiles::profile_dir(name).map_err(|e| {
					tracing::error!("{e}");
					SessionFailure::new("application_profile_invalid", e)
						.with_hint("Fix the application's profile in the Pyroshine configuration.")
				})
			})
			.transpose()?;

		tracing::info!(command = ?config.command, ?working_directory, profile = ?config.profile, "Launching application.");

		// The previous session's application must be gone: two sandboxes would share the
		// session's sockets and pads.
		if crate::sandbox::is_running(&context.unit_name) {
			crate::sandbox::stop_named(&context.unit_name).await.map_err(|error| {
				tracing::error!(
					name = context.unit_name,
					?error,
					"The previous application lifecycle is incomplete; refusing to launch over it"
				);
				SessionFailure::new(
					"previous_application_running",
					"The previous session's application lifecycle is incomplete.",
				)
				.with_hint("Restart Pyroshine to stop it.")
			})?;
		}

		// A running Steam belongs to someone else and would take this launch over (see
		// `steam_instance`). A profile has its own Steam.
		if config.profile.is_none()
			&& let Some(failure) = crate::session::steam_instance::check_current_user(&config).await
		{
			return Err(failure);
		}

		// The service supplies the runtime; optional user settings may supplement it.
		let base = base_environment().await;
		let limit_env = match context.frame_limit {
			Some(limit) => frame_limit_environment(&base, &config.title, limit).await,
			None => Vec::new(),
		};
		let mut envs = base;
		envs.extend(make_envs(&context, &limit_env, &config.env)?);

		// Check the commands before anything runs, with the application's own `PATH`.
		tokio::task::spawn_blocking({
			let config = config.clone();
			let path = env_value(&envs, "PATH").map(str::to_string);
			move || check_commands(&config, path.as_deref())
		})
		.await
		.map_err(|e| SessionFailure::see_log("application_start_failed", format!("The command check failed: {e}")))??;

		let launched_at = Instant::now();
		let sandbox = SandboxedApplication::spawn(LaunchSpec {
			sandbox: context.sandbox,
			registry_name: context.unit_name.clone(),
			name: config.title.clone(),
			session_name: context.session_name,
			device_name: context.device_name,
			command: config.command.clone(),
			envs,
			working_directory,
			pre_commands: config.pre_command.clone(),
			post_commands: config.post_command.clone(),
			prep_commands: config.prep_command.clone(),
			stdout: config.stdout.clone(),
			stderr: config.stderr.clone(),
			host_gamepads: config.host_gamepads,
			steam_integration: crate::session::steam_instance::launches_steam(&config.command),
			launch_timeout: Duration::from_secs(config.launch_timeout_secs),
			profile_home,
			seat_input: context.seat_input,
		})
		.await
		.map_err(|error| launch_failure(&config, error, launched_at))?;

		let exit_monitor = spawn_exit_monitor(
			ExitReport {
				title: config.title.clone(),
				output: output_hint(&config.title, &config.stdout, &config.stderr),
				launched_at,
			},
			sandbox,
			context.unit_name,
			stop,
			cause,
		);
		Ok(Self {
			config,
			exit_monitor: Some(exit_monitor),
		})
	}
}

impl Drop for Application {
	fn drop(&mut self) {
		// Never block here: this runs on runtime workers. The owning session's teardown stops
		// the sandbox before it reports completion.
		tracing::debug!("Releasing application '{}' handle.", self.config.title);
		if let Some(handle) = self.exit_monitor.take() {
			handle.abort();
		}
	}
}

/// The session failure for a launch that did not get its application running.
fn launch_failure(config: &ApplicationConfig, error: LaunchError, launched_at: Instant) -> SessionFailure {
	let output = output_hint(&config.title, &config.stdout, &config.stderr);
	match error {
		LaunchError::Setup(message) => {
			tracing::error!("{message}");
			SessionFailure::new(
				"application_sandbox_failed",
				format!(
					"Pyroshine could not start the sandbox for \"{}\": {message}",
					config.title
				),
			)
			.with_hint(
				"Run `pyroshine --health-check` (the sandbox check) and see Pyroshine's log. bubblewrap must be \
				 installed and unprivileged user namespaces allowed.",
			)
		},
		LaunchError::Cancelled => SessionFailure::cancelled(),
		LaunchError::PreCommand | LaunchError::PreCommandUnterminated => SessionFailure::new(
			"application_pre_command_failed",
			format!("A pre command of \"{}\" failed.", config.title),
		)
		.with_hint(output),
		LaunchError::PrepCommand | LaunchError::PrepCommandUnterminated => SessionFailure::new(
			"application_prep_command_failed",
			format!("A preparation (Do) command of \"{}\" failed.", config.title),
		)
		.with_hint(output),
		LaunchError::EarlyExit(outcome) => {
			let exit = ExitStatus::from(&outcome);
			let cause = ExitReport {
				title: config.title.clone(),
				output,
				launched_at,
			}
			.cause(&exit);
			let mut failure = SessionFailure::new("application_exited", cause.detail);
			if let Some(hint) = cause.hint {
				failure = failure.with_hint(hint);
			}
			failure
		},
	}
}

/// Stop the application and await its owned host cleanup. Idempotent on success.
pub(crate) async fn stop_application_unit(unit_name: &str) -> Result<(), crate::sandbox::StopError> {
	tracing::info!(name = unit_name, "Stopping the application's sandbox.");
	crate::sandbox::stop_named(unit_name).await
}

/// The processes of the running application: its sandbox's init and every process below it,
/// also in nested sandboxes such as Steam's runtime. Empty when no application runs. Blocking:
/// it reads `/proc`.
pub(crate) fn application_pids() -> Vec<u32> {
	sandbox_pids(super::application_unit_name())
}

/// The processes of the sandbox registered under `name` (see [`application_pids`]).
fn sandbox_pids(name: &str) -> Vec<u32> {
	let Some(init) = crate::sandbox::init_pid(name) else {
		return Vec::new();
	};
	let mut pids = Vec::new();
	let mut pending = vec![init];
	let mut seen = HashSet::new();
	while let Some(pid) = pending.pop() {
		if !seen.insert(pid) {
			continue;
		}
		pids.push(pid);
		let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
			continue;
		};
		for task in tasks.filter_map(Result::ok) {
			if let Ok(children) = std::fs::read_to_string(task.path().join("children")) {
				pending.extend(
					children
						.split_whitespace()
						.filter_map(|child| child.parse::<u32>().ok()),
				);
			}
		}
	}
	pids.sort_unstable();
	pids
}

/// Expand a configured working directory and check it before launch.
///
/// The sandbox needs an absolute path, and fails with a bare `chdir` error when the directory
/// does not exist; checking here gives a clear error.
fn resolve_working_directory(title: &str, directory: &Path) -> Result<String, SessionFailure> {
	let configured = directory.to_string_lossy();
	let invalid = |reason: String| {
		tracing::error!(directory = %configured, "{reason}");
		SessionFailure::new(
			"application_working_directory_invalid",
			format!("The working directory of \"{title}\" {reason}."),
		)
		.with_hint("Fix the application's working_directory in the Pyroshine configuration.")
	};
	let expanded =
		shellexpand::full(&configured).map_err(|e| invalid(format!("cannot be expanded ({configured}: {e})")))?;
	let path = Path::new(expanded.as_ref());
	if !path.is_absolute() {
		return Err(invalid(format!("{} is not an absolute path", path.display())));
	}
	if !path.is_dir() {
		return Err(invalid(format!(
			"{} does not exist or is not a directory",
			path.display()
		)));
	}
	path.to_str()
		.map(str::to_string)
		.ok_or_else(|| invalid(format!("{} is not valid UTF-8", path.display())))
}

#[cfg(test)]
mod tests {

	use super::ApplicationConfig;

	fn test_context() -> super::ApplicationContext {
		super::ApplicationContext {
			unit_name: "test.service".into(),
			session_name: "test".into(),
			device_name: "test".into(),
			sandbox: Default::default(),
			seat_input: None,
			audio: crate::session::stream::audio::AudioSockets {
				pipewire: "/tmp/audio/pipewire-0".into(),
				pulse: "/tmp/audio/pulse/native".into(),
			},
			xdisplay: 5,
			wayland_display: "wayland-pyroshine-test".into(),
			hdr: true,
			extra_env: Default::default(),
			frame_limit: None,
		}
	}

	/// An executable that exists regardless of `PATH`.
	fn absolute_executable() -> String {
		std::env::current_exe().unwrap().to_str().unwrap().to_string()
	}

	/// Review 2026-10-05 CFG-002: every configured pre/post hook can run, or the launch fails
	/// naming the stage, index and executable. An empty or unresolvable entry is never silently
	/// dropped, and arguments never reach the error.
	#[test]
	fn unresolvable_hooks_fail_with_their_position() {
		let error = super::config::check_hooks(
			"pre_command",
			&[
				vec![absolute_executable()],
				vec![
					"pyroshine-review-missing-hook".to_string(),
					"--secret=hunter2".to_string(),
				],
				vec!["/bin/sh".to_string(), "-c".to_string(), "exit 0".to_string()],
			],
			None,
		)
		.unwrap_err();
		assert!(
			error.starts_with("pre_command[1]: executable 'pyroshine-review-missing-hook'"),
			"{error}"
		);
		assert!(!error.contains("hunter2"), "arguments are not logged: {error}");
		for empty in [Vec::new(), vec![String::new()], vec!["  ".to_string()]] {
			let error =
				super::config::check_hooks("post_command", &[vec![absolute_executable()], empty], None).unwrap_err();
			assert_eq!(error, "post_command[1] is empty");
		}
		assert_eq!(super::config::check_hooks("post_command", &[], None), Ok(()));
		// The application's PATH decides.
		assert!(super::config::check_hooks("pre_command", &[vec!["sh".to_string()]], Some("/nonexistent")).is_err());
		assert!(super::config::check_hooks("pre_command", &[vec!["sh".to_string()]], Some("/usr/bin:/bin")).is_ok());
	}

	#[test]
	fn prep_commands_round_trip_and_validate_both_phases() {
		let config: ApplicationConfig = toml::from_str(
			r#"
			title = "Game"
			command = ["sh"]
			[[prep_command]]
			undo = ["sh", "-c", "true", ""]
			[[prep_command]]
			do = ["sh"]
		"#,
		)
		.unwrap();
		assert_eq!(config.prep_command.len(), 2);
		assert!(config.prep_command[0].do_command.is_empty());
		assert!(config.prep_command[1].undo.is_empty());
		assert_eq!(config.prep_command[0].undo[3], "");
		assert_eq!(
			super::config::check_prep_commands(&config.prep_command, Some("/usr/bin:/bin")),
			Ok(())
		);
		assert_eq!(
			toml::from_str::<ApplicationConfig>(&toml::to_string(&config).unwrap()).unwrap(),
			config
		);
		let mut invalid = config.prep_command;
		invalid[1].undo = vec!["missing-pyroshine-test-program".into(), "secret-argument".into()];
		let error = super::config::check_prep_commands(&invalid, Some("/usr/bin:/bin")).unwrap_err();
		assert!(error.starts_with("prep_command[1].undo:"));
		assert!(!error.contains("secret-argument"));
		invalid[1].undo = vec![" ".into()];
		assert!(super::validate_prep_commands(&invalid, "test").is_err());
		invalid[1].undo = vec!["sh".into(), "bad\0arg".into()];
		assert!(super::validate_prep_commands(&invalid, "test").is_err());
		assert!(toml::from_str::<super::PrepCommand>("elevated = true").is_err());
	}

	#[test]
	fn a_missing_program_fails_before_the_launch_unless_a_profile_has_it() {
		let mut config: ApplicationConfig =
			toml::from_str("title = \"Game\"\ncommand = [\"pyroshine-no-such-program\"]").unwrap();
		let failure = super::check_commands(&config, None).unwrap_err();
		assert_eq!(failure.code, "application_not_found");
		config.profile = Some("bob".into());
		assert!(super::check_commands(&config, None).is_ok());
		config.pre_command = vec![vec![String::new()]];
		assert_eq!(
			super::check_commands(&config, None).unwrap_err().code,
			"application_hook_invalid"
		);
	}

	#[test]
	fn env_value_takes_the_last_entry() {
		let envs = [
			"PATH=/a".to_string(),
			"PATHX=/x".into(),
			"PATH=/b".into(),
			"EMPTY=".into(),
		];
		assert_eq!(super::env_value(&envs, "PATH"), Some("/b"));
		assert_eq!(super::env_value(&envs, "EMPTY"), None);
	}

	/// The sandbox tests need bubblewrap: `MOONSHINE_TEST_SANDBOX=1 cargo test -p moonshine-core
	/// sandbox_ -- --ignored`.
	mod sandbox {
		use std::time::Duration;

		use async_shutdown::ShutdownManager;

		use super::super::{Application, ApplicationConfig, ApplicationContext, stop_application_unit};
		use crate::session::failure::{SessionFailure, StopCauseSlot};
		use crate::session::manager::SessionShutdownReason;

		fn require_sandbox() {
			assert!(
				std::env::var_os("MOONSHINE_TEST_SANDBOX").is_some(),
				"set MOONSHINE_TEST_SANDBOX=1"
			);
		}

		fn context(name: &str) -> ApplicationContext {
			let session_name = format!("pyroshine-test-{}-{name}", std::process::id());
			ApplicationContext {
				unit_name: format!("{session_name}.service"),
				device_name: session_name.clone(),
				session_name,
				sandbox: Default::default(),
				seat_input: None,
				audio: crate::session::stream::audio::AudioSockets {
					pipewire: "/tmp/pyroshine-test-audio/pipewire-0".into(),
					pulse: "/tmp/pyroshine-test-audio/pulse/native".into(),
				},
				xdisplay: 99,
				wayland_display: "wayland-pyroshine-test".into(),
				hdr: false,
				extra_env: Default::default(),
				frame_limit: None,
			}
		}

		fn shell(title: &str, script: &str, launch_timeout_secs: u64) -> ApplicationConfig {
			ApplicationConfig {
				title: title.into(),
				command: vec!["sh".into(), "-c".into(), script.into()],
				launch_timeout_secs,
				..Default::default()
			}
		}

		async fn launch(
			name: &str,
			config: ApplicationConfig,
		) -> (
			Result<Application, SessionFailure>,
			String,
			ShutdownManager<SessionShutdownReason>,
			StopCauseSlot,
		) {
			let context = context(name);
			let unit = context.unit_name.clone();
			let stop = ShutdownManager::new();
			let cause = StopCauseSlot::default();
			let launched = Application::spawn(config, context, stop.clone(), cause.clone()).await;
			(launched, unit, stop, cause)
		}

		fn alive(pid: u32) -> bool {
			std::fs::read_to_string(format!("/proc/{pid}/stat"))
				.is_ok_and(|stat| stat.rsplit(") ").next().is_some_and(|rest| !rest.starts_with('Z')))
		}

		fn children(pid: u32) -> Vec<u32> {
			std::fs::read_dir(format!("/proc/{pid}/task"))
				.into_iter()
				.flatten()
				.filter_map(Result::ok)
				.filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
				.flat_map(|children| {
					children
						.split_whitespace()
						.filter_map(|pid| pid.parse().ok())
						.collect::<Vec<u32>>()
				})
				.collect()
		}

		/// The application reaches the session's PipeWire by its variables and,
		/// for clients that do not read them, at the usual places; never the
		/// desktop's.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap, pipewire, WirePlumber 0.5 and pactl: MOONSHINE_TEST_SANDBOX=1"]
		async fn sandbox_applications_reach_only_the_sessions_sound_server() {
			use crate::session::stream::audio::{AudioChannels, pipewire::SessionAudio};
			require_sandbox();
			let mut context = context("audio");
			let directory = dirs::runtime_dir().unwrap().join(&context.session_name);
			std::fs::create_dir_all(&directory).unwrap();
			let stop = ShutdownManager::new();
			let server = tokio::task::spawn_blocking({
				let (directory, stop) = (directory.clone(), stop.clone());
				move || SessionAudio::launch(&directory, AudioChannels::Stereo, None, stop)
			})
			.await
			.unwrap()
			.unwrap();
			context.audio = server.sockets().clone();
			let unit = context.unit_name.clone();
			let results = tempfile::tempdir().unwrap();
			let script = format!(
				"cd {}; ask() {{ pactl get-default-sink > pulse-$1 2>&1; pw-cli ls Node > native-$1 2>&1; }}; ask set; \
				 unset PULSE_SERVER PULSE_RUNTIME_PATH PIPEWIRE_REMOTE; ask unset; touch done; sleep 60",
				results.path().display()
			);
			let cause = StopCauseSlot::default();
			let application = Application::spawn(shell("Test", &script, 2), context, stop.clone(), cause).await;
			let read = |name: &str| std::fs::read_to_string(results.path().join(name)).unwrap_or_default();
			for _ in 0..100 {
				if results.path().join("done").exists() {
					break;
				}
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
			let _ = stop_application_unit(&unit).await;
			stop.trigger_shutdown(SessionShutdownReason::UserStopped).unwrap();
			stop.wait_shutdown_complete().await;
			std::fs::remove_dir_all(&directory).unwrap();
			assert!(application.is_ok(), "{:?}", application.err());
			for variables in ["set", "unset"] {
				assert_eq!(read(&format!("pulse-{variables}")).trim(), "moonshine", "{variables}");
				let nodes = read(&format!("native-{variables}"));
				assert!(
					nodes.contains("\"moonshine\"") && !nodes.contains("alsa"),
					"{variables}: {nodes}"
				);
			}
		}

		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn sandbox_launch_failures_and_exits_report_the_exit_status() {
			require_sandbox();
			for (name, script, expected) in [
				("exit-3", "exit 3", "exited with status 3, "),
				("immediate-success", "exit 0", "exited normally, "),
			] {
				let (launched, unit, _, _) = launch(name, shell("Test game", script, 2)).await;
				let failure = launched.err().expect(name);
				eprintln!("{name}: {failure:?}");
				assert_eq!(failure.code, "application_exited", "{name}");
				assert!(failure.message.starts_with("Test game "), "{name}: {}", failure.message);
				assert!(failure.message.contains(expected), "{name}: {}", failure.message);
				let hint = failure.hint.as_deref().unwrap();
				assert!(hint.contains("stdout = \"journal\""), "{name}");
				assert_eq!(
					hint.contains("hands off"),
					name == "immediate-success",
					"{name}: {hint}"
				);
				assert!(
					!crate::sandbox::is_running(&unit),
					"{name}: an early exit leaves nothing registered"
				);
			}

			// A program that does not exist never reaches the sandbox.
			let mut missing = shell("Missing", "", 2);
			missing.command = vec!["pyroshine-test-no-such-program".into()];
			let (launched, _, _, _) = launch("missing", missing).await;
			assert_eq!(launched.err().unwrap().code, "application_not_found");

			// An exit after the launch window reaches the exit monitor, which records the cause
			// before it stops the session.
			let mut late = shell("Late game", "sleep 1; exit 7", 0);
			late.stdout = Some("journal".into());
			late.stderr = Some("journal".into());
			let (launched, unit, stop, cause) = launch("late-exit", late).await;
			let application = launched.unwrap();
			let reason = tokio::time::timeout(Duration::from_secs(10), stop.wait_shutdown_triggered())
				.await
				.unwrap();
			assert_eq!(reason, SessionShutdownReason::ApplicationStopped);
			let recorded = cause.get().expect("the exit monitor records a cause");
			eprintln!("late exit: {recorded:?}");
			assert!(
				recorded.detail.starts_with("Late game exited with status 7, "),
				"{}",
				recorded.detail
			);
			assert!(recorded.unexpected, "an early failing exit is unexpected");
			assert_eq!(
				recorded.hint.as_deref(),
				Some("Read its output with: journalctl -t 'Late game' -e")
			);
			drop(application);
			stop_application_unit(&unit).await.unwrap();

			// A crash after launch is unexpected and names the signal.
			let (launched, unit, stop, cause) = launch("crash", shell("Crashing game", "exec sleep 60", 0)).await;
			let application = launched.unwrap();
			let init = crate::sandbox::init_pid(&unit).unwrap();
			// The init starts the sandbox's own user manager first, then the game.
			let mut game = None;
			for _ in 0..50 {
				game = children(init).into_iter().find(|pid| {
					std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim() == "sleep")
				});
				if game.is_some() {
					break;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			let game = game.expect("the game runs");
			// SAFETY: plain syscall.
			assert_eq!(unsafe { libc::kill(game as i32, libc::SIGSEGV) }, 0);
			tokio::time::timeout(Duration::from_secs(30), stop.wait_shutdown_triggered())
				.await
				.unwrap();
			let recorded = cause.get().unwrap();
			eprintln!("crash: {recorded:?}");
			assert!(recorded.detail.contains("SIGSEGV"), "{}", recorded.detail);
			assert!(recorded.unexpected);
			drop(application);
			stop_application_unit(&unit).await.unwrap();
		}

		/// A natural exit keeps the session alive until Undo and legacy post have completed.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn natural_exit_waits_for_host_cleanup_before_session_shutdown() {
			require_sandbox();
			let directory = tempfile::tempdir().unwrap();
			let mut config = shell("Cleanup barrier", "while [ ! -f game-exit ]; do sleep 0.02; done", 0);
			config.working_directory = Some(directory.path().to_path_buf());
			config.prep_command = vec![super::super::PrepCommand {
				do_command: vec![],
				undo: vec![
					"sh".into(),
					"-c".into(),
					"touch entered; while [ ! -f release ]; do sleep 0.02; done".into(),
				],
			}];
			config.post_command = vec![vec!["sh".into(), "-c".into(), "touch post".into()]];
			let (launched, unit, stop, _) = launch("natural-cleanup", config).await;
			let application = launched.unwrap();
			std::fs::write(directory.path().join("game-exit"), "").unwrap();
			let entered = tokio::time::timeout(Duration::from_secs(10), async {
				while !directory.path().join("entered").exists() {
					tokio::time::sleep(Duration::from_millis(10)).await;
				}
			})
			.await;
			let stopped_early = tokio::time::timeout(Duration::from_millis(100), stop.wait_shutdown_triggered())
				.await
				.is_ok();
			// Release before assertions, even when the regression reproduces.
			std::fs::write(directory.path().join("release"), "").unwrap();
			entered.unwrap();
			assert!(!stopped_early);
			assert_eq!(
				tokio::time::timeout(Duration::from_secs(10), stop.wait_shutdown_triggered())
					.await
					.unwrap(),
				SessionShutdownReason::ApplicationStopped
			);
			assert!(directory.path().join("post").exists());
			drop(application);
			stop_application_unit(&unit).await.unwrap();
		}

		/// Stopping the sandbox ends every process in it, also ones that ignore SIGTERM and ones
		/// that went to the background, within the stop deadline.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn sandbox_stop_establishes_termination() {
			require_sandbox();
			let script = "trap '' TERM; sleep 300 & exec sleep 300";
			let (launched, unit, _, _) = launch("stop", shell("Stubborn game", script, 0)).await;
			let application = launched.unwrap();
			let init = crate::sandbox::init_pid(&unit).unwrap();
			let mut pids = vec![init];
			let sleeping = |pids: &[u32]| {
				pids.iter()
					.filter(|pid| {
						std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim() == "sleep")
					})
					.count()
			};
			for _ in 0..50 {
				pids = super::super::sandbox_pids(&unit);
				if sleeping(&pids) >= 2 {
					break;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			assert!(pids.contains(&init), "{pids:?}");
			assert_eq!(sleeping(&pids), 2, "the game and its background child: {pids:?}");
			drop(application);
			let started = std::time::Instant::now();
			tokio::time::timeout(super::super::APPLICATION_STOP_DEADLINE, stop_application_unit(&unit))
				.await
				.expect("the stop is bounded")
				.expect("the stop establishes termination");
			eprintln!("stopped in {:?}", started.elapsed());
			assert!(pids.iter().all(|&pid| !alive(pid)), "every process is gone: {pids:?}");
			assert!(!crate::sandbox::is_running(&unit));
			// Idempotent.
			stop_application_unit(&unit).await.unwrap();
		}

		/// A pause stops every process of the application, a resume lets them go on, and an
		/// application that is stopped while paused still gets to exit by itself.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn a_paused_application_stands_still_and_exits_cleanly() {
			use crate::session::pause::GamePause;
			require_sandbox();
			let directory = tempfile::tempdir().unwrap();
			let script = "trap 'echo saved > saved; exit 0' TERM
				(while :; do echo >> child; sleep 0.02; done) &
				while :; do echo >> main; sleep 0.02; done";
			let mut config = shell("Game", script, 0);
			config.working_directory = Some(directory.path().to_path_buf());
			let (launched, unit, _, _) = launch("pause", config).await;
			let application = launched.unwrap();
			let progress = || {
				["main", "child"]
					.map(|file| std::fs::metadata(directory.path().join(file)).map_or(0, |file| file.len()))
			};
			let moves = || async {
				let before = progress();
				tokio::time::sleep(Duration::from_millis(300)).await;
				let after = progress();
				[after[0] > before[0], after[1] > before[1]]
			};
			assert!(
				crate::sandbox::pausable(&unit),
				"the sandbox has no cgroup: is this service delegated?"
			);
			assert_eq!(moves().await, [true; 2]);

			let game = GamePause::new(&unit);
			let started = std::time::Instant::now();
			let paused = game.pause().await.unwrap();
			eprintln!("paused {} processes in {:?}", paused.processes, started.elapsed());
			assert!(paused.processes >= 3, "{paused:?}");
			assert_eq!(moves().await, [false; 2]);
			assert_eq!(game.pause().await.unwrap(), paused, "a second pause changes nothing");
			game.resume().await.unwrap();
			assert_eq!(moves().await, [true; 2]);

			game.pause().await.unwrap();
			drop(application);
			let started = std::time::Instant::now();
			stop_application_unit(&unit)
				.await
				.expect("the stop establishes termination");
			eprintln!("stopped in {:?}", started.elapsed());
			assert!(
				started.elapsed() < Duration::from_secs(3),
				"it was not killed after a timeout"
			);
			assert_eq!(
				std::fs::read_to_string(directory.path().join("saved")).unwrap(),
				"saved\n"
			);
			assert!(!crate::sandbox::pausable(&unit));
		}

		/// The application, and its pre and post commands, start in the configured working
		/// directory.
		#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
		#[ignore = "needs bubblewrap: MOONSHINE_TEST_SANDBOX=1"]
		async fn sandbox_working_directory_reaches_the_application_and_its_hooks() {
			require_sandbox();
			let directory = tempfile::tempdir().unwrap();
			let resolved = super::super::resolve_working_directory("Game", directory.path()).unwrap();
			let mut config = shell("Game", "pwd > main.txt; exec sleep 30", 0);
			config.working_directory = Some(directory.path().to_path_buf());
			let hook = |file: &str| vec!["sh".to_string(), "-c".to_string(), format!("pwd > {file}")];
			config.pre_command = vec![hook("pre.txt")];
			config.post_command = vec![hook("post.txt")];
			config.prep_command = vec![super::super::PrepCommand {
				do_command: hook("do.txt"),
				undo: hook("undo.txt"),
			}];
			let (launched, unit, _, _) = launch("working-directory", config).await;
			let application = launched.unwrap();
			let wait_for = |file: &str| {
				let path = directory.path().join(file);
				async move {
					for _ in 0..100 {
						if std::fs::read_to_string(&path).is_ok_and(|text| text.ends_with('\n')) {
							return std::fs::read_to_string(&path).unwrap();
						}
						tokio::time::sleep(Duration::from_millis(100)).await;
					}
					panic!("{} was not written", path.display());
				}
			};
			let main = wait_for("main.txt").await;
			drop(application);
			stop_application_unit(&unit).await.unwrap();
			let post = std::fs::read_to_string(directory.path().join("post.txt"))
				.expect("successful stop includes the post command");
			for (file, written) in [
				(
					"pre.txt",
					std::fs::read_to_string(directory.path().join("pre.txt")).unwrap(),
				),
				(
					"do.txt",
					std::fs::read_to_string(directory.path().join("do.txt")).unwrap(),
				),
				("main.txt", main),
				(
					"undo.txt",
					std::fs::read_to_string(directory.path().join("undo.txt")).unwrap(),
				),
				("post.txt", post),
			] {
				assert_eq!(written.trim(), resolved, "{file}");
			}
		}
	}

	#[test]
	fn exit_status_descriptions() {
		use super::ExitStatus;
		use crate::sandbox::ExitOutcome;
		use std::os::unix::process::ExitStatusExt;
		let status = |raw: i32| ExitStatus::from(&ExitOutcome::Status(std::process::ExitStatus::from_raw(raw)));
		// Raw wait statuses: an exit status in the second byte, a signal in the first.
		let clean = status(0);
		assert_eq!(clean.describe(), "exited normally");
		assert!(!clean.failed() && !clean.crashed());
		let failed = status(2 << 8);
		assert_eq!(failed.describe(), "exited with status 2");
		assert!(failed.failed() && !failed.crashed());
		// The init reports a signal as 128 + its number.
		let segv = status((128 + libc::SIGSEGV) << 8);
		assert_eq!(segv.describe(), "crashed (SIGSEGV)");
		assert!(segv.crashed());
		let killed = status((128 + libc::SIGKILL) << 8);
		assert_eq!(killed.describe(), "was killed by SIGKILL");
		assert!(killed.crashed(), "SIGKILL from outside Pyroshine's stop is a crash");
		assert!(!status((128 + libc::SIGTERM) << 8).crashed());
		assert!(status(127 << 8).describe().contains("not found"));
		assert!(status(125 << 8).describe().contains("sandbox"));
		// bwrap itself killed by a signal.
		assert_eq!(status(libc::SIGKILL).describe(), "was killed by SIGKILL");
		assert_eq!(
			ExitStatus::from(&ExitOutcome::Unknown("gone".into())).describe(),
			"exited"
		);
	}

	#[test]
	fn output_hints_follow_the_configured_destination() {
		assert!(super::output_hint("Game", &None, &None).starts_with("Its output is discarded"));
		assert_eq!(
			super::output_hint("Game", &None, &Some("journal".into())),
			"Read its output with: journalctl -t 'Game' -e"
		);
		assert_eq!(
			super::output_hint("It's", &Some("journal".into()), &None),
			"Read its output with: journalctl -t 'It'\\''s' -e"
		);
		assert_eq!(
			super::output_hint("Game", &Some("append:/tmp/game.log".into()), &None),
			"Its output is in /tmp/game.log."
		);
		assert_eq!(
			super::output_hint("Game", &Some("inherit".into()), &None),
			"Its output is in Pyroshine's log."
		);
	}

	#[test]
	fn profile_and_host_gamepads_are_optional() {
		let unset: ApplicationConfig = toml::from_str("title = \"Game\"\ncommand = [\"g\"]").unwrap();
		assert_eq!((unset.profile.as_deref(), unset.host_gamepads), (None, false));
		let set: ApplicationConfig =
			toml::from_str("title = \"Game\"\ncommand = [\"g\"]\nprofile = \"bob\"\nhost_gamepads = true").unwrap();
		assert_eq!((set.profile.as_deref(), set.host_gamepads), (Some("bob"), true));
		let written = toml::to_string(&unset).unwrap();
		assert!(
			!written.contains("profile") && !written.contains("host_gamepads"),
			"{written}"
		);
	}

	#[test]
	fn application_pids_are_empty_without_a_sandbox() {
		assert!(super::application_pids().is_empty());
	}

	#[test]
	fn launch_environment_exposes_real_displays_without_presentation_injection() {
		let context = test_context();
		let env = super::make_envs(&context, &[], &Default::default()).unwrap();
		// Disabled limiting adds nothing.
		assert!(
			!env.iter()
				.any(|e| e.starts_with("DXVK_FRAME_RATE") || e.starts_with("MANGOHUD"))
		);
		let limited = super::make_envs(
			&context,
			&[("DXVK_FRAME_RATE".into(), "60".into())],
			&Default::default(),
		)
		.unwrap();
		assert_eq!(limited.len(), env.len() + 1);
		assert_eq!(limited.last().unwrap(), "DXVK_FRAME_RATE=60");
		assert!(env.contains(&"DISPLAY=:5".into()));
		assert!(env.contains(&"WAYLAND_DISPLAY=wayland-pyroshine-test".into()));
		assert!(env.contains(&"XDG_SESSION_TYPE=wayland".into()));
		// PulseAudio and native PipeWire clients both reach the session's own
		// server, never the user's.
		assert!(env.contains(&"PULSE_SERVER=unix:/tmp/audio/pulse/native".into()));
		assert!(env.contains(&"PULSE_RUNTIME_PATH=/tmp/audio/pulse".into()));
		assert!(env.contains(&"PIPEWIRE_REMOTE=/tmp/audio/pipewire-0".into()));
		assert!(env.iter().all(|e| !super::config::obsolete_presentation_environment(
			e.split('=').next().unwrap(),
			e.split_once('=').unwrap().1
		)));
		let configured = std::collections::BTreeMap::from([
			("DISPLAY".to_string(), ":9".to_string()),
			("DXVK_FRAME_RATE".to_string(), "30".to_string()),
		]);
		let overridden = super::make_envs(&context, &[("DXVK_FRAME_RATE".into(), "60".into())], &configured).unwrap();
		// The last assignment wins, so the application's own values win.
		assert_eq!(
			&overridden[overridden.len() - 2..],
			["DISPLAY=:9", "DXVK_FRAME_RATE=30"]
		);
		let obsolete_configured =
			std::collections::BTreeMap::from([("ENABLE_MOONSHINE_WSI".to_string(), "1".to_string())]);
		assert!(super::make_envs(&context, &[], &obsolete_configured).is_err());
		let mut obsolete = context;
		obsolete.extra_env.insert("ENABLE_MOONSHINE_WSI".into(), "1".into());
		assert!(super::make_envs(&obsolete, &[], &Default::default()).is_err());
		assert!(super::config::obsolete_presentation_environment(
			"MOONSHINE_WSI_DISABLE_BYPASS",
			"1"
		));
		assert!(super::config::obsolete_presentation_environment(
			"VK_INSTANCE_LAYERS",
			"VK_LAYER_MESA_device_select:VK_LAYER_MOONSHINE_wsi"
		));
	}

	#[test]
	fn configured_launch_variables_keep_exact_name_precedence() {
		let mut context = test_context();
		context.extra_env.extend([
			("MOONSHINE_CLIENT_FRAMERATE".into(), "120".into()),
			("MOONSHINE_CLIENT_FPS".into(), "120".into()),
			("SUNSHINE_CLIENT_FPS".into(), "120".into()),
		]);
		let configured =
			std::collections::BTreeMap::from([("MOONSHINE_CLIENT_FRAMERATE".to_string(), "60".to_string())]);
		let env = super::make_envs(&context, &[], &configured).unwrap();
		let effective: std::collections::BTreeMap<_, _> =
			env.iter().filter_map(|entry| entry.split_once('=')).collect();
		assert_eq!(effective["MOONSHINE_CLIENT_FRAMERATE"], "60");
		assert_eq!(effective["MOONSHINE_CLIENT_FPS"], "120");
		assert_eq!(effective["SUNSHINE_CLIENT_FPS"], "120");
	}

	#[test]
	fn working_directory_is_optional() {
		let unset: ApplicationConfig = toml::from_str("title = \"Game\"\ncommand = [\"g\"]").unwrap();
		assert_eq!(unset.working_directory, None);
		let set: ApplicationConfig =
			toml::from_str("title = \"Game\"\ncommand = [\"g\"]\nworking_directory = \"~/Games/Game\"").unwrap();
		assert_eq!(set.working_directory, Some(std::path::PathBuf::from("~/Games/Game")));
	}

	#[test]
	fn working_directory_is_expanded_and_checked() {
		use super::resolve_working_directory as resolve;
		use std::path::Path;
		let tempdir = tempfile::tempdir().unwrap();
		let directory = tempdir.path().to_str().unwrap();
		assert_eq!(resolve("Game", tempdir.path()).unwrap(), directory);

		let home = dirs::home_dir().unwrap();
		assert_eq!(resolve("Game", Path::new("~")).unwrap(), home.to_str().unwrap());

		let relative = resolve("Game", Path::new("relative/directory")).unwrap_err();
		assert_eq!(relative.code, "application_working_directory_invalid");
		assert!(relative.message.contains("\"Game\""), "{}", relative.message);
		assert!(resolve("Game", &tempdir.path().join("missing")).is_err());
		let file = tempdir.path().join("file");
		std::fs::write(&file, b"").unwrap();
		assert!(resolve("Game", &file).is_err());
	}

	#[test]
	fn application_env_names_are_validated() {
		use std::collections::BTreeMap;
		let check = |key: &str, value: &str| {
			super::validate_environment(&BTreeMap::from([(key.to_string(), value.to_string())]), "test")
		};
		assert!(check("COSMIC_BACKEND", "winit").is_ok());
		assert!(check("_x1", "").is_ok());
		for invalid in ["", "1ABC", "A-B", "A=B", "A B"] {
			assert!(check(invalid, "1").is_err(), "{invalid:?}");
		}
		assert!(check("A", "a\0b").is_err());
		assert!(check("ENABLE_MOONSHINE_WSI", "1").is_err());
	}

	#[test]
	fn application_env_is_read_from_toml() {
		let config: ApplicationConfig = toml::from_str(
			r#"
title = "COSMIC"
command = ["/usr/bin/start-cosmic"]
env = { COSMIC_BACKEND = "winit" }
"#,
		)
		.unwrap();
		assert_eq!(config.env.get("COSMIC_BACKEND").map(String::as_str), Some("winit"));
	}

	#[test]
	fn application_output_scale_is_optional_and_deserializes() {
		let unscaled: ApplicationConfig = toml::from_str(
			r#"
title = "Example"
command = ["example"]
"#,
		)
		.unwrap();
		assert_eq!(unscaled.output_scale, None);

		let scaled: ApplicationConfig = toml::from_str(
			r#"
title = "Example"
command = ["example"]
output_scale = 1.5
"#,
		)
		.unwrap();
		assert_eq!(scaled.output_scale, Some(1.5));
	}
}
