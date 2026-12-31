//! The parts of Xlib and XRes this connection uses, loaded at run time.

use libc::{RTLD_LAZY, c_long as libc_c_long, c_ulong as libc_c_ulong, dlopen, dlsym, pid_t};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

// ---------------------------------------------------------------------------
// X11 FFI types
// ---------------------------------------------------------------------------

/// Opaque X11 Display pointer (same as `Display*` from Xlib).
pub(super) type XDisplay = c_void;

/// X11 Atom type.
/// On LP64 (64-bit Linux), Xlib defines `Atom` as `unsigned long` (8 bytes).
/// Using u32 here would silently truncate arguments and corrupt the argument
/// layout in every XGetWindowProperty / XChangeProperty call.
pub(super) type Atom = libc_c_ulong;

/// X11 Window/XID type.
/// On LP64 (64-bit Linux), Xlib defines `Window` as `unsigned long` (8 bytes).
/// Using u32 here would silently truncate arguments and corrupt the argument
/// layout in every XGetWindowProperty / XSetInputFocus call.
pub(super) type Window = libc_c_ulong;

// Predefined X11 atom constants (from X11/Xatom.h).
// These are built-in atoms with fixed numeric IDs — they do not need interning.
pub(super) const XA_CARDINAL: Atom = 6;

pub(super) const XA_WINDOW: Atom = 33;

/// `PropertyChangeMask` from `X11/X.h` — `1L << 22`.
pub(super) const PROPERTY_CHANGE_MASK: libc_c_long = 1 << 22;

/// `PropertyNotify` event type from `X11/X.h`.
pub(super) const PROPERTY_NOTIFY: c_int = 28;

/// `FocusChangeMask` from `X11/X.h` — `1L << 21`.
pub(super) const FOCUS_CHANGE_MASK: libc_c_long = 1 << 21;

/// `FocusOut` event type from `X11/X.h`.
pub(super) const FOCUS_OUT: c_int = 10;

/// `PointerRoot` focus value from `X11/X.h`.
pub(super) const POINTER_ROOT: Window = 1;

/// `XEvent` is a union over every event struct; Xlib guarantees it is at most
/// 24 native `long`s. Only the `XPropertyEvent` member is ever read, but the
/// buffer handed to `XNextEvent` must be the full union size or the server
/// will write past it.
pub(super) const X_EVENT_LONGS: usize = 24;

/// `XFocusChangeEvent` from `X11/Xlib.h`; only `window` is read.
#[repr(C)]
pub(super) struct XFocusChangeEvent {
	type_: c_int,
	serial: libc_c_ulong,
	send_event: c_int,
	display: *mut XDisplay,
	pub(super) window: Window,
	mode: c_int,
	detail: c_int,
}

/// `XPropertyEvent` from `X11/Xlib.h`.
///
/// Only `window` and `atom` are read; the remaining fields exist so `repr(C)`
/// reproduces the C layout and those two land at the right offsets.
#[repr(C)]
pub(super) struct XPropertyEvent {
	type_: c_int,
	serial: libc_c_ulong,
	send_event: c_int,
	display: *mut XDisplay,
	pub(super) window: Window,
	pub(super) atom: Atom,
	time: libc_c_ulong,
	state: c_int,
}

// ---------------------------------------------------------------------------
// X11 function pointer types
// ---------------------------------------------------------------------------

pub(super) type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut XDisplay;

pub(super) type FnXCloseDisplay = unsafe extern "C" fn(*mut XDisplay) -> c_int;

pub(super) type FnXInternAtom = unsafe extern "C" fn(*mut XDisplay, *const c_char, c_int) -> Atom;

pub(super) type FnXErrorHandler = unsafe extern "C" fn(*mut XDisplay, *mut c_void) -> c_int;

pub(super) type FnXSetErrorHandler = unsafe extern "C" fn(Option<FnXErrorHandler>) -> Option<FnXErrorHandler>;

/// `XIOErrorHandler`: told that a connection is lost. Xlib's own calls `exit(1)`.
pub(super) type FnXIOErrorHandler = unsafe extern "C" fn(*mut XDisplay) -> c_int;

pub(super) type FnXSetIOErrorHandler = unsafe extern "C" fn(Option<FnXIOErrorHandler>) -> Option<FnXIOErrorHandler>;

/// `XIOErrorExitHandler`: called after that. Xlib's own calls `exit(1)`, too.
pub(super) type FnXIOErrorExitHandler = unsafe extern "C" fn(*mut XDisplay, *mut c_void);

pub(super) type FnXSetIOErrorExitHandler = unsafe extern "C" fn(*mut XDisplay, FnXIOErrorExitHandler, *mut c_void);

pub(super) type FnXGetWindowProperty = unsafe extern "C" fn(
	*mut XDisplay,
	Window,
	Atom,
	libc_c_long,
	libc_c_ulong,
	c_int,
	Atom,
	*mut Atom,
	*mut c_int,
	*mut libc_c_ulong,
	*mut libc_c_ulong,
	*mut *mut u8,
) -> c_int;

pub(super) type FnXFree = unsafe extern "C" fn(*mut c_void) -> c_int;

pub(super) type FnXSetInputFocus = unsafe extern "C" fn(*mut XDisplay, Window, c_int, libc_c_ulong) -> c_int;

pub(super) type FnXFlush = unsafe extern "C" fn(*mut XDisplay) -> c_int;

pub(super) type FnXDefaultRootWindow = unsafe extern "C" fn(*mut XDisplay) -> Window;

pub(super) type FnXChangeProperty = unsafe extern "C" fn(
	*mut XDisplay,
	Window,
	Atom,  // property
	Atom,  // type
	c_int, // format
	c_int, // mode (PropModeReplace = 1, PropModeAppend = 2)
	*const c_void,
	c_int,
) -> c_int;

pub(super) type FnXDeleteProperty = unsafe extern "C" fn(*mut XDisplay, Window, Atom) -> c_int;

pub(super) type FnXQueryTree = unsafe extern "C" fn(
	*mut XDisplay,
	Window,           // w
	*mut Window,      // root_return
	*mut Window,      // parent_return
	*mut *mut Window, // children_return
	*mut u32,         // nchildren_return
) -> c_int;

pub(super) type FnXSelectInput = unsafe extern "C" fn(*mut XDisplay, Window, libc_c_long) -> c_int;

pub(super) type FnXPending = unsafe extern "C" fn(*mut XDisplay) -> c_int;

pub(super) type FnXNextEvent = unsafe extern "C" fn(*mut XDisplay, *mut c_void) -> c_int;

pub(super) type FnXConnectionNumber = unsafe extern "C" fn(*mut XDisplay) -> c_int;

pub(super) type FnXGetInputFocus = unsafe extern "C" fn(*mut XDisplay, *mut Window, *mut c_int) -> c_int;

// ---------------------------------------------------------------------------
// XRes FFI types (libXRes.so.1)
// ---------------------------------------------------------------------------

/// XResClientIdSpec — query spec for XResQueryClientIds.
/// Matches C struct: { XID client; unsigned int mask; } (16 bytes with padding).
#[repr(C)]
pub(super) struct XResClientIdSpec {
	pub(super) client: libc_c_ulong,
	pub(super) mask: u32,
	pub(super) _padding: u32,
}

/// XResClientIdValue — result from XResQueryClientIds.
/// Matches C struct: { XResClientIdSpec spec; long length; void *value; } (32 bytes).
#[repr(C)]
pub(super) struct XResClientIdValue {
	spec: XResClientIdSpec,
	length: libc_c_long,
	value: *mut c_void,
}

/// XRes client ID mask constants.
pub(super) const XRES_CLIENT_ID_PID_MASK: u32 = 0x2; // 1 << XRES_CLIENT_ID_PID

/// XLib Success status.
pub(super) const XLIB_SUCCESS: c_int = 0;

pub(super) type FnXResQueryClientIds = unsafe extern "C" fn(
	*mut XDisplay,
	libc_c_long,                 // num_specs
	*const XResClientIdSpec,     // client_specs
	*mut libc_c_long,            // num_ids (out)
	*mut *mut XResClientIdValue, // client_ids (out)
) -> c_int;

pub(super) type FnXResGetClientPid = unsafe extern "C" fn(*const XResClientIdValue) -> pid_t;

pub(super) type FnXResClientIdsDestroy = unsafe extern "C" fn(
	libc_c_long,            // num_ids
	*mut XResClientIdValue, // client_ids
);

// ---------------------------------------------------------------------------
// Lazy-loaded function pointers
// ---------------------------------------------------------------------------

/// Functions of `libX11.so.6`, which is never closed: the compositor may be
/// started again in the same process.
pub(super) struct LoadedXlib {
	pub(super) xopendisplay: Option<FnXOpenDisplay>,
	pub(super) xclosedisplay: Option<FnXCloseDisplay>,
	pub(super) xinternatom: Option<FnXInternAtom>,
	pub(super) xgetwindowproperty: Option<FnXGetWindowProperty>,
	pub(super) xseterrorhandler: Option<FnXSetErrorHandler>,
	pub(super) xsetioerrorhandler: Option<FnXSetIOErrorHandler>,
	/// libX11 1.7 (2020) and later.
	pub(super) xsetioerrorexithandler: Option<FnXSetIOErrorExitHandler>,
	pub(super) xfree: Option<FnXFree>,
	pub(super) xsetinputfocus: Option<FnXSetInputFocus>,
	pub(super) xflush: Option<FnXFlush>,
	pub(super) xdefaultrootwindow: Option<FnXDefaultRootWindow>,
	pub(super) xchangeproperty: Option<FnXChangeProperty>,
	pub(super) xdeleteproperty: Option<FnXDeleteProperty>,
	pub(super) xquerytree: Option<FnXQueryTree>,
	pub(super) xselectinput: Option<FnXSelectInput>,
	pub(super) xpending: Option<FnXPending>,
	pub(super) xnextevent: Option<FnXNextEvent>,
	pub(super) xconnectionnumber: Option<FnXConnectionNumber>,
	pub(super) xgetinputfocus: Option<FnXGetInputFocus>,
}

pub(super) static LOADED_XLIB: OnceLock<LoadedXlib> = OnceLock::new();

/// Functions of `libXRes.so.1`, likewise never closed.
pub(super) struct LoadedXRes {
	pub(super) xresqueryclientids: Option<FnXResQueryClientIds>,
	pub(super) xresgetclientpid: Option<FnXResGetClientPid>,
	pub(super) xresclientidsdestroy: Option<FnXResClientIdsDestroy>,
}

static LOADED_XRES: OnceLock<LoadedXRes> = OnceLock::new();

/// Convert a `dlsym` result (`*mut c_void`) to an `Option<FnType>`.
///
/// # Safety
/// `dlsym` returns `*mut c_void` for all symbol types including functions.
/// On all mainstream platforms (x86_64, aarch64), data pointers and function
/// pointers have identical size (64 bits) and alignment, making this transmute
/// safe. This is the standard pattern used by `libloading` internally.
macro_rules! sym {
	($ptr:expr, $ty:ty) => {{
		#[allow(unused_unsafe)]
		unsafe {
			if ($ptr).is_null() {
				None
			} else {
				Some(std::mem::transmute::<*mut c_void, $ty>($ptr))
			}
		}
	}};
}

/// `dlopen`, with a warning that says what does not work `without` the library.
///
/// The warning has this module's target and not `focus`, which the packaged service's log filter leaves out.
fn open_library(name: &CStr, without: &str) -> *mut c_void {
	// SAFETY: `name` ends with a zero. `dlerror` returns null or a string that is valid until this thread's next call.
	unsafe {
		libc::dlerror();
		let library = dlopen(name.as_ptr(), RTLD_LAZY);
		if library.is_null() {
			let error = libc::dlerror();
			let error = if error.is_null() {
				"unknown error".into()
			} else {
				CStr::from_ptr(error).to_string_lossy()
			};
			tracing::warn!("Cannot load {}: {error}. Without it, {without}", name.to_string_lossy());
		}
		library
	}
}

pub(super) fn load_xres() {
	LOADED_XRES.get_or_init(|| unsafe {
		let lib_ptr = open_library(
			c"libXRes.so.1",
			"Steam's window switcher may miss windows, or show them under another game",
		);
		if lib_ptr.is_null() {
			return LoadedXRes {
				xresqueryclientids: None,
				xresgetclientpid: None,
				xresclientidsdestroy: None,
			};
		}

		libc::dlerror();
		let query_ptr = dlsym(lib_ptr, c"XResQueryClientIds".as_ptr());
		libc::dlerror();
		let pid_ptr = dlsym(lib_ptr, c"XResGetClientPid".as_ptr());
		libc::dlerror();
		let destroy_ptr = dlsym(lib_ptr, c"XResClientIdsDestroy".as_ptr());

		LoadedXRes {
			xresqueryclientids: sym!(query_ptr, FnXResQueryClientIds),
			xresgetclientpid: sym!(pid_ptr, FnXResGetClientPid),
			xresclientidsdestroy: sym!(destroy_ptr, FnXResClientIdsDestroy),
		}
	});
}

pub(super) fn with_xres<F, R>(f: F) -> Option<R>
where
	F: FnOnce(&LoadedXRes) -> Option<R>,
{
	LOADED_XRES.get().and_then(f)
}

pub(super) fn with_xlib<F, R>(f: F) -> Option<R>
where
	F: FnOnce(&LoadedXlib) -> Option<R>,
{
	LOADED_XLIB.get().and_then(f)
}

/// Process-wide handler for lost connections, installed when the connection opens. The default ends the
/// process. Xlib goes on to the exit handler of the connection.
pub(super) extern "C" fn returning_io_error(_dpy: *mut XDisplay) -> c_int {
	0
}

/// The connection is gone: the X server ended, or a program closed it with `XKillClient`.
///
/// Notes that in `lost` (an `AtomicBool`) and returns, and the call that found it out then fails. Xlib calls
/// this on the thread that made that call, with locks held, so it must not do more.
pub(super) extern "C" fn note_lost_connection(_dpy: *mut XDisplay, lost: *mut c_void) {
	// SAFETY: `X11Focus` owns the flag for as long as Xlib may use the connection.
	unsafe { &*(lost as *const AtomicBool) }.store(true, Ordering::Release);
}

/// Silent X11 error handler — suppresses all X11 errors silently.
/// Returns 0 to prevent the default error handler from printing.
pub(super) extern "C" fn silent_x11_error(_dpy: *mut XDisplay, _err: *mut c_void) -> c_int {
	0
}

/// `XErrorEvent` from `X11/Xlib.h`.
#[repr(C)]
pub(super) struct XErrorEvent {
	type_: c_int,
	display: *mut XDisplay,
	resourceid: libc_c_ulong,
	serial: libc_c_ulong,
	error_code: u8,
	request_code: u8,
	minor_code: u8,
}

/// Process-wide Xlib error handler, installed when the connection opens.
///
/// X errors are reported asynchronously, often after the call that caused
/// them returned and its scoped [`silent_x11_error`] was removed. Xlib's default
/// handler then exits the process. Every request on this auxiliary connection
/// targets client windows that may disappear at any moment (a focus target or
/// property owner destroyed in flight), so an error is expected, never fatal:
/// it is logged and dropped. Smithay's XWM uses x11rb, not Xlib, and is not
/// affected.
pub(super) extern "C" fn nonfatal_x11_error(_dpy: *mut XDisplay, err: *mut c_void) -> c_int {
	if !err.is_null() {
		// SAFETY: Xlib passes a valid `XErrorEvent` for the duration of the call.
		let err = unsafe { &*(err as *const XErrorEvent) };
		tracing::debug!(
			target: "focus",
			error_code = err.error_code,
			request_code = err.request_code,
			resource = err.resourceid,
			"Ignoring asynchronous X11 error on the focus connection"
		);
	}
	0
}

pub(super) fn load_xlib() {
	LOADED_XLIB.get_or_init(|| unsafe {
		let lib_ptr = open_library(c"libX11.so.6", "the focus of X11 windows cannot be controlled");
		if lib_ptr.is_null() {
			return LoadedXlib {
				xopendisplay: None,
				xclosedisplay: None,
				xinternatom: None,
				xgetwindowproperty: None,
				xseterrorhandler: None,
				xsetioerrorhandler: None,
				xsetioerrorexithandler: None,
				xfree: None,
				xsetinputfocus: None,
				xflush: None,
				xdefaultrootwindow: None,
				xchangeproperty: None,
				xdeleteproperty: None,
				xquerytree: None,
				xselectinput: None,
				xpending: None,
				xnextevent: None,
				xconnectionnumber: None,
				xgetinputfocus: None,
			};
		}

		libc::dlerror();
		let xopendisplay_ptr = dlsym(lib_ptr, c"XOpenDisplay".as_ptr());
		libc::dlerror();
		let xclosedisplay_ptr = dlsym(lib_ptr, c"XCloseDisplay".as_ptr());
		libc::dlerror();
		let xinternatom_ptr = dlsym(lib_ptr, c"XInternAtom".as_ptr());
		libc::dlerror();
		let xgetwindowproperty_ptr = dlsym(lib_ptr, c"XGetWindowProperty".as_ptr());
		libc::dlerror();
		let xseterrorhandler_ptr = dlsym(lib_ptr, c"XSetErrorHandler".as_ptr());
		libc::dlerror();
		let xsetioerrorhandler_ptr = dlsym(lib_ptr, c"XSetIOErrorHandler".as_ptr());
		libc::dlerror();
		let xsetioerrorexithandler_ptr = dlsym(lib_ptr, c"XSetIOErrorExitHandler".as_ptr());
		libc::dlerror();
		let xfree_ptr = dlsym(lib_ptr, c"XFree".as_ptr());
		libc::dlerror();
		let xsetinputfocus_ptr = dlsym(lib_ptr, c"XSetInputFocus".as_ptr());
		libc::dlerror();
		let xflush_ptr = dlsym(lib_ptr, c"XFlush".as_ptr());
		libc::dlerror();
		let xdefaultrootwindow_ptr = dlsym(lib_ptr, c"XDefaultRootWindow".as_ptr());
		libc::dlerror();
		let xchangeproperty_ptr = dlsym(lib_ptr, c"XChangeProperty".as_ptr());
		libc::dlerror();
		let xdeleteproperty_ptr = dlsym(lib_ptr, c"XDeleteProperty".as_ptr());
		libc::dlerror();
		let xquerytree_ptr = dlsym(lib_ptr, c"XQueryTree".as_ptr());
		let xselectinput_ptr = dlsym(lib_ptr, c"XSelectInput".as_ptr());
		libc::dlerror();
		let xpending_ptr = dlsym(lib_ptr, c"XPending".as_ptr());
		libc::dlerror();
		let xnextevent_ptr = dlsym(lib_ptr, c"XNextEvent".as_ptr());
		libc::dlerror();
		let xconnectionnumber_ptr = dlsym(lib_ptr, c"XConnectionNumber".as_ptr());
		libc::dlerror();
		let xgetinputfocus_ptr = dlsym(lib_ptr, c"XGetInputFocus".as_ptr());

		LoadedXlib {
			xopendisplay: sym!(xopendisplay_ptr, FnXOpenDisplay),
			xclosedisplay: sym!(xclosedisplay_ptr, FnXCloseDisplay),
			xinternatom: sym!(xinternatom_ptr, FnXInternAtom),
			xgetwindowproperty: sym!(xgetwindowproperty_ptr, FnXGetWindowProperty),
			xseterrorhandler: sym!(xseterrorhandler_ptr, FnXSetErrorHandler),
			xsetioerrorhandler: sym!(xsetioerrorhandler_ptr, FnXSetIOErrorHandler),
			xsetioerrorexithandler: sym!(xsetioerrorexithandler_ptr, FnXSetIOErrorExitHandler),
			xfree: sym!(xfree_ptr, FnXFree),
			xsetinputfocus: sym!(xsetinputfocus_ptr, FnXSetInputFocus),
			xflush: sym!(xflush_ptr, FnXFlush),
			xdefaultrootwindow: sym!(xdefaultrootwindow_ptr, FnXDefaultRootWindow),
			xchangeproperty: sym!(xchangeproperty_ptr, FnXChangeProperty),
			xdeleteproperty: sym!(xdeleteproperty_ptr, FnXDeleteProperty),
			xquerytree: sym!(xquerytree_ptr, FnXQueryTree),
			xselectinput: sym!(xselectinput_ptr, FnXSelectInput),
			xpending: sym!(xpending_ptr, FnXPending),
			xnextevent: sym!(xnextevent_ptr, FnXNextEvent),
			xconnectionnumber: sym!(xconnectionnumber_ptr, FnXConnectionNumber),
			xgetinputfocus: sym!(xgetinputfocus_ptr, FnXGetInputFocus),
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::{Arc, Mutex};

	/// The level, target and text of an event.
	type Logged = (tracing::Level, &'static str, String);

	/// Keeps each event.
	#[derive(Clone, Default)]
	struct Events(Arc<Mutex<Vec<Logged>>>);

	impl tracing::Subscriber for Events {
		fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
			true
		}
		fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
			tracing::span::Id::from_u64(1)
		}
		fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
		fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
		fn event(&self, event: &tracing::Event<'_>) {
			struct Message(String);
			impl tracing::field::Visit for Message {
				fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
					if field.name() == "message" {
						self.0 = format!("{value:?}");
					}
				}
			}
			let mut message = Message(String::new());
			event.record(&mut message);
			let metadata = event.metadata();
			self.0
				.lock()
				.unwrap()
				.push((*metadata.level(), metadata.target(), message.0));
		}
		fn enter(&self, _: &tracing::span::Id) {}
		fn exit(&self, _: &tracing::span::Id) {}
	}

	#[test]
	fn a_missing_library_is_a_warning_that_the_service_log_shows() {
		let events = Events::default();
		let library = tracing::subscriber::with_default(events.clone(), || {
			open_library(c"libpyroshine-does-not-exist.so.1", "nothing here works")
		});
		assert!(library.is_null());
		let events = events.0.lock().unwrap();
		let [(level, target, message)] = events.as_slice() else {
			panic!("one event: {events:?}");
		};
		assert_eq!(*level, tracing::Level::WARN);
		// The packaged service logs `moonshine=info`.
		assert!(target.starts_with("moonshine"), "{target}");
		assert!(message.contains("libpyroshine-does-not-exist.so.1"), "{message}");
		assert!(message.ends_with("Without it, nothing here works"), "{message}");
	}
}
