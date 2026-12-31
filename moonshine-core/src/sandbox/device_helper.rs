//! The sandbox-devices helper: mounts device nodes into a running sandbox, and removes them.
//!
//! The sandbox's `/dev/input` is a tmpfs that starts empty. A process without root cannot create
//! device nodes, so a node must be a bind mount of the host's node. To mount in the sandbox, a
//! process must enter its namespaces, and after that it no longer sees the host's `/dev`. So:
//!
//! 1. bwrap mounts the host's `/dev` at [`HOSTDEV`] in the sandbox, and the init waits for its go.
//! 2. The device helper joins the user namespace that owns the sandbox's mount namespace (bwrap nests two
//!    user namespaces; the outer one owns the mounts), then the mount namespace itself.
//! 3. It makes K: a private copy of the sandbox's mount namespace that keeps [`HOSTDEV`]. Then it
//!    unmounts [`HOSTDEV`] in the sandbox, opens the sandbox's `/dev`, and Pyroshine lets the
//!    application start.
//! 4. `add <node> <device>`: find the node in the host's `/dev`, check that it is that device, clone
//!    it in K (`open_tree`), go back to the sandbox, create an empty placeholder file, and attach the
//!    clone on it (`move_mount`). Repeat in each nested mount namespace, such as pressure-vessel's:
//!    those copied the sandbox's mounts when they started, and do not get new ones.
//! 5. `remove <node>`: unmount it in the sandbox, and delete the placeholder. Deleting a mount point
//!    also detaches it in the other namespaces (Linux 3.18 and later).
//!
//! The application may rename and replace everything in the sandbox's `/run` and `/dev`, which K
//! shares. So both `/dev` folders are opened before it starts, and every step after that goes from
//! these descriptors, by names that are no links.
//!
//! Before the application starts, it also keeps the X servers' lock files in place, when the sandbox
//! has the host's `/tmp`.
//!
//! The commands come on a `SOCK_SEQPACKET` socket at fd 3, one per packet. Each gets the reply `ok`
//! or `error <message>`. The device helper exits when the socket closes.
//!
//! This uses `open_tree` and `move_mount` (Linux 5.2). It must run single-threaded: `setns` into a
//! user namespace refuses a process with more than one thread.

use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr};
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags, Stat};
use rustix::io::Errno;

use crate::untrusted::Folder;

/// Where bwrap mounts the host's `/dev` in the sandbox. The device helper removes it before the
/// application starts.
pub(super) const HOSTDEV: &str = "/run/.moonshine-hostdev";

/// The fd of the command socket in the device helper.
pub(super) const SOCKET_FD: RawFd = 3;

/// The reply that says the device helper is ready.
pub(super) const READY: &str = "ready";

/// The helper's second argument for a sandbox that has the host's `/tmp`: see [`keep_x11_locks`].
pub(super) const KEEP_X11_LOCKS: &str = "keep-x11-locks";

const NS_GET_USERNS: libc::c_ulong = 0xb701;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;

pub(super) fn run(args: &[String]) -> i32 {
	// SAFETY: fd 3 is the socket Pyroshine passed; nothing else owns it.
	let socket = unsafe { OwnedFd::from_raw_fd(SOCKET_FD) };
	let Some(pid) = args.first().and_then(|a| a.parse::<i32>().ok()) else {
		let _ = send(&socket, "error expected the PID of the sandbox's init");
		return 1;
	};
	let helper = match DeviceHelper::enter(pid) {
		Ok(helper) => helper,
		Err(e) => {
			let _ = send(&socket, &format!("error {e}"));
			return 1;
		},
	};
	if args.get(1).is_some_and(|argument| argument == KEEP_X11_LOCKS) {
		keep_x11_locks();
	}
	if send(&socket, READY).is_err() {
		return 1;
	}

	let mut buffer = [0u8; 512];
	loop {
		// SAFETY: valid buffer.
		let n = unsafe { libc::recv(socket.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0) };
		if n <= 0 {
			// End of file: Pyroshine closed the socket (the session ended), or an error.
			return 0;
		}
		let request = String::from_utf8_lossy(&buffer[..n as usize]).into_owned();
		let reply = match parse_request(&request) {
			Ok(Request::Add(node, device)) => helper.add(&node, device),
			Ok(Request::Remove(node)) => helper.remove(&node),
			Err(e) => Err(e),
		};
		let reply = match reply {
			Ok(()) => "ok".to_string(),
			Err(e) => format!("error {e}"),
		};
		if send(&socket, &reply).is_err() {
			return 1;
		}
	}
}

/// Which device a node is: its kind and its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Device {
	block: bool,
	major: u32,
	minor: u32,
}

impl Device {
	/// `None` for what is no device.
	fn of(stat: &Stat) -> Option<Self> {
		let block = match FileType::from_raw_mode(stat.st_mode) {
			FileType::CharacterDevice => false,
			FileType::BlockDevice => true,
			_ => return None,
		};
		Some(Self {
			block,
			major: rustix::fs::major(stat.st_rdev),
			minor: rustix::fs::minor(stat.st_rdev),
		})
	}

	/// The device at `path`. `None` for anything else, also a link to one.
	pub fn at(path: &str) -> Option<Self> {
		Self::of(&rustix::fs::lstat(path).ok()?)
	}

	/// Its link in `/sys`, which leads to its sysfs folder.
	pub fn sysfs_link(&self) -> String {
		let kind = if self.block { "block" } else { "char" };
		format!("/sys/dev/{kind}/{}:{}", self.major, self.minor)
	}

	/// Read what [`Display`](fmt::Display) writes.
	fn parse(text: &str) -> Option<Self> {
		let (block, number) = match text.strip_prefix('c') {
			Some(number) => (false, number),
			None => (true, text.strip_prefix('b')?),
		};
		let (major, minor) = number.split_once(':')?;
		Some(Self {
			block,
			major: major.parse().ok()?,
			minor: minor.parse().ok()?,
		})
	}
}

/// As in `c13:80`, or for a block device `b8:16`.
impl fmt::Display for Device {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let kind = if self.block { 'b' } else { 'c' };
		write!(f, "{kind}{}:{}", self.major, self.minor)
	}
}

/// An [allowed](is_allowed_node) node, by its path in `/dev`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Node(String);

impl Node {
	fn parse(node: &str) -> Option<Self> {
		let inside = node.strip_prefix("/dev/").filter(|_| is_allowed_node(node))?;
		Some(Self(inside.to_string()))
	}

	/// Its name, if it is in `/dev/input`.
	fn in_input(&self) -> Option<&str> {
		self.0.strip_prefix("input/")
	}

	fn name(&self) -> &str {
		self.in_input().unwrap_or(&self.0)
	}

	/// Where it is mounted: a hidden name in the same folder, which its own name links to.
	fn hidden_name(&self) -> String {
		format!(".moonshine-{}", self.name())
	}
}

impl fmt::Display for Node {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "/dev/{}", self.0)
	}
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Request {
	/// Add the node, if it is this device.
	Add(Node, Device),
	Remove(Node),
}

/// The text of a request to add `node`, which is `device`.
pub(super) fn add_request(node: &str, device: Device) -> String {
	format!("add {node} {device}")
}

pub(super) fn remove_request(node: &str) -> String {
	format!("remove {node}")
}

/// Parse an [`add_request`] or a [`remove_request`]. Only nodes in `/dev/input/` and directly in
/// `/dev` are accepted (see [`is_allowed_node`]).
pub(super) fn parse_request(request: &str) -> Result<Request, String> {
	let bad = || format!("bad request {request:?}");
	let (command, rest) = request.split_once(' ').ok_or_else(bad)?;
	let (node, device) = match command {
		"add" => rest.split_once(' ').map(|(node, device)| (node, Some(device))),
		"remove" => Some((rest, None)),
		_ => None,
	}
	.ok_or_else(bad)?;
	let node = Node::parse(node).ok_or_else(|| format!("{node:?} is not an input device"))?;
	Ok(match device {
		Some(device) => Request::Add(node, Device::parse(device).ok_or_else(bad)?),
		None => Request::Remove(node),
	})
}

/// The nodes that the device helper may add: input nodes in `/dev/input`, and nodes directly in
/// `/dev`, except the ones that create input devices (`uinput`, `uhid`, Pyroshine's proxies).
pub(super) fn is_allowed_node(node: &str) -> bool {
	if let Some(name) = node.strip_prefix("/dev/input/") {
		return !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric());
	}
	let Some(name) = node.strip_prefix("/dev/") else {
		return false;
	};
	!name.is_empty()
		&& !name.starts_with('.')
		&& name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
		&& name != "input"
		&& !super::hostdev::creates_devices(name)
}

fn send(socket: &OwnedFd, message: &str) -> io::Result<()> {
	// SAFETY: valid buffer.
	let n = unsafe {
		libc::send(
			socket.as_raw_fd(),
			message.as_ptr().cast(),
			message.len(),
			libc::MSG_NOSIGNAL,
		)
	};
	if n < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Mount each X11 lock file (`/tmp/.X<n>-lock`) on itself, in the sandbox that this process entered.
///
/// An X server that the application starts cannot see the host's processes, so it takes each lock file
/// for a stale one and removes it, taking the display of a running X server. A mount point cannot be
/// removed: it skips them. This is not left to bwrap, which would not start when an X server ends, and
/// its file goes, between looking for the files and mounting them.
fn keep_x11_locks() {
	for lock in super::launcher::x11_locks() {
		match lock.to_str().map(mount_on_itself) {
			None | Some(Ok(())) => {},
			Some(Err(e)) if e.kind() == io::ErrorKind::NotFound => {},
			Some(Err(e)) => eprintln!("moonshine sandbox-devices: keep {}: {e}", lock.display()),
		}
	}
}

/// Mount the file at `path` on itself, read-only.
fn mount_on_itself(path: &str) -> io::Result<()> {
	/// `struct mount_attr` of `mount_setattr(2)`.
	#[repr(C)]
	struct Attributes {
		set: u64,
		clear: u64,
		propagation: u64,
		userns_fd: u64,
	}
	const MOUNT_ATTR_RDONLY: u64 = 1;

	let file = open(path, libc::O_PATH | libc::O_NOFOLLOW)?;
	let tree = clone_mount(&file)?;
	let read_only = Attributes {
		set: MOUNT_ATTR_RDONLY,
		clear: 0,
		propagation: 0,
		userns_fd: 0,
	};
	// A kernel before 5.12 cannot do this. The file is a mount point without it, too.
	// SAFETY: a valid descriptor and path, and a structure of the given size.
	unsafe {
		libc::syscall(
			libc::SYS_mount_setattr,
			tree.as_raw_fd(),
			c"".as_ptr(),
			libc::AT_EMPTY_PATH,
			&raw const read_only,
			size_of::<Attributes>(),
		)
	};
	let target = CString::new(path).map_err(io::Error::other)?;
	// SAFETY: a valid descriptor and valid paths.
	let moved = unsafe {
		libc::syscall(
			libc::SYS_move_mount,
			tree.as_raw_fd(),
			c"".as_ptr(),
			libc::AT_FDCWD,
			target.as_ptr(),
			MOVE_MOUNT_F_EMPTY_PATH,
		)
	};
	check(moved as libc::c_int)
}

/// A detached mount of an opened file. The file's mount must be in this process's namespace.
fn clone_mount(file: &OwnedFd) -> io::Result<OwnedFd> {
	// SAFETY: a valid descriptor and path; the flags are valid for open_tree.
	let tree = unsafe {
		libc::syscall(
			libc::SYS_open_tree,
			file.as_raw_fd(),
			c"".as_ptr(),
			libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC | libc::AT_EMPTY_PATH as libc::c_uint,
		)
	};
	check(tree as libc::c_int)?;
	// SAFETY: a new descriptor from open_tree.
	Ok(unsafe { OwnedFd::from_raw_fd(tree as RawFd) })
}

struct DeviceHelper {
	/// The init's host PID: the root of the sandbox's process tree.
	init_pid: i32,
	/// The host's `/proc`, opened before entering the sandbox (where `/proc` is the sandbox's).
	host_proc: OwnedFd,
	/// The sandbox's mount namespace.
	sandbox_ns: OwnedFd,
	/// K: a private copy of the sandbox's mount namespace that still has [`HOSTDEV`].
	shadow_ns: OwnedFd,
	/// The host's `/dev`, on its mount in K. Opened before the application starts.
	host_dev: Folder,
	/// The sandbox's `/dev`, opened before the application starts.
	sandbox_dev: DevFolders,
}

/// The folders for nodes: a `/dev` and the `input` in it.
struct DevFolders {
	dev: Folder,
	input: Folder,
}

impl DevFolders {
	/// The ones of the namespace that this process is in. `None` when one of them is no folder.
	fn open() -> io::Result<Option<Self>> {
		let Some(dev) = Folder::open(Path::new("/"))?.folder(OsStr::new("dev"))? else {
			return Ok(None);
		};
		Ok(dev.folder(OsStr::new("input"))?.map(|input| Self { dev, input }))
	}

	fn of(&self, node: &Node) -> &Folder {
		match node.in_input() {
			Some(_) => &self.input,
			None => &self.dev,
		}
	}
}

impl DeviceHelper {
	fn enter(init_pid: i32) -> Result<Self, String> {
		let host_proc = open("/proc", libc::O_DIRECTORY | libc::O_RDONLY).map_err(|e| format!("open /proc: {e}"))?;
		let sandbox_ns = openat(&host_proc, &format!("{init_pid}/ns/mnt"), libc::O_RDONLY)
			.map_err(|e| format!("open the sandbox's mount namespace: {e}"))?;
		join(&sandbox_ns).map_err(|e| format!("enter the sandbox: {e}"))?;

		// K: a private copy, so that unmounting HOSTDEV in the sandbox does not remove it here.
		// SAFETY: plain syscalls.
		check(unsafe { libc::unshare(libc::CLONE_NEWNS) }).map_err(|e| format!("unshare: {e}"))?;
		check(unsafe {
			libc::mount(
				std::ptr::null(),
				c"/".as_ptr(),
				std::ptr::null(),
				libc::MS_REC | libc::MS_PRIVATE,
				std::ptr::null(),
			)
		})
		.map_err(|e| format!("make the copy private: {e}"))?;
		let shadow_ns = openat(&host_proc, "self/ns/mnt", libc::O_RDONLY).map_err(|e| format!("open the copy: {e}"))?;
		let host_dev = Folder::open(Path::new(HOSTDEV)).map_err(|e| format!("open {HOSTDEV}: {e}"))?;

		// Hide the host's /dev from the application. Keep the empty folder: deleting a mount point
		// would also unmount it in K.
		setns(&sandbox_ns).map_err(|e| format!("return to the sandbox: {e}"))?;
		let hostdev = cstring(HOSTDEV)?;
		// SAFETY: valid path.
		check(unsafe { libc::umount2(hostdev.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) })
			.map_err(|e| format!("unmount {HOSTDEV}: {e}"))?;
		let sandbox_dev = DevFolders::open()
			.map_err(|e| format!("open the sandbox's /dev: {e}"))?
			.ok_or("the sandbox has no /dev/input")?;

		Ok(Self {
			init_pid,
			host_proc,
			sandbox_ns,
			shadow_ns,
			host_dev,
			sandbox_dev,
		})
	}

	fn add(&self, node: &Node, device: Device) -> Result<(), String> {
		let source = open_node(&self.host_dev, node, device)?;
		let folder = self.sandbox_dev.of(node);
		mount_then_publish(folder, node, |hidden| {
			attach(&self.clone_node(&source, node)?, folder, hidden)?;

			// Nested mount namespaces (pressure-vessel, Steam's runtime). Best effort: the node is in
			// the sandbox now, so a failure here must not stop the other namespaces, or the remove.
			for pid in self.nested_namespaces() {
				if let Err(e) = self
					.clone_node(&source, node)
					.and_then(|tree| self.attach_in(pid, &tree, node))
				{
					eprintln!("moonshine sandbox-devices: add {node} in the namespace of {pid}: {e}");
				}
			}
			Ok(())
		})
	}

	fn remove(&self, node: &Node) -> Result<(), String> {
		let folder = self.sandbox_dev.of(node);
		let found = folder.find(OsStr::new(node.name())).ok().flatten();
		// A node that bwrap mounted at the start has no link.
		if !found.is_some_and(|found| found.is_link()) {
			return detach(folder, node.name());
		}
		// The link first: a link that stays would keep a later node of this name out.
		let unlinked = folder
			.remove_file(OsStr::new(node.name()))
			.map_err(|e| format!("unlink {node}: {e}"));
		let detached = detach(folder, &node.hidden_name());
		unlinked.and(detached)
	}

	/// A detached copy of the host's node, opened as `source`. The clone is made in K, where the
	/// host's `/dev` is still mounted. A detached mount can only be cloned in the namespace that owns
	/// its source, so this also must happen here, and not in a nested namespace.
	fn clone_node(&self, source: &OwnedFd, node: &Node) -> Result<OwnedFd, String> {
		setns(&self.shadow_ns).map_err(|e| format!("enter the copy: {e}"))?;
		let tree = clone_mount(source).map_err(|e| format!("clone {node}: {e}"));
		setns(&self.sandbox_ns).map_err(|e| format!("return to the sandbox: {e}"))?;
		tree
	}

	/// Attach a cloned node in another mount namespace. A process cannot return to a parent user
	/// namespace, so a forked child enters the nested one.
	fn attach_in(&self, pid: i32, tree: &OwnedFd, node: &Node) -> Result<(), String> {
		let ns = openat(&self.host_proc, &format!("{pid}/ns/mnt"), libc::O_RDONLY)
			.map_err(|e| format!("open the namespace of {pid}: {e}"))?;
		// SAFETY: the device helper is single-threaded, so the child can run normal code after fork.
		let child = unsafe { libc::fork() };
		if child < 0 {
			return Err(format!("fork: {}", io::Error::last_os_error()));
		}
		if child == 0 {
			let code = match join(&ns) {
				Err(_) => 1,
				Ok(()) => i32::from(attach_nested(tree, node).is_err()),
			};
			// SAFETY: exit the child without running the parent's destructors.
			unsafe { libc::_exit(code) };
		}
		let mut status = 0;
		// SAFETY: valid pointer.
		unsafe { libc::waitpid(child, &mut status, 0) };
		if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
			Ok(())
		} else {
			Err(format!("attach in the namespace of {pid} failed"))
		}
	}

	/// One process for each mount namespace in the sandbox, other than the sandbox's own.
	fn nested_namespaces(&self) -> Vec<i32> {
		let own = self.namespace_id(self.init_pid);
		let mut children = self.children();
		let mut seen = HashSet::new();
		let mut pids = Vec::new();
		let mut stack = vec![self.init_pid];
		while let Some(pid) = stack.pop() {
			if let Some(id) = self.namespace_id(pid)
				&& Some(id) != own
				&& seen.insert(id)
			{
				pids.push(pid);
			}
			stack.extend(children.remove(&pid).unwrap_or_default());
		}
		pids
	}

	fn namespace_id(&self, pid: i32) -> Option<u64> {
		let path = cstring(&format!("{pid}/ns/mnt")).ok()?;
		// SAFETY: valid pointers.
		let mut stat: libc::stat = unsafe { std::mem::zeroed() };
		let result = unsafe { libc::fstatat(self.host_proc.as_raw_fd(), path.as_ptr(), &mut stat, 0) };
		(result == 0).then_some(stat.st_ino)
	}

	/// The children of each process, by the parent in its `<pid>/stat`. Not `<pid>/task/<tid>/children`:
	/// kernels without `CONFIG_PROC_CHILDREN` (Unraid's, for one) do not have it.
	fn children(&self) -> HashMap<i32, Vec<i32>> {
		let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
		for entry in read_dir_at(&self.host_proc, ".").unwrap_or_default() {
			if let Ok(pid) = entry.parse::<i32>()
				&& let Ok(stat) = read_at(&self.host_proc, &format!("{pid}/stat"))
				&& let Some(parent) = parent_of(&stat)
			{
				children.entry(parent).or_default().push(pid);
			}
		}
		children
	}
}

/// Open `node` in the host's `/dev`, if it is `device`: the application may not get another one,
/// whatever has the node's name by now.
fn open_node(host_dev: &Folder, node: &Node, device: Device) -> Result<OwnedFd, String> {
	let file = open_beneath(host_dev, Path::new(&node.0)).map_err(|e| format!("open {node}: {e}"))?;
	let stat = rustix::fs::fstat(&file).map_err(|e| format!("look at {node}: {e}"))?;
	match Device::of(&stat) {
		Some(found) if found == device => Ok(file),
		Some(found) => Err(format!("{node} is the device {found}, not {device}")),
		None => Err(format!("{node} is no device")),
	}
}

/// Open what is at `path` in `folder`, without a link or a way out of the folder. By descriptor
/// only: it cannot be read or written.
fn open_beneath(folder: &Folder, path: &Path) -> io::Result<OwnedFd> {
	let resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
	match rustix::fs::openat2(folder, path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty(), resolve) {
		// Linux before 5.6, or the system call filter of an older container runtime.
		Err(Errno::NOSYS | Errno::PERM) => open_by_steps(folder, path),
		result => Ok(result?),
	}
}

/// [`open_beneath`] without `openat2`. Opens a link at `path` as the link that it is.
fn open_by_steps(folder: &Folder, path: &Path) -> io::Result<OwnedFd> {
	let (folder, name) = folder.parent_of(path)?.ok_or(io::ErrorKind::NotFound)?;
	open_itself(&folder, name)
}

/// Open what has the `name` in `folder`, also a link.
fn open_itself(folder: &Folder, name: &OsStr) -> io::Result<OwnedFd> {
	let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
	Ok(rustix::fs::openat(folder, name, flags, Mode::empty())?)
}

/// Wine opens a node as soon as its name appears. So publish the name, a relative link, only after
/// the device is mounted, at its hidden name, in the sandbox and the nested namespaces.
fn mount_then_publish(
	folder: &Folder,
	node: &Node,
	mount: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
	let hidden = node.hidden_name();
	mount(&hidden)?;
	if let Err(e) = rustix::fs::symlinkat(&hidden, folder, node.name()) {
		let _ = detach(folder, &hidden);
		return Err(format!("publish {node}: {e}"));
	}
	Ok(())
}

/// Mount the cloned node on the file `name` in `folder`, in the current namespace.
fn attach(tree: &OwnedFd, folder: &Folder, name: &str) -> Result<(), String> {
	let place = placeholder(folder, OsStr::new(name)).map_err(|e| format!("create {name}: {e}"))?;
	// SAFETY: valid fds and paths.
	let moved = unsafe {
		libc::syscall(
			libc::SYS_move_mount,
			tree.as_raw_fd(),
			c"".as_ptr(),
			place.as_raw_fd(),
			c"".as_ptr(),
			MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
		)
	};
	check(moved as libc::c_int).map_err(|e| format!("mount {name}: {e}"))
}

/// The file `name` in `folder` to mount a node on, made if it is not there.
fn placeholder(folder: &Folder, name: &OsStr) -> io::Result<OwnedFd> {
	match folder.make_file(name) {
		// In a nested namespace, which has the same tmpfs, maybe read-only.
		Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {},
		file => return file.map(OwnedFd::from),
	}
	let place = open_itself(folder, name)?;
	match FileType::from_raw_mode(rustix::fs::fstat(&place)?.st_mode) {
		FileType::Symlink => Err(Errno::LOOP.into()),
		_ => Ok(place),
	}
}

/// Attach a cloned node in the nested namespace that this process is in. One without `/dev/input`
/// has a `/dev` of its own (for example `bwrap --dev`), without the sandbox's pads: it is skipped.
fn attach_nested(tree: &OwnedFd, node: &Node) -> Result<(), String> {
	let Some(folders) = DevFolders::open().map_err(|e| e.to_string())? else {
		return Ok(());
	};
	let folder = folders.of(node);
	let hidden = node.hidden_name();
	// With a shared directory the placeholder already exists, even if the runtime has a read-only
	// bind. A private directory never sees the sandbox's symlink: there the node has its own name.
	match folder.find(OsStr::new(&hidden)) {
		Ok(Some(_)) => attach(tree, folder, &hidden),
		_ => attach(tree, folder, node.name()),
	}
}

/// Unmount the node on the file `name` in `folder`, and delete the file.
fn detach(folder: &Folder, name: &str) -> Result<(), String> {
	let target = cstring(name)?;
	// `umount2` takes no descriptor, and `/proc/self/fd` is not there: `/proc` is the sandbox's,
	// which does not know this process. So the folder becomes the working directory. Each `setns`
	// changes that again.
	let unmounted = rustix::process::fchdir(folder)
		.map_err(io::Error::from)
		// SAFETY: valid path.
		.and_then(|()| check(unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) }));
	let unlinked = rustix::fs::unlinkat(folder, name, AtFlags::empty());
	match (unmounted, unlinked) {
		(_, Ok(())) => Ok(()),
		(Err(e), Err(_)) => Err(format!("remove {name}: {e}")),
		(Ok(()), Err(e)) => Err(format!("delete {name}: {e}")),
	}
}

/// Join the user namespace that owns a mount namespace, then the mount namespace.
fn join(mount_ns: &OwnedFd) -> io::Result<()> {
	// SAFETY: a valid fd; the ioctl returns a new fd.
	let owner = unsafe { libc::ioctl(mount_ns.as_raw_fd(), NS_GET_USERNS) };
	check(owner)?;
	// SAFETY: a new fd from the ioctl.
	let owner = unsafe { OwnedFd::from_raw_fd(owner) };
	// SAFETY: valid fds.
	check(unsafe { libc::setns(owner.as_raw_fd(), libc::CLONE_NEWUSER) })?;
	setns(mount_ns)
}

fn setns(mount_ns: &OwnedFd) -> io::Result<()> {
	// SAFETY: a valid fd.
	check(unsafe { libc::setns(mount_ns.as_raw_fd(), libc::CLONE_NEWNS) })
}

fn check(result: libc::c_int) -> io::Result<()> {
	if result < 0 {
		Err(io::Error::last_os_error())
	} else {
		Ok(())
	}
}

fn cstring(text: &str) -> Result<CString, String> {
	CString::new(text).map_err(|_| format!("{text:?} contains a NUL byte"))
}

fn open(path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
	let path = CString::new(path).map_err(io::Error::other)?;
	// SAFETY: valid path.
	let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC) };
	check(fd)?;
	// SAFETY: a new fd.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat(dir: &OwnedFd, path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
	let path = CString::new(path).map_err(io::Error::other)?;
	// SAFETY: valid fd and path.
	let fd = unsafe { libc::openat(dir.as_raw_fd(), path.as_ptr(), flags | libc::O_CLOEXEC) };
	check(fd)?;
	// SAFETY: a new fd.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The parent pid in the text of `/proc/<pid>/stat`. The command name (field 2) is in parentheses
/// and can hold spaces and `)`, so the fields are counted from its last `)`: state, then ppid.
fn parent_of(stat: &str) -> Option<i32> {
	let rest = &stat[stat.rfind(')')? + 1..];
	rest.split_whitespace().nth(1)?.parse().ok()
}

/// Read a file relative to an fd. Not UTF-8 is fine: the kernel can cut a process's name in the
/// middle of a character.
fn read_at(dir: &OwnedFd, path: &str) -> io::Result<String> {
	let mut file = std::fs::File::from(openat(dir, path, libc::O_RDONLY)?);
	let mut bytes = Vec::new();
	io::Read::read_to_end(&mut file, &mut bytes)?;
	Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// List a directory relative to an fd. Paths such as `/proc/self/fd/N` do not work here: after
/// `setns`, `/proc` is the sandbox's, which does not know this process.
fn read_dir_at(dir: &OwnedFd, path: &str) -> io::Result<Vec<String>> {
	let fd = openat(dir, path, libc::O_RDONLY | libc::O_DIRECTORY)?;
	// SAFETY: fdopendir takes over the fd; closedir closes it.
	let stream = unsafe { libc::fdopendir(std::os::fd::IntoRawFd::into_raw_fd(fd)) };
	if stream.is_null() {
		return Err(io::Error::last_os_error());
	}
	let mut names = Vec::new();
	loop {
		// SAFETY: a valid stream.
		let entry = unsafe { libc::readdir(stream) };
		if entry.is_null() {
			break;
		}
		// SAFETY: readdir returns a valid entry with a NUL-terminated name.
		let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
		if let Ok(name) = name.to_str()
			&& name != "."
			&& name != ".."
		{
			names.push(name.to_string());
		}
	}
	// SAFETY: a valid stream, closed once.
	unsafe { libc::closedir(stream) };
	Ok(names)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn node(path: &str) -> Node {
		Node::parse(path).unwrap()
	}

	#[test]
	fn a_name_appears_after_the_mounts_and_can_be_reused() {
		let event = node("/dev/input/event16");
		assert_eq!(event.hidden_name(), ".moonshine-event16");
		assert!(!is_allowed_node("/dev/input/.moonshine-event16"));
		assert_eq!(node("/dev/hidraw3").hidden_name(), ".moonshine-hidraw3");
		assert!(!is_allowed_node("/dev/.moonshine-hidraw3"));

		let tmp = tempfile::tempdir().unwrap();
		let folder = Folder::open(tmp.path()).unwrap();
		let (path, mounted) = (tmp.path().join("event16"), tmp.path().join(".moonshine-event16"));
		assert!(mount_then_publish(&folder, &event, |_| Err("mount failed".into())).is_err());
		assert!(!path.is_symlink());
		for data in ["a", "b"] {
			mount_then_publish(&folder, &event, |hidden| {
				assert_eq!(hidden, ".moonshine-event16");
				std::fs::write(&mounted, data).unwrap();
				assert!(!path.is_symlink());
				Ok(())
			})
			.unwrap();
			assert_eq!(std::fs::read_link(&path).unwrap(), Path::new(".moonshine-event16"));
			assert_eq!(std::fs::read_to_string(&path).unwrap(), data);
			std::fs::remove_file(&path).unwrap();
			std::fs::remove_file(&mounted).unwrap();
		}
	}

	/// `/dev/null` and `/dev/zero` have the same numbers everywhere.
	const NULL: Device = Device {
		block: false,
		major: 1,
		minor: 3,
	};

	#[test]
	fn only_the_device_that_was_asked_for_is_opened() {
		assert_eq!(Device::at("/dev/null"), Some(NULL));
		let dev = Folder::open(Path::new("/dev")).unwrap();
		open_node(&dev, &node("/dev/null"), NULL).unwrap();
		let zero = open_node(&dev, &node("/dev/zero"), NULL).unwrap_err();
		assert!(zero.contains("c1:5, not c1:3"), "{zero}");
		// The number of a block device is another one.
		let block = Device { block: true, ..NULL };
		assert!(open_node(&dev, &node("/dev/null"), block).is_err());

		let tmp = tempfile::tempdir().unwrap();
		std::fs::create_dir(tmp.path().join("input")).unwrap();
		std::fs::write(tmp.path().join("input/event1"), "").unwrap();
		let folder = Folder::open(tmp.path()).unwrap();
		let file = open_node(&folder, &node("/dev/input/event1"), NULL).unwrap_err();
		assert!(file.contains("is no device"), "{file}");
		assert!(open_node(&folder, &node("/dev/input/event2"), NULL).is_err());
	}

	#[test]
	fn a_node_is_not_found_through_a_link_or_outside_of_its_folder() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path();
		std::fs::create_dir(root.join("inside")).unwrap();
		for (target, link) in [
			("/dev/null", "null"),
			("/dev", "input"),
			("/dev/null", "inside/null"),
			("/dev/null", "device"),
			("../device", "inside/up"),
		] {
			std::os::unix::fs::symlink(target, root.join(link)).unwrap();
		}
		let folder = Folder::open(root).unwrap();
		for path in ["/dev/null", "/dev/input/null"] {
			assert!(open_node(&folder, &node(path), NULL).is_err(), "{path}");
		}
		// The folder stays the opened one, whatever has its name.
		std::fs::rename(root.join("inside"), root.join("away")).unwrap();
		std::os::unix::fs::symlink("/dev", root.join("inside")).unwrap();
		assert!(open_beneath(&folder, Path::new("inside/null")).is_err());

		let is_device = |file: OwnedFd| Device::of(&rustix::fs::fstat(file).unwrap()).is_some();
		let shm = Folder::open(Path::new("/dev/shm")).unwrap();
		for open in [open_beneath, open_by_steps] {
			let dev = Folder::open(Path::new("/dev")).unwrap();
			assert!(open(&dev, Path::new("null")).is_ok_and(is_device));
			for path in ["null", "input/null", "away/null", "away/up"] {
				assert!(!open(&folder, Path::new(path)).is_ok_and(is_device), "{path}");
			}
			for path in ["../null", "/dev/null", "..", "../../dev/null"] {
				assert!(open(&shm, Path::new(path)).is_err(), "{path}");
			}
		}
	}

	#[test]
	fn a_node_is_not_mounted_on_what_a_link_leads_to() {
		let tmp = tempfile::tempdir().unwrap();
		let folder = Folder::open(tmp.path()).unwrap();
		let path = tmp.path().join("event1");
		for _ in ["made", "found"] {
			placeholder(&folder, OsStr::new("event1")).unwrap();
			assert!(path.symlink_metadata().unwrap().is_file());
		}
		std::os::unix::fs::symlink("event1", tmp.path().join("event2")).unwrap();
		std::os::unix::fs::symlink("missing", tmp.path().join("event3")).unwrap();
		for name in ["event2", "event3"] {
			assert!(placeholder(&folder, OsStr::new(name)).is_err(), "{name}");
		}
		assert!(!tmp.path().join("missing").exists());
	}

	#[test]
	fn parent_of_stat() {
		assert_eq!(parent_of("353 (steam) S 313 353 1 0 -1"), Some(313));
		// A command name with spaces and parentheses.
		assert_eq!(parent_of("42 (a b) (c)) R 7 42 1 0"), Some(7));
		assert_eq!(parent_of("garbage"), None);
	}

	#[test]
	fn requests_are_parsed() {
		assert_eq!(
			parse_request(&add_request("/dev/input/event16", NULL)),
			Ok(Request::Add(node("/dev/input/event16"), NULL))
		);
		assert_eq!(
			parse_request(&remove_request("/dev/hidraw3")),
			Ok(Request::Remove(node("/dev/hidraw3")))
		);
		assert_eq!(
			parse_request("add /dev/ttyACM0 c166:0"),
			Ok(Request::Add(
				node("/dev/ttyACM0"),
				Device {
					block: false,
					major: 166,
					minor: 0
				}
			))
		);
		for device in [
			"",
			" ",
			" c13",
			" 13:80",
			" x13:80",
			" c13:",
			" c13:80 c13:80",
			" c-1:3",
		] {
			assert!(parse_request(&format!("add /dev/input/event16{device}")).is_err());
		}
		assert!(parse_request("remove /dev/hidraw3 c1:3").is_err());
		assert!(parse_request("add /dev/input/../sda c1:3").is_err());
		assert!(parse_request("add /dev/../etc/passwd c1:3").is_err());
		assert!(parse_request("add /dev/bus/usb/001/002 c1:3").is_err());
		assert!(parse_request("add /dev/uinput c1:3").is_err());
		assert!(parse_request("add /dev/cuse c1:3").is_err());
		assert!(parse_request("add /dev/moonshine-uinput-moonshine c1:3").is_err());
		assert!(parse_request("mount /dev/input/event1 c1:3").is_err());
		assert!(parse_request("add").is_err());
	}
}
