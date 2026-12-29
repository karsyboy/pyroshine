//! Creates every OpenGL context that goes through Smithay, with the notification about GPU resets where it is asked for.
//!
//! Smithay cannot ask for the notification, and it takes a context that it did not create for a shared one, which costs
//! a fence for each texture that is drawn. So it creates the context itself, and [`create_context`] adds the
//! notification to the call on its way to the driver.
//!
//! For that, Smithay's pointer to `eglCreateContext` leads here. The pointer is in a table of Smithay's own, for the whole
//! process and without a lock; drivers and encoders do not know it. Three rules keep that sound:
//!
//! - Smithay writes it once, in [`make_sure_egl_is_loaded`]. [`install`] writes it once after that, and never again.
//! - Smithay reads it only to create a context. All of ours are created by the two functions here, which call
//!   [`install`] first, so each read comes after both writes, on whatever thread. `clippy.toml` refuses the others.
//! - The function stays for the life of the process, and hands every call on as it is, unless this very thread is
//!   inside [`context_with_reset_notification`].

use std::cell::Cell;
use std::sync::OnceLock;

use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::ffi::{egl, make_sure_egl_is_loaded};
use smithay::backend::egl::{EGLContext, EGLDisplay, get_proc_address};

type CreateContext = extern "system" fn(
	egl::types::EGLDisplay,
	egl::types::EGLConfig,
	egl::types::EGLContext,
	*const egl::types::EGLint,
) -> egl::types::EGLContext;

/// The driver's own function, or why it is not there. Set together with Smithay's pointer.
static DRIVER: OnceLock<Result<CreateContext, String>> = OnceLock::new();

thread_local! {
	/// The attribute with which the context that this thread is creating asks to be told.
	static ASK: Cell<Option<egl::types::EGLenum>> = const { Cell::new(None) };
}

fn install() -> Result<(), String> {
	let driver = DRIVER.get_or_init(|| {
		// Afterwards Smithay does not write the pointer any more, also if this fails.
		make_sure_egl_is_loaded().map_err(|e| e.to_string())?;
		// SAFETY: EGL is loaded. The same lookup as Smithay's.
		let driver = unsafe { get_proc_address("eglCreateContext") };
		if driver.is_null() {
			return Err("EGL has no eglCreateContext".to_string());
		}
		// SAFETY: EGL defines this type for the function.
		let driver = unsafe { std::mem::transmute::<*const std::ffi::c_void, CreateContext>(driver) };
		egl::CreateContext::load_with(|_| create_context as CreateContext as *const _);
		Ok(driver)
	});
	driver.as_ref().map(|_| ()).map_err(Clone::clone)
}

extern "system" fn create_context(
	display: egl::types::EGLDisplay,
	config: egl::types::EGLConfig,
	share: egl::types::EGLContext,
	attributes: *const egl::types::EGLint,
) -> egl::types::EGLContext {
	let Some(Ok(driver)) = DRIVER.get() else {
		// Only this module calls Smithay, and only after `install`.
		return egl::NO_CONTEXT;
	};
	match ASK.get() {
		None => driver(display, config, share, attributes),
		Some(ask) => {
			// SAFETY: EGL demands a list that ends with `NONE`, or none at all.
			let attributes = unsafe { with_notification(attributes, ask) };
			driver(display, config, share, attributes.as_ptr())
		},
	}
}

/// A copy of `attributes`, with the notification.
///
/// # Safety
///
/// `attributes` is null, or a list of pairs that ends with `NONE`.
unsafe fn with_notification(
	mut attributes: *const egl::types::EGLint,
	ask: egl::types::EGLenum,
) -> Vec<egl::types::EGLint> {
	let mut all = Vec::with_capacity(16);
	// SAFETY: the caller promises that the list goes on until `NONE`.
	unsafe {
		while !attributes.is_null() && *attributes != egl::NONE as i32 {
			all.extend([*attributes, *attributes.add(1)]);
			attributes = attributes.add(2);
		}
	}
	all.extend([ask, egl::LOSE_CONTEXT_ON_RESET, egl::NONE].map(|value| value as i32));
	all
}

/// An ordinary context. Without `priority` it has the driver's default.
#[expect(clippy::disallowed_methods, reason = "the place that may")]
pub(crate) fn context(display: &EGLDisplay, priority: Option<ContextPriority>) -> Result<EGLContext, String> {
	// Without its function in place Smithay calls the driver's, which is what this wants.
	let _ = install();
	match priority {
		Some(priority) => EGLContext::new_with_priority(display, priority),
		None => EGLContext::new(display),
	}
	.map_err(|e| e.to_string())
}

/// A context that is lost, instead of ending the process, when the GPU was reset, and can be asked whether it is.
pub(crate) fn context_with_reset_notification(
	display: &EGLDisplay,
	priority: Option<ContextPriority>,
) -> Result<EGLContext, String> {
	/// Ends the question also if Smithay panics.
	struct Asking;
	impl Drop for Asking {
		fn drop(&mut self) {
			ASK.set(None);
		}
	}

	let ask = if display.get_egl_version() >= (1, 5) {
		egl::CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY
	} else if display
		.extensions()
		.iter()
		.any(|has| has == "EGL_EXT_create_context_robustness")
	{
		egl::CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY_EXT
	} else {
		return Err("EGL has no reset notification".into());
	};
	install()?;
	let _asking = Asking;
	ASK.set(Some(ask));
	context(display, priority)
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;
	use smithay::backend::allocator::gbm::GbmDevice;
	use std::sync::Barrier;

	#[test]
	fn the_notification_joins_what_smithay_asks_for() {
		let ask = egl::CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY;
		let added = [ask, egl::LOSE_CONTEXT_ON_RESET, egl::NONE].map(|value| value as i32);
		let end = egl::NONE as i32;
		// SAFETY: null, and lists that end with `NONE`.
		unsafe {
			assert_eq!(with_notification(std::ptr::null(), ask), added);
			assert_eq!(with_notification([end].as_ptr(), ask), added);
			// What is behind the end is nobody's.
			let list = [1, 2, 3, 4, end, 5, 6];
			assert_eq!(
				with_notification(list.as_ptr(), ask),
				[&[1, 2, 3, 4][..], &added].concat()
			);
		}
	}

	/// `GL_RESET_NOTIFICATION_STRATEGY`; the values are `GL_LOSE_CONTEXT_ON_RESET` and `GL_NO_RESET_NOTIFICATION`.
	const STRATEGY: u32 = 0x8256;
	pub(crate) const TOLD: i32 = 0x8252;
	pub(crate) const NOT_TOLD: i32 = 0x8261;

	pub(crate) fn strategy(context: &EGLContext) -> i32 {
		let mut strategy = 0;
		// SAFETY: the context is used by this thread only, and one number is written.
		unsafe {
			context.make_current().unwrap();
			let gl = smithay::backend::renderer::gles::ffi::Gles2::load_with(|name| get_proc_address(name));
			gl.GetIntegerv(STRATEGY, &mut strategy);
		}
		context.unbind().unwrap();
		strategy
	}

	/// A session's compositor and a health check can create theirs at the same moment, and one session follows another.
	#[test]
	#[ignore = "needs a GPU render node"]
	fn each_context_is_what_its_thread_asked_for() {
		const THREADS: usize = 8;
		let start = Barrier::new(THREADS);
		std::thread::scope(|scope| {
			for thread in 0..THREADS {
				let start = &start;
				scope.spawn(move || {
					let node = crate::healthcheck::find_render_node(&None).unwrap();
					let node = std::fs::OpenOptions::new().read(true).write(true).open(node).unwrap();
					// SAFETY: the display keeps its GBM device.
					let display = unsafe { EGLDisplay::new(GbmDevice::new(node).unwrap()) }.unwrap();
					for round in 0..20 {
						start.wait();
						let told = (thread + round) % 2 == 0;
						let create = if told { context_with_reset_notification } else { context };
						let context = create(&display, Some(ContextPriority::High)).unwrap();
						assert_eq!(strategy(&context), if told { TOLD } else { NOT_TOLD });
						assert!(!context.is_shared());
					}
				});
			}
		});
	}
}
