//! The compositor's OpenGL context, which is told when the GPU was reset.
//!
//! A reset loses every context. For a context that did not ask to be told, Mesa's driver for AMD ends the
//! process: the whole service with the web interface, not only the session. Any program that uses the GPU can
//! cause a reset. So the context asks ([`crate::egl`]), and the compositor looks after each frame that it
//! composed ([`lost`]) and ends the session.

use smithay::backend::egl::context::ContextPriority;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::gles::{GlesRenderer, ffi};

/// A context on `display`, with a high priority if the driver allows it.
pub(super) fn create(display: &EGLDisplay) -> Result<EGLContext, String> {
	create_told_by(crate::egl::context_with_reset_notification, display)
}

fn create_told_by(told: Create, display: &EGLDisplay) -> Result<EGLContext, String> {
	match with_priority(display, told) {
		Ok(context) => return Ok(context),
		Err(error) => {
			tracing::warn!("The compositor cannot be told about a GPU reset, which may then end Pyroshine: {error}")
		},
	}
	with_priority(display, crate::egl::context).map_err(|e| format!("Failed to create EGL context: {e}"))
}

type Create = fn(&EGLDisplay, Option<ContextPriority>) -> Result<EGLContext, String>;

fn with_priority(display: &EGLDisplay, create: Create) -> Result<EGLContext, String> {
	create(display, Some(ContextPriority::High)).or_else(|error| {
		tracing::debug!("High-priority EGL context unavailable ({error}); falling back to default priority");
		create(display, None)
	})
}

/// Why the context is lost, if it is.
pub(super) fn lost(renderer: &mut GlesRenderer) -> Option<&'static str> {
	let status = renderer.with_context(|gl| {
		// SAFETY: the context is current. The function has no arguments.
		gl.GetGraphicsResetStatus
			.is_loaded()
			.then(|| unsafe { gl.GetGraphicsResetStatus() })
	});
	match status {
		Ok(None | Some(ffi::NO_ERROR)) => None,
		Ok(Some(ffi::GUILTY_CONTEXT_RESET)) => Some("the compositor's own work was the cause"),
		Ok(Some(ffi::INNOCENT_CONTEXT_RESET)) => Some("other work was the cause"),
		Ok(Some(_)) => Some("the cause is unknown"),
		Err(_) => Some("its OpenGL context cannot be used any more"),
	}
}

#[cfg(test)]
mod tests {
	use super::super::graphics::Graphics;
	use super::*;
	use crate::egl::tests::{NOT_TOLD, TOLD, strategy};
	use smithay::backend::renderer::gles::Capability;

	#[test]
	#[ignore = "needs a GPU render node"]
	fn the_context_is_told_about_a_reset_and_goes_with_its_renderer() {
		for _ in 0..3 {
			let mut both = [(); 2].map(|()| Graphics::open(&None, false).unwrap());
			for graphics in &mut both {
				assert_eq!(strategy(graphics.renderer.egl_context()), TOLD);
				let answers = |gl: &ffi::Gles2| gl.GetGraphicsResetStatus.is_loaded();
				assert!(graphics.renderer.with_context(answers).unwrap());
				assert_eq!(lost(&mut graphics.renderer), None);
				// Smithay would wait or make a fence for each texture that it draws.
				assert!(!graphics.renderer.egl_context().is_shared());
				assert!(!graphics.renderer.capabilities().contains(&Capability::Fencing));
			}
			let [first, mut second] = both;
			drop(first);
			assert_eq!(lost(&mut second.renderer), None, "the other one goes on");
		}
	}

	#[test]
	#[ignore = "needs a GPU render node"]
	fn a_driver_without_the_notification_gets_an_ordinary_context() {
		let graphics = Graphics::open(&None, false).unwrap();
		let display = graphics.renderer.egl_context().display();
		let context = create_told_by(|_, _| Err("no notification".into()), display).unwrap();
		assert_eq!(strategy(&context), NOT_TOLD);
		assert!(!context.is_shared());
	}
}
