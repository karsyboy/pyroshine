//! The compositor's OpenGL context, which is told when the GPU was reset.
//!
//! A reset loses every context. For a context that did not ask to be told, Mesa's driver for AMD ends the
//! process: the whole service with the web interface, not only the session. Any program that uses the GPU can
//! cause a reset. Smithay does not ask, so the context is made here and handed to it. The compositor looks after
//! each frame that it composed ([`lost`]) and ends the session.

use smithay::backend::egl::context::{ContextPriority, GlAttributes, PixelFormatRequirements};
use smithay::backend::egl::display::EGLDisplayHandle;
use smithay::backend::egl::ffi::egl;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::gles::{GlesRenderer, ffi};
use std::sync::Arc;

/// A context on `display`, with a high priority if the driver allows it.
pub(super) fn create(display: &EGLDisplay) -> Result<EGLContext, String> {
	match create_told(display) {
		Ok(context) => return Ok(context),
		Err(error) => {
			tracing::warn!("The compositor cannot be told about a GPU reset, which may then end Pyroshine: {error}")
		},
	}
	EGLContext::new_with_priority(display, ContextPriority::High).or_else(|error| {
		tracing::debug!("High-priority EGL context unavailable ({error}); falling back to default priority");
		EGLContext::new(display).map_err(|e| format!("Failed to create EGL context: {e}"))
	})
}

/// A context that Smithay did not make and will not destroy. Smithay keeps it as the user data of its
/// `EGLContext`, whose last part to go it is.
struct Owned {
	context: egl::types::EGLContext,
	/// Terminated once nobody has it.
	display: Arc<EGLDisplayHandle>,
}

impl Drop for Owned {
	fn drop(&mut self) {
		// SAFETY: the context belongs to this display, and only this thread ever used it. It may
		// still be current if Smithay could not use it any more.
		unsafe {
			egl::MakeCurrent(**self.display, egl::NO_SURFACE, egl::NO_SURFACE, egl::NO_CONTEXT);
			egl::DestroyContext(**self.display, self.context);
		}
	}
}

/// The same context as Smithay's own, but for the notification.
fn create_told(display: &EGLDisplay) -> Result<EGLContext, String> {
	let has = |extension: &str| display.extensions().iter().any(|has| has == extension);
	let strategy = if display.get_egl_version() >= (1, 5) {
		egl::CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY
	} else if has("EGL_EXT_create_context_robustness") {
		egl::CONTEXT_OPENGL_RESET_NOTIFICATION_STRATEGY_EXT
	} else {
		return Err("EGL has no reset notification".into());
	};
	if !has("EGL_KHR_no_config_context") {
		return Err("EGL needs a configuration for a context".into());
	}
	// Smithay wants one of the display's, for surfaces that the compositor never makes. The context has none.
	let attributes = GlAttributes {
		version: (2, 0),
		profile: None,
		debug: false,
		vsync: false,
	};
	let any = PixelFormatRequirements {
		hardware_accelerated: None,
		color_bits: Some(24),
		float_color_buffer: false,
		alpha_bits: None,
		depth_bits: None,
		stencil_bits: None,
		multisampling: None,
	};
	let (_, config) = display.choose_config(attributes, any).map_err(|e| e.to_string())?;

	let handle = display.get_display_handle();
	let create = |priority: &[u32]| {
		let told = [egl::CONTEXT_CLIENT_VERSION, 2, strategy, egl::LOSE_CONTEXT_ON_RESET];
		let attributes: Vec<_> = told
			.iter()
			.chain(priority)
			.chain(&[egl::NONE])
			.map(|value| *value as i32)
			.collect();
		// SAFETY: the display is initialized, and the list ends with `NONE`.
		let context = unsafe { egl::CreateContext(**handle, egl::NO_CONFIG_KHR, egl::NO_CONTEXT, attributes.as_ptr()) };
		(context != egl::NO_CONTEXT).then_some(context)
	};
	let high = [egl::CONTEXT_PRIORITY_LEVEL_IMG, egl::CONTEXT_PRIORITY_HIGH_IMG];
	let context = has("EGL_IMG_context_priority").then(|| create(&high)).flatten();
	let context = context
		.or_else(|| create(&[]))
		// SAFETY: takes the error of this thread's last call.
		.ok_or_else(|| format!("EGL error {:#x}", unsafe { egl::GetError() }))?;
	let owned = Owned {
		context,
		display: handle.clone(),
	};
	// SAFETY: display, configuration and context belong together, and `owned` keeps them until Smithay's
	// context is gone.
	let context = unsafe { EGLContext::from_raw(**handle, config, context) }.map_err(|e| e.to_string())?;
	context.user_data().insert_if_missing(move || owned);
	Ok(context)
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
	use smithay::backend::renderer::gles::Capability;

	/// `GL_RESET_NOTIFICATION_STRATEGY` and `GL_LOSE_CONTEXT_ON_RESET`.
	const STRATEGY: u32 = 0x8256;
	const LOSE_CONTEXT: i32 = 0x8252;

	#[test]
	#[ignore = "needs a GPU render node"]
	fn the_context_is_told_about_a_reset_and_goes_with_its_renderer() {
		for _ in 0..3 {
			let mut both = [(); 2].map(|()| Graphics::open(&None, false).unwrap());
			for graphics in &mut both {
				let strategy = graphics.renderer.with_context(|gl| {
					let mut strategy = 0;
					// SAFETY: writes one number.
					unsafe { gl.GetIntegerv(STRATEGY, &mut strategy) };
					(strategy, gl.GetGraphicsResetStatus.is_loaded())
				});
				assert_eq!(strategy.unwrap(), (LOSE_CONTEXT, true));
				assert_eq!(super::lost(&mut graphics.renderer), None);
				let fences = graphics.renderer.capabilities().contains(&Capability::Fencing);
				assert!(
					fences || !graphics.renderer.egl_context().is_shared(),
					"Smithay waits for the GPU after each texture"
				);
			}
			let [first, mut second] = both;
			drop(first);
			assert_eq!(super::lost(&mut second.renderer), None, "the other one goes on");
		}
	}
}
