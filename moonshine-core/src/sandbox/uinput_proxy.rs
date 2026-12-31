//! A uinput proxy for the sandbox: a CUSE character device that behaves like `/dev/uinput`.
//!
//! An application in the sandbox (Steam Input above all) creates virtual input devices through
//! uinput. With the real `/dev/uinput`, Pyroshine cannot tell which session created a device, so
//! the device would not come into the sandbox, and the desktop's user would get it too. So the
//! sandbox gets this proxy at `/dev/uinput`:
//!
//! - Pyroshine creates one CUSE device for each session (`/dev/moonshine-uinput-<session>`), and
//!   bwrap binds it at `/dev/uinput` in the sandbox.
//! - Each open of the proxy opens the real `/dev/uinput`. Reads, writes, `poll` and ioctls go to
//!   that file.
//! - Before `UI_DEV_CREATE`, the proxy sets the device's `phys` to the session's tag (see
//!   [`super::device_tag`]). The device task then adds the new device to the sandbox, and the
//!   udev rule keeps it from the desktop's user. The application's own `UI_SET_PHYS` is ignored.
//! - In Game Mode, writes to keyboard and pointer devices are also relayed to the compositor's
//!   seat, which reads no evdev devices (see [`super::uinput_seat`]).
//! - The real device never gets the keys and switches that act on the whole PC (see
//!   [`acts_on_host`]): an application must not be able to suspend or restart it.
//!
//! This speaks the kernel's CUSE protocol (the FUSE protocol on `/dev/cuse`) itself, so it needs
//! no `libfuse`. One thread serves the device: an event loop over `/dev/cuse`, a stop pipe and an
//! epoll set for the reads and polls that wait for the real file.
//!
//! Limits: 32-bit callers can use the ioctls whose structures have the same layout (all of
//! uinput's setup ioctls), but not the force feedback uploads, and their writes have a different
//! `input_event` size. Steam creates its virtual devices from a 64-bit process. The seat relay
//! parses the 64-bit layout, so it ignores devices set up through 32-bit ioctls.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::hostdev::PROXY_PREFIX;
use super::uinput_seat::{InputSender, SeatDevice, SeatInputSender};

/// How long to wait for the kernel and udevd to make the device node.
const NODE_TIMEOUT: Duration = Duration::from_secs(3);

// The FUSE protocol (include/uapi/linux/fuse.h). CUSE needs major 7, minor 11 or later.
const FUSE_MAJOR: u32 = 7;
const FUSE_MINOR: u32 = 31;
const CUSE_INIT: u32 = 4096;
const CUSE_UNRESTRICTED_IOCTL: u32 = 1 << 0;
const FUSE_OPEN: u32 = 14;
const FUSE_READ: u32 = 15;
const FUSE_WRITE: u32 = 16;
const FUSE_RELEASE: u32 = 18;
const FUSE_FLUSH: u32 = 25;
const FUSE_INTERRUPT: u32 = 36;
const FUSE_IOCTL: u32 = 39;
const FUSE_POLL: u32 = 40;
const FOPEN_DIRECT_IO: u32 = 1 << 0;
const FOPEN_NONSEEKABLE: u32 = 1 << 2;
const FUSE_IOCTL_RETRY: u32 = 1 << 2;
/// Set on ioctls from 32-bit (compat) callers.
const FUSE_IOCTL_32BIT: u32 = 1 << 3;
const FUSE_POLL_SCHEDULE_NOTIFY: u32 = 1 << 0;
const FUSE_NOTIFY_POLL: i32 = 1;
const IN_HEADER: usize = 40;
const OUT_HEADER: usize = 16;
/// The most open files, each with a descriptor of the server and up to one device. Steam opens one for each virtual
/// controller.
const MAX_FILES: usize = 128;
/// The most reads and polls that wait, each with a descriptor, too. The kernel sends one poll for each open file, but any
/// number of threads can read one.
const MAX_WAITERS: usize = 2 * MAX_FILES;
const MAX_WRITE: u32 = 64 * 1024;

// uinput's ioctls (include/uapi/linux/uinput.h).
const UINPUT_IOCTL_BASE: u32 = b'U' as u32;
const UI_DEV_CREATE_NR: u32 = 1;
const UI_DEV_DESTROY_NR: u32 = 2;
const UI_ABS_SETUP_NR: u32 = 4;
/// `UI_SET_EVBIT` to `UI_SET_PROPBIT`: `_IOW('U', nr, int)`, but the value is the argument itself.
const UI_SET_BIT_NRS: std::ops::RangeInclusive<u32> = 100..=110;
const UI_SET_PHYS_NR: u32 = 108;
const UI_SET_KEYBIT_NR: u32 = 101;
const UI_SET_SWBIT_NR: u32 = 109;

// Key and switch codes (include/uapi/linux/input-event-codes.h).
const KEY_SYSRQ: u64 = 99;
const KEY_POWER: u64 = 116;
const KEY_SLEEP: u64 = 142;
const KEY_SUSPEND: u64 = 205;
const KEY_POWER2: u64 = 0x164;
const KEY_RESTART: u64 = 0x198;
const SW_LID: u64 = 0;
const SW_DOCK: u64 = 5;

/// Whether a `UI_SET_KEYBIT` or `UI_SET_SWBIT` asks for a key or switch that acts on the whole PC,
/// whoever sends it and whatever has the focus. logind reads the power, sleep, suspend and restart
/// keys and the lid and dock switches of every input device, and suspends, powers off or restarts
/// at them; the kernel itself reads SysRq (Print Screen) with Alt for its emergency commands, which
/// some distributions leave on. The udev rule also takes these devices from logind, but a rule can
/// be missing or old.
///
/// The proxy answers such a request with success and does not pass it on, so the device comes to be
/// as the application expects, and the kernel drops the events of a key that the device lacks.
fn acts_on_host(nr: u32, code: u64) -> bool {
	match nr {
		UI_SET_KEYBIT_NR => matches!(
			code,
			KEY_SYSRQ | KEY_POWER | KEY_SLEEP | KEY_SUSPEND | KEY_POWER2 | KEY_RESTART
		),
		UI_SET_SWBIT_NR => matches!(code, SW_LID | SW_DOCK),
		_ => false,
	}
}
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, nr: u32, size: u32) -> u32 {
	(dir << 30) | (size << 16) | (UINPUT_IOCTL_BASE << 8) | nr
}

/// `UI_SET_PHYS` on this (64-bit) process.
const UI_SET_PHYS: u32 = ioc(IOC_WRITE, UI_SET_PHYS_NR, std::mem::size_of::<usize>() as u32);
/// `UI_GET_SYSNAME(64)`.
const UI_GET_SYSNAME_64: u32 = ioc(IOC_READ, 44, 64);

/// The proxy of one session. Dropping it removes the device.
pub(super) struct UinputProxy {
	node: PathBuf,
	/// Closing this stops the thread.
	stop: Option<OwnedFd>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl UinputProxy {
	/// Create the device `device_name`; its devices get `phys` `<tag>uinput<N>`.
	/// Blocking: it waits until udevd has made the node.
	pub fn start(device_name: &str, tag: &str, seat_input: Option<InputSender>) -> Result<Self, String> {
		let name = format!("{PROXY_PREFIX}{device_name}");
		if !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
			return Err(format!("{device_name:?} is not valid in a device name"));
		}
		let cuse = open("/dev/cuse", libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK)
			.map_err(|e| format!("open /dev/cuse: {e}"))?;
		init(&cuse, &name)?;
		let node = PathBuf::from(format!("/dev/{name}"));
		wait_for_node(&node)?;

		let (stop_rx, stop_tx) =
			rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(|e| format!("create a pipe: {e}"))?;
		// SAFETY: plain syscall.
		let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
		if epoll < 0 {
			return Err(format!("epoll: {}", io::Error::last_os_error()));
		}
		// SAFETY: a new fd.
		let epoll = unsafe { OwnedFd::from_raw_fd(epoll) };
		let server = Server {
			cuse,
			epoll,
			phys_prefix: format!("{tag}uinput"),
			created: 0,
			files: HashMap::new(),
			seat_input: seat_input.map(SeatInputSender::new),
			seat_devices: HashMap::new(),
			waiters: HashMap::new(),
			next_token: 0,
			polled: HashSet::new(),
		};
		let thread = std::thread::Builder::new()
			.name("uinput-proxy".to_string())
			.spawn(move || {
				crate::session::scheduling::wake_early();
				server.run(&stop_rx)
			})
			.map_err(|e| format!("start the thread: {e}"))?;
		Ok(Self {
			node,
			stop: Some(stop_tx),
			thread: Some(thread),
		})
	}

	/// The device node, for bwrap to bind at `/dev/uinput`.
	pub fn node(&self) -> &Path {
		&self.node
	}
}

impl UinputProxy {
	pub(super) fn stop(mut self) -> bool {
		self.stop_worker()
	}

	fn stop_worker(&mut self) -> bool {
		self.stop.take();
		self.thread
			.take()
			.is_none_or(|thread| super::join_host_worker(thread, "uinput-proxy"))
	}
}

impl Drop for UinputProxy {
	fn drop(&mut self) {
		let _ = self.stop_worker();
	}
}

fn open(path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
	let path = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
	// SAFETY: valid path.
	let fd = unsafe { libc::open(path.as_ptr(), flags) };
	if fd < 0 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: a new fd.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Wait until `fd` is readable, for at most `timeout`.
fn wait_readable(fd: RawFd, timeout: Duration) -> bool {
	let mut pollfd = libc::pollfd {
		fd,
		events: libc::POLLIN,
		revents: 0,
	};
	// SAFETY: one valid pollfd.
	unsafe { libc::poll(&mut pollfd, 1, timeout.as_millis() as libc::c_int) > 0 }
}

/// Answer the kernel's `CUSE_INIT`: the protocol version, the device's name, a dynamic device
/// number and unrestricted ioctls (uinput's ioctls pass values and pointers that the kernel cannot
/// copy by itself).
fn init(cuse: &OwnedFd, name: &str) -> Result<(), String> {
	if !wait_readable(cuse.as_raw_fd(), NODE_TIMEOUT) {
		return Err("no CUSE_INIT from the kernel".into());
	}
	let mut buffer = vec![0u8; 8192];
	let n = rustix::io::read(cuse, &mut buffer).map_err(|e| format!("read CUSE_INIT: {e}"))?;
	let request = &buffer[..n];
	if request.len() < IN_HEADER + 16 || u32_at(request, 4) != CUSE_INIT {
		return Err("the kernel did not start with CUSE_INIT".into());
	}
	let unique = u64_at(request, 8);
	let kernel_major = u32_at(request, IN_HEADER);
	let kernel_minor = u32_at(request, IN_HEADER + 4);
	if kernel_major != FUSE_MAJOR || kernel_minor < 11 {
		return Err(format!(
			"the kernel's FUSE version {kernel_major}.{kernel_minor} is not supported"
		));
	}
	let mut body = Vec::new();
	for value in [
		FUSE_MAJOR,
		kernel_minor.min(FUSE_MINOR),
		0,
		CUSE_UNRESTRICTED_IOCTL,
		MAX_WRITE,
		MAX_WRITE,
		0, // device major: 0 lets the kernel choose
		0,
	] {
		body.extend_from_slice(&value.to_ne_bytes());
	}
	body.extend_from_slice(&[0u8; 40]); // spare
	body.extend_from_slice(format!("DEVNAME={name}\0").as_bytes());
	reply(cuse, unique, 0, &body).map_err(|e| format!("answer CUSE_INIT: {e}"))
}

/// Wait until the device node exists and udevd has applied its rules (the group and mode).
fn wait_for_node(node: &Path) -> Result<(), String> {
	let start = Instant::now();
	while start.elapsed() < NODE_TIMEOUT {
		if super::devices::is_ready(&node.to_string_lossy()) {
			return Ok(());
		}
		std::thread::sleep(Duration::from_millis(20));
	}
	if node.exists() {
		tracing::warn!(
			"Pyroshine may not open {}: its group and mode are wrong (is 60-pyroshine.rules installed?).",
			node.display()
		);
		return Ok(());
	}
	Err(format!("{} did not appear", node.display()))
}

fn u32_at(buffer: &[u8], offset: usize) -> u32 {
	u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap())
}

fn u64_at(buffer: &[u8], offset: usize) -> u64 {
	u64::from_ne_bytes(buffer[offset..offset + 8].try_into().unwrap())
}

/// Send a reply: a `fuse_out_header` (with `error` as a negative errno, or a notification code
/// when `unique` is 0) and the body.
fn reply(cuse: &OwnedFd, unique: u64, error: i32, body: &[u8]) -> io::Result<()> {
	let mut message = Vec::with_capacity(OUT_HEADER + body.len());
	message.extend_from_slice(&((OUT_HEADER + body.len()) as u32).to_ne_bytes());
	message.extend_from_slice(&error.to_ne_bytes());
	message.extend_from_slice(&unique.to_ne_bytes());
	message.extend_from_slice(body);
	match rustix::io::write(cuse, &message) {
		Ok(_) => Ok(()),
		// The request was interrupted, and the kernel no longer waits for it.
		Err(rustix::io::Errno::NOENT) => Ok(()),
		Err(e) => Err(e.into()),
	}
}

/// Something that waits for a real file to become readable.
enum Waiter {
	/// A blocking read: answer it when there is data.
	Read {
		unique: u64,
		fh: u64,
		size: usize,
		dup: OwnedFd,
	},
	/// A `poll` with a notification handle: notify the kernel.
	Poll { kh: u64, fh: u64, dup: OwnedFd },
}

impl Waiter {
	fn fh(&self) -> u64 {
		match self {
			Waiter::Read { fh, .. } | Waiter::Poll { fh, .. } => *fh,
		}
	}

	fn dup(&self) -> &OwnedFd {
		match self {
			Waiter::Read { dup, .. } | Waiter::Poll { dup, .. } => dup,
		}
	}
}

struct Server {
	cuse: OwnedFd,
	epoll: OwnedFd,
	/// The devices' `phys` without the number.
	phys_prefix: String,
	/// The number of devices created, for the next `phys`.
	created: u32,
	/// The real `/dev/uinput` files, by their handle.
	files: HashMap<u64, OwnedFd>,
	/// The compositor's input channel, in Game Mode only.
	seat_input: Option<SeatInputSender>,
	/// The relay state of each open file, by its handle; empty without `seat_input`.
	seat_devices: HashMap<u64, SeatDevice>,
	/// The waiters in the epoll set, by token.
	waiters: HashMap<u64, Waiter>,
	next_token: u64,
	/// The notification handles of the polls that wait.
	polled: HashSet<u64>,
}

impl Drop for Server {
	/// Release what the session's devices still hold on the seat: the real devices go with the
	/// files.
	fn drop(&mut self) {
		if let Some(tx) = &self.seat_input {
			for device in self.seat_devices.values_mut() {
				device.remove(tx);
			}
		}
	}
}

impl Server {
	fn run(mut self, stop: &OwnedFd) {
		let mut buffer = vec![0u8; MAX_WRITE as usize + 4096];
		loop {
			let mut fds = [&self.cuse, stop, &self.epoll].map(|fd| libc::pollfd {
				fd: fd.as_raw_fd(),
				events: libc::POLLIN,
				revents: 0,
			});
			// SAFETY: valid array.
			if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
				if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
					continue;
				}
				tracing::warn!("uinput proxy: poll failed: {}", io::Error::last_os_error());
				return;
			}
			if fds[1].revents != 0 {
				return;
			}
			if fds[2].revents != 0 {
				self.wake_waiters();
			}
			if fds[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
				tracing::warn!("uinput proxy: the CUSE device is gone.");
				return;
			}
			if fds[0].revents & libc::POLLIN != 0 {
				match rustix::io::read(&self.cuse, &mut buffer) {
					Ok(n) => self.handle(&buffer[..n]),
					Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR | rustix::io::Errno::NOENT) => {},
					Err(e) => {
						tracing::warn!("uinput proxy: read failed: {e}");
						return;
					},
				}
			}
		}
	}

	fn handle(&mut self, request: &[u8]) {
		if request.len() < IN_HEADER {
			return;
		}
		let opcode = u32_at(request, 4);
		let unique = u64_at(request, 8);
		let pid = u32_at(request, 32);
		let body = &request[IN_HEADER..];
		let result = match opcode {
			FUSE_OPEN => self.open(unique, pid),
			FUSE_READ if body.len() >= 40 => {
				self.read(unique, u64_at(body, 0), u32_at(body, 16) as usize, u32_at(body, 32))
			},
			FUSE_WRITE if body.len() >= 40 => self.write(unique, u64_at(body, 0), &body[40..]),
			FUSE_RELEASE if body.len() >= 8 => self.release(unique, u64_at(body, 0)),
			FUSE_FLUSH => reply(&self.cuse, unique, 0, &[]),
			FUSE_INTERRUPT if body.len() >= 8 => {
				self.interrupt(u64_at(body, 0));
				Ok(())
			},
			FUSE_IOCTL if body.len() >= 32 => self.ioctl(unique, body),
			FUSE_POLL if body.len() >= 24 => self.poll(unique, u64_at(body, 0), u64_at(body, 8), u32_at(body, 16)),
			_ => reply(&self.cuse, unique, -libc::ENOSYS, &[]),
		};
		if let Err(e) = result {
			tracing::debug!("uinput proxy: reply to opcode {opcode} failed: {e}");
		}
	}

	fn file(&self, fh: u64) -> Option<&OwnedFd> {
		self.files.get(&fh)
	}

	fn open(&mut self, unique: u64, pid: u32) -> io::Result<()> {
		if self.files.len() >= MAX_FILES {
			tracing::debug!(pid, "uinput proxy: too many files are open.");
			return reply(&self.cuse, unique, -libc::EMFILE, &[]);
		}
		let file = match open("/dev/uinput", libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC) {
			Ok(file) => file,
			Err(e) => {
				tracing::warn!("uinput proxy: open /dev/uinput for process {pid}: {e}");
				return reply(&self.cuse, unique, -e.raw_os_error().unwrap_or(libc::EIO), &[]);
			},
		};
		let fh = file.as_raw_fd() as u64;
		self.files.insert(fh, file);
		if self.seat_input.is_some() {
			self.seat_devices.insert(fh, SeatDevice::default());
		}
		tracing::debug!(pid, fh, "uinput proxy: open.");
		let mut body = Vec::new();
		body.extend_from_slice(&fh.to_ne_bytes());
		body.extend_from_slice(&(FOPEN_DIRECT_IO | FOPEN_NONSEEKABLE).to_ne_bytes());
		body.extend_from_slice(&0u32.to_ne_bytes());
		reply(&self.cuse, unique, 0, &body)
	}

	fn read(&mut self, unique: u64, fh: u64, size: usize, file_flags: u32) -> io::Result<()> {
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		let mut data = vec![0u8; size];
		match rustix::io::read(file, &mut data) {
			Ok(n) => reply(&self.cuse, unique, 0, &data[..n]),
			Err(rustix::io::Errno::AGAIN) if file_flags & libc::O_NONBLOCK as u32 == 0 => {
				if self.waiters.len() >= MAX_WAITERS {
					return reply(&self.cuse, unique, -libc::EMFILE, &[]);
				}
				// The caller blocks: answer when the real file has data.
				let dup = file.try_clone()?;
				self.wait(Waiter::Read { unique, fh, size, dup })
			},
			Err(e) => reply(&self.cuse, unique, -e.raw_os_error(), &[]),
		}
	}

	fn write(&mut self, unique: u64, fh: u64, data: &[u8]) -> io::Result<()> {
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		match rustix::io::write(file, data) {
			Ok(n) => {
				if let (Some(tx), Some(device)) = (&self.seat_input, self.seat_devices.get_mut(&fh)) {
					device.write(&data[..n], tx);
				}
				let mut body = (n as u32).to_ne_bytes().to_vec();
				body.extend_from_slice(&0u32.to_ne_bytes());
				reply(&self.cuse, unique, 0, &body)
			},
			Err(e) => reply(&self.cuse, unique, -e.raw_os_error(), &[]),
		}
	}

	fn release(&mut self, unique: u64, fh: u64) -> io::Result<()> {
		let tokens: Vec<u64> = self
			.waiters
			.iter()
			.filter(|(_, w)| w.fh() == fh)
			.map(|(token, _)| *token)
			.collect();
		for token in tokens {
			if let Some(waiter) = self.unwait(token)
				&& let Waiter::Read { unique, .. } = waiter
			{
				let _ = reply(&self.cuse, unique, -libc::EBADF, &[]);
			}
		}
		// Closing the real file destroys the devices that it created.
		self.files.remove(&fh);
		if let (Some(tx), Some(mut device)) = (&self.seat_input, self.seat_devices.remove(&fh)) {
			device.remove(tx);
		}
		tracing::debug!(fh, "uinput proxy: release.");
		reply(&self.cuse, unique, 0, &[])
	}

	fn interrupt(&mut self, interrupted: u64) {
		let token = self
			.waiters
			.iter()
			.find(|(_, w)| matches!(w, Waiter::Read { unique, .. } if *unique == interrupted))
			.map(|(token, _)| *token);
		if let Some(token) = token {
			self.unwait(token);
			let _ = reply(&self.cuse, interrupted, -libc::EINTR, &[]);
		}
	}

	fn poll(&mut self, unique: u64, fh: u64, kh: u64, flags: u32) -> io::Result<()> {
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		let mut pollfd = libc::pollfd {
			fd: file.as_raw_fd(),
			events: libc::POLLIN | libc::POLLOUT,
			revents: 0,
		};
		// SAFETY: one valid pollfd.
		unsafe { libc::poll(&mut pollfd, 1, 0) };
		if flags & FUSE_POLL_SCHEDULE_NOTIFY != 0 && pollfd.revents & libc::POLLIN == 0 && !self.polled.contains(&kh) {
			let dup = file.try_clone()?;
			self.polled.insert(kh);
			self.wait(Waiter::Poll { kh, fh, dup })?;
		}
		let mut body = (pollfd.revents as u32).to_ne_bytes().to_vec();
		body.extend_from_slice(&0u32.to_ne_bytes());
		reply(&self.cuse, unique, 0, &body)
	}

	fn ioctl(&mut self, unique: u64, body: &[u8]) -> io::Result<()> {
		let fh = u64_at(body, 0);
		let flags = u32_at(body, 8);
		let cmd = u32_at(body, 12);
		let arg = u64_at(body, 16);
		let in_size = u32_at(body, 24) as usize;
		let out_size = u32_at(body, 28) as usize;
		let in_data = &body[32..];
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		let fd = file.as_raw_fd();
		let (dir, nr, size) = (cmd >> 30, cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize);
		if (cmd >> 8) & 0xff != UINPUT_IOCTL_BASE {
			return reply(&self.cuse, unique, -libc::ENOTTY, &[]);
		}
		if flags & FUSE_IOCTL_32BIT != 0
			&& let Some(device) = self.seat_devices.get_mut(&fh)
		{
			device.exclude();
		}

		// The application's phys: keep the session's.
		if nr == UI_SET_PHYS_NR && dir == IOC_WRITE {
			return ioctl_reply(&self.cuse, unique, 0, &[]);
		}

		// Ioctls that pass a value, not a pointer.
		let is_value = (dir == 0 && (nr == UI_DEV_CREATE_NR || nr == UI_DEV_DESTROY_NR))
			|| (dir == IOC_WRITE && size == 4 && UI_SET_BIT_NRS.contains(&nr));
		if is_value {
			if dir == IOC_WRITE && acts_on_host(nr, arg) {
				// Print Screen still reaches the application through the compositor's seat.
				if arg == KEY_SYSRQ
					&& nr == UI_SET_KEYBIT_NR
					&& let Some(device) = self.seat_devices.get_mut(&fh)
				{
					device.set_bit(nr, arg);
				}
				tracing::debug!(
					nr,
					code = arg,
					"uinput proxy: left a key or switch of the whole PC out of a device."
				);
				return ioctl_reply(&self.cuse, unique, 0, &[]);
			}
			let mut tagged = false;
			if nr == UI_DEV_CREATE_NR && dir == 0 {
				let phys = CString::new(format!("{}{}", self.phys_prefix, self.created)).unwrap_or_default();
				self.created += 1;
				// SAFETY: a valid string for the ioctl.
				if unsafe { libc::ioctl(fd, UI_SET_PHYS as _, phys.as_ptr()) } < 0 {
					tracing::warn!("uinput proxy: UI_SET_PHYS failed: {}", io::Error::last_os_error());
				} else {
					tagged = true;
				}
			}
			// SAFETY: these ioctls take an integer argument.
			let result = unsafe { libc::ioctl(fd, cmd as _, arg as libc::c_ulong) };
			if result < 0 {
				return reply(&self.cuse, unique, -errno(), &[]);
			}
			if nr == UI_DEV_CREATE_NR {
				if tagged
					&& let Some(device) = self.seat_devices.get_mut(&fh)
					&& device.activate()
				{
					tracing::debug!(
						fh,
						"uinput proxy: forwarding session keyboard/pointer to the compositor."
					);
				}
				let mut name = [0u8; 64];
				// SAFETY: a buffer of the size in the ioctl number.
				unsafe { libc::ioctl(fd, UI_GET_SYSNAME_64 as _, name.as_mut_ptr()) };
				let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
				tracing::debug!(
					device = %String::from_utf8_lossy(&name[..end]),
					"uinput proxy: an application in the sandbox created an input device."
				);
			}
			if nr == UI_DEV_DESTROY_NR
				&& let (Some(tx), Some(device)) = (&self.seat_input, self.seat_devices.get_mut(&fh))
			{
				// The file can set up and create another device.
				std::mem::take(device).remove(tx);
			} else if dir == IOC_WRITE
				&& let Some(device) = self.seat_devices.get_mut(&fh)
			{
				device.set_bit(nr, arg);
			}
			return ioctl_reply(&self.cuse, unique, result, &[]);
		}

		// Ioctls with a pointer to a structure of the size in the ioctl number. The first request
		// has no data: ask the kernel to send it again with the caller's memory.
		let wants_in = dir & IOC_WRITE != 0 && size > 0;
		let wants_out = dir & IOC_READ != 0 && size > 0;
		if (wants_in && in_size < size) || (wants_out && out_size < size) {
			let iovec = [arg.to_ne_bytes(), (size as u64).to_ne_bytes()].concat();
			let mut message = Vec::new();
			message.extend_from_slice(&0i32.to_ne_bytes());
			message.extend_from_slice(&FUSE_IOCTL_RETRY.to_ne_bytes());
			message.extend_from_slice(&u32::from(wants_in).to_ne_bytes());
			message.extend_from_slice(&u32::from(wants_out).to_ne_bytes());
			if wants_in {
				message.extend_from_slice(&iovec);
			}
			if wants_out {
				message.extend_from_slice(&iovec);
			}
			return reply(&self.cuse, unique, 0, &message);
		}
		let mut data = vec![0u8; size.max(1)];
		if wants_in {
			if in_data.len() < size {
				return reply(&self.cuse, unique, -libc::EINVAL, &[]);
			}
			data[..size].copy_from_slice(&in_data[..size]);
		}
		// SAFETY: a buffer of the size in the ioctl number.
		let result = unsafe { libc::ioctl(fd, cmd as _, data.as_mut_ptr()) };
		if result < 0 {
			return reply(&self.cuse, unique, -errno(), &[]);
		}
		if nr == UI_ABS_SETUP_NR
			&& dir == IOC_WRITE
			&& let Some(device) = self.seat_devices.get_mut(&fh)
		{
			device.abs_setup(&data);
		}
		ioctl_reply(&self.cuse, unique, result, if wants_out { &data[..size] } else { &[] })
	}

	/// Add a waiter to the epoll set. Each waiter has a duplicate of the real file, so that one
	/// file can have more than one waiter.
	fn wait(&mut self, waiter: Waiter) -> io::Result<()> {
		let token = self.next_token;
		self.next_token += 1;
		let mut event = libc::epoll_event {
			events: (libc::EPOLLIN | libc::EPOLLONESHOT) as u32,
			u64: token,
		};
		// SAFETY: valid fds and event.
		if unsafe {
			libc::epoll_ctl(
				self.epoll.as_raw_fd(),
				libc::EPOLL_CTL_ADD,
				waiter.dup().as_raw_fd(),
				&mut event,
			)
		} < 0
		{
			return Err(io::Error::last_os_error());
		}
		self.waiters.insert(token, waiter);
		Ok(())
	}

	fn unwait(&mut self, token: u64) -> Option<Waiter> {
		let waiter = self.waiters.remove(&token)?;
		// SAFETY: valid fds.
		unsafe {
			libc::epoll_ctl(
				self.epoll.as_raw_fd(),
				libc::EPOLL_CTL_DEL,
				waiter.dup().as_raw_fd(),
				std::ptr::null_mut(),
			)
		};
		if let Waiter::Poll { kh, .. } = &waiter {
			self.polled.remove(kh);
		}
		Some(waiter)
	}

	fn wake_waiters(&mut self) {
		let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
		// SAFETY: valid buffer.
		let n = unsafe { libc::epoll_wait(self.epoll.as_raw_fd(), events.as_mut_ptr(), events.len() as i32, 0) };
		for event in &events[..n.max(0) as usize] {
			let token = event.u64;
			match self.unwait(token) {
				Some(Waiter::Poll { kh, .. }) => {
					let _ = reply(&self.cuse, 0, FUSE_NOTIFY_POLL, &kh.to_ne_bytes());
				},
				Some(Waiter::Read { unique, fh, size, .. }) => {
					// Read now; if another reader was faster, wait again.
					let _ = self.read(unique, fh, size, 0);
				},
				None => {},
			}
		}
	}
}

fn errno() -> i32 {
	io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// A `fuse_ioctl_out` with the result and the output data.
fn ioctl_reply(cuse: &OwnedFd, unique: u64, result: i32, out: &[u8]) -> io::Result<()> {
	let mut body = Vec::with_capacity(16 + out.len());
	body.extend_from_slice(&result.to_ne_bytes());
	body.extend_from_slice(&[0u8; 12]); // flags, in_iovs, out_iovs
	body.extend_from_slice(out);
	reply(cuse, unique, 0, &body)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ioctl_numbers() {
		// From linux/uinput.h on x86_64.
		assert_eq!(UI_SET_PHYS, 0x4008_556c);
		assert_eq!(UI_GET_SYSNAME_64, 0x8040_552c);
		assert_eq!(ioc(IOC_WRITE, 100, 4), 0x4004_5564); // UI_SET_EVBIT
	}

	/// A server whose replies come out of the pipe.
	fn server() -> (Server, OwnedFd) {
		let (replies, cuse) = rustix::pipe::pipe().unwrap();
		// SAFETY: plain syscall; a new fd.
		let epoll = unsafe { OwnedFd::from_raw_fd(libc::epoll_create1(libc::EPOLL_CLOEXEC)) };
		let server = Server {
			cuse,
			epoll,
			phys_prefix: String::new(),
			created: 0,
			files: HashMap::new(),
			seat_input: None,
			seat_devices: HashMap::new(),
			waiters: HashMap::new(),
			next_token: 0,
			polled: HashSet::new(),
		};
		(server, replies)
	}

	/// The error of the next reply, 0 without one.
	fn answer(replies: &OwnedFd) -> i32 {
		let mut header = [0; OUT_HEADER];
		assert_eq!(rustix::io::read(replies, &mut header).unwrap(), OUT_HEADER);
		let mut body = vec![0; u32_at(&header, 0) as usize - OUT_HEADER];
		if !body.is_empty() {
			assert_eq!(rustix::io::read(replies, &mut body).unwrap(), body.len());
		}
		-(u32_at(&header, 4) as i32)
	}

	/// What the real `/dev/uinput` says does not matter here; a PC may have none, or not allow it.
	#[test]
	fn a_program_cannot_open_the_device_without_end() {
		let (mut server, replies) = server();
		let any = |_| OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
		server.files = (0..MAX_FILES as u64).map(|fh| (1_000_000 + fh, any(fh))).collect();
		server.open(1, 0).unwrap();
		assert_eq!(answer(&replies), libc::EMFILE);
		assert_eq!(server.files.len(), MAX_FILES);
		server.release(2, 1_000_000).unwrap();
		assert_eq!(answer(&replies), 0);
		server.open(3, 0).unwrap();
		assert_ne!(answer(&replies), libc::EMFILE, "a file that was closed makes room");
	}

	/// The body of a `FUSE_IOCTL` request.
	fn ioctl_request(fh: u64, cmd: u32, arg: u64, data: &[u8]) -> Vec<u8> {
		let mut body = Vec::new();
		body.extend_from_slice(&fh.to_ne_bytes());
		body.extend_from_slice(&0u32.to_ne_bytes());
		body.extend_from_slice(&cmd.to_ne_bytes());
		body.extend_from_slice(&arg.to_ne_bytes());
		body.extend_from_slice(&(data.len() as u32).to_ne_bytes());
		body.extend_from_slice(&0u32.to_ne_bytes());
		body.extend_from_slice(data);
		body
	}

	fn set_bit(nr: u32) -> u32 {
		ioc(IOC_WRITE, nr, 4)
	}

	const KEY_A: u64 = 30;
	const EV_KEY: u64 = 1;
	const EV_SW: u64 = 5;
	const UI_SET_EVBIT_NR: u32 = 100;

	#[test]
	fn the_keys_and_switches_of_the_whole_pc_are_known() {
		for key in [99, 116, 142, 205, 0x164, 0x198] {
			assert!(acts_on_host(UI_SET_KEYBIT_NR, key), "key {key}");
		}
		// A, Delete, F12, Wake Up, and a gamepad's first button.
		for key in [30, 111, 88, 143, 0x130] {
			assert!(!acts_on_host(UI_SET_KEYBIT_NR, key), "key {key}");
		}
		assert!(acts_on_host(UI_SET_SWBIT_NR, 0) && acts_on_host(UI_SET_SWBIT_NR, 5));
		assert!(!acts_on_host(UI_SET_SWBIT_NR, 2), "a headphone switch");
		// The same numbers mean something else for other kinds of bits.
		assert!(!acts_on_host(UI_SET_EVBIT_NR, 0) && !acts_on_host(103, 5) && !acts_on_host(102, 0));
	}

	/// The file here is not a uinput device, so a request that the proxy passes on fails, and one
	/// that it keeps to itself succeeds.
	#[test]
	fn a_power_key_is_not_passed_on_to_the_device() {
		let (mut server, replies) = server();
		server.files.insert(
			7,
			std::fs::File::options().write(true).open("/dev/null").unwrap().into(),
		);
		server
			.ioctl(1, &ioctl_request(7, set_bit(UI_SET_KEYBIT_NR), KEY_A, &[]))
			.unwrap();
		assert_eq!(answer(&replies), libc::ENOTTY, "an ordinary key goes to the device");
		for (unique, key) in [KEY_POWER, KEY_SLEEP, KEY_SUSPEND, KEY_POWER2, KEY_RESTART, KEY_SYSRQ]
			.into_iter()
			.enumerate()
		{
			server
				.ioctl(unique as u64, &ioctl_request(7, set_bit(UI_SET_KEYBIT_NR), key, &[]))
				.unwrap();
			assert_eq!(answer(&replies), 0, "key {key}");
		}
		server
			.ioctl(9, &ioctl_request(7, set_bit(UI_SET_SWBIT_NR), SW_LID, &[]))
			.unwrap();
		assert_eq!(answer(&replies), 0);
	}

	/// Print Screen is the SysRq key. In Game Mode an application's keyboard still sends it, through
	/// the compositor; a power key goes nowhere.
	#[test]
	fn print_screen_still_goes_to_the_compositor() {
		for (key, relayed) in [(KEY_SYSRQ, true), (KEY_POWER, false)] {
			let (mut server, replies) = server();
			server.files.insert(
				7,
				std::fs::File::options().write(true).open("/dev/null").unwrap().into(),
			);
			let mut device = SeatDevice::default();
			device.set_bit(UI_SET_EVBIT_NR, EV_KEY);
			server.seat_devices.insert(7, device);
			server
				.ioctl(1, &ioctl_request(7, set_bit(UI_SET_KEYBIT_NR), key, &[]))
				.unwrap();
			assert_eq!(answer(&replies), 0);
			let device = server.seat_devices.get_mut(&7).unwrap();
			assert_eq!(device.activate(), relayed, "key {key}");
		}
	}

	/// With the real `/dev/uinput`: the device that the kernel makes has the ordinary key and none
	/// of the others, whatever the application asked for.
	#[test]
	#[ignore = "creates a real input device through /dev/uinput"]
	fn the_real_device_has_no_power_key_and_no_lid() {
		const UI_DEV_SETUP: u32 = ioc(IOC_WRITE, 3, 92);
		let phys_prefix = format!("moonshine/pyroshine-test-{}/", std::process::id());
		let (mut server, replies) = server();
		server.phys_prefix = phys_prefix.clone();
		server.open(1, 0).unwrap();
		let mut header = [0; OUT_HEADER];
		assert_eq!(rustix::io::read(&replies, &mut header).unwrap(), OUT_HEADER);
		assert_eq!(u32_at(&header, 4), 0, "/dev/uinput opens");
		let mut body = [0; 16];
		assert_eq!(rustix::io::read(&replies, &mut body).unwrap(), body.len());
		let fh = u64_at(&body, 0);

		let mut unique = 1;
		let mut send = |server: &mut Server, cmd: u32, arg: u64, data: &[u8]| {
			unique += 1;
			server.ioctl(unique, &ioctl_request(fh, cmd, arg, data)).unwrap();
			let mut header = [0; OUT_HEADER];
			assert_eq!(rustix::io::read(&replies, &mut header).unwrap(), OUT_HEADER);
			let mut rest = vec![0; u32_at(&header, 0) as usize - OUT_HEADER];
			if !rest.is_empty() {
				assert_eq!(rustix::io::read(&replies, &mut rest).unwrap(), rest.len());
			}
			assert_eq!(u32_at(&header, 4), 0, "ioctl {cmd:#x} with {arg}");
		};
		send(&mut server, set_bit(UI_SET_EVBIT_NR), EV_KEY, &[]);
		send(&mut server, set_bit(UI_SET_EVBIT_NR), EV_SW, &[]);
		for key in [
			KEY_A,
			KEY_SYSRQ,
			KEY_POWER,
			KEY_SLEEP,
			KEY_SUSPEND,
			KEY_POWER2,
			KEY_RESTART,
		] {
			send(&mut server, set_bit(UI_SET_KEYBIT_NR), key, &[]);
		}
		for switch in [SW_LID, SW_DOCK, 2] {
			send(&mut server, set_bit(UI_SET_SWBIT_NR), switch, &[]);
		}
		// struct uinput_setup: input_id (bus, vendor, product, version), name[80], ff_effects_max.
		let mut setup = vec![0u8; 92];
		setup[0..2].copy_from_slice(&6u16.to_ne_bytes()); // BUS_VIRTUAL
		let name = b"Pyroshine test keyboard";
		setup[8..8 + name.len()].copy_from_slice(name);
		send(&mut server, UI_DEV_SETUP, 0, &setup);
		send(&mut server, ioc(0, UI_DEV_CREATE_NR, 0), 0, &[]);

		let device = std::fs::read_dir("/sys/devices/virtual/input")
			.unwrap()
			.flatten()
			.map(|entry| entry.path())
			.find(|path| std::fs::read_to_string(path.join("phys")).is_ok_and(|phys| phys.starts_with(&phys_prefix)))
			.expect("the device exists");
		let keys = std::fs::read_to_string(device.join("capabilities/key")).unwrap();
		let switches = std::fs::read_to_string(device.join("capabilities/sw")).unwrap();
		send(&mut server, ioc(0, UI_DEV_DESTROY_NR, 0), 0, &[]);

		let has = super::super::hostdev::bitmap_has;
		assert!(has(&keys, KEY_A as usize), "{keys}");
		for key in [KEY_SYSRQ, KEY_POWER, KEY_SLEEP, KEY_SUSPEND, KEY_POWER2, KEY_RESTART] {
			assert!(!has(&keys, key as usize), "key {key} in {keys}");
		}
		assert!(has(&switches, 2), "{switches}");
		assert!(
			!has(&switches, SW_LID as usize) && !has(&switches, SW_DOCK as usize),
			"{switches}"
		);
	}

	#[test]
	fn a_program_cannot_wait_for_the_device_without_end() {
		let (mut server, replies) = server();
		let (silent, _writer) =
			rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK).unwrap();
		server.files.insert(1, silent);
		for unique in 0..MAX_WAITERS as u64 + 5 {
			server.read(unique, 1, 24, 0).unwrap();
		}
		assert_eq!(server.waiters.len(), MAX_WAITERS);
		for _ in 0..5 {
			assert_eq!(answer(&replies), libc::EMFILE);
		}
	}
}
