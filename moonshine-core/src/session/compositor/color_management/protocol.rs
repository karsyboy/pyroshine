//! The color-management and color-representation protocols.

use crate::session::compositor::state::MoonshineCompositor;
use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
	wp_color_management_output_v1, wp_color_management_surface_feedback_v1, wp_color_management_surface_v1,
	wp_color_manager_v1, wp_image_description_v1,
};
use smithay::reexports::wayland_protocols::wp::color_representation::v1::server::{
	wp_color_representation_manager_v1, wp_color_representation_surface_v1,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};
use std::sync::Mutex;

use super::ColorManagementState;
use super::description::{CreatorParams, ImageDescription, Primaries, TransferFunction};

/// Identities of the two preferred descriptions that never differ. Others count
/// on from there: an identity must not stand for another description later.
pub(super) const SRGB_IDENTITY: u64 = 1;
pub(super) const PQ_IDENTITY: u64 = 2;

pub(super) fn new_identity() -> u64 {
	static ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(PQ_IDENTITY + 1);
	ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The description is ready and is the one that `identity` stands for.
pub(super) fn send_identity(resource: &wp_image_description_v1::WpImageDescriptionV1, identity: u64) {
	if resource.version() >= 2 {
		resource.ready2((identity >> 32) as u32, identity as u32);
	} else {
		resource.ready(identity as u32);
	}
}

pub(super) fn send_ready(resource: &wp_image_description_v1::WpImageDescriptionV1) {
	send_identity(resource, new_identity());
}

pub(super) fn send_preferred(
	resource: &wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
	identity: u64,
) {
	if resource.version() >= 2 {
		resource.preferred_changed2((identity >> 32) as u32, identity as u32);
	} else {
		resource.preferred_changed(identity as u32);
	}
}

// ---------------------------------------------------------------------------
// User-data types attached to protocol resources
// ---------------------------------------------------------------------------

/// User data for `wp_color_management_surface_v1`.
pub(crate) struct ColorSurfaceData {
	pub surface: WlSurface,
}

/// User data for `wp_image_description_v1`.
pub(crate) struct ImageDescriptionUserData {
	pub desc: ImageDescription,
	pub valid: bool,
	pub information_allowed: bool,
}

/// User data for `wp_image_description_creator_params_v1`.
pub(crate) struct CreatorParamsUserData {
	pub(crate) params: Mutex<CreatorParams>,
}

/// User data for `wp_color_management_output_v1` (minimal).
pub(crate) struct ColorOutputData {
	pub(super) output: smithay::reexports::wayland_server::protocol::wl_output::WlOutput,
}

/// User data for `wp_color_management_surface_feedback_v1`.
///
/// The `_surface` field keeps the `WlSurface` alive for the protocol lifetime.
pub(crate) struct ColorSurfaceFeedbackData {
	pub _surface: WlSurface,
}

/// User data for `wp_image_description_info_v1`.
pub(crate) struct ImageDescriptionInfoData;

/// User data for `wp_image_description_creator_icc_v1`.
pub(crate) struct IccCreatorData;

/// User data for `wp_color_representation_surface_v1`.
pub(crate) struct ColorRepresentationSurfaceData {
	pub _surface: WlSurface,
}

// ---------------------------------------------------------------------------
// wp_color_manager_v1 — Global
// ---------------------------------------------------------------------------

impl GlobalDispatch<wp_color_manager_v1::WpColorManagerV1, ()> for MoonshineCompositor {
	fn bind(
		_state: &mut Self,
		_handle: &DisplayHandle,
		_client: &Client,
		resource: New<wp_color_manager_v1::WpColorManagerV1>,
		_global_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		tracing::debug!("wp_color_manager_v1: client bound global");
		let resource = data_init.init(resource, ());

		// Advertise supported capabilities.
		resource.supported_intent(wp_color_manager_v1::RenderIntent::Perceptual);
		resource.supported_feature(wp_color_manager_v1::Feature::Parametric);
		// Arbitrary container primaries are not supported by the encoder.
		resource.supported_feature(wp_color_manager_v1::Feature::SetMasteringDisplayPrimaries);
		resource.supported_feature(wp_color_manager_v1::Feature::ExtendedTargetVolume);
		resource.supported_feature(wp_color_manager_v1::Feature::SetLuminances);
		resource.supported_feature(wp_color_manager_v1::Feature::WindowsScrgb);
		if resource.version() >= 3 {
			resource.supported_feature(wp_color_manager_v1::Feature::WindowsBt2100);
		}
		resource.supported_tf_named(wp_color_manager_v1::TransferFunction::Srgb);
		resource.supported_tf_named(wp_color_manager_v1::TransferFunction::Gamma22);
		resource.supported_tf_named(wp_color_manager_v1::TransferFunction::St2084Pq);
		resource.supported_tf_named(wp_color_manager_v1::TransferFunction::ExtLinear);
		resource.supported_primaries_named(wp_color_manager_v1::Primaries::Srgb);
		resource.supported_primaries_named(wp_color_manager_v1::Primaries::Bt2020);
		resource.done();
	}
}

// ---------------------------------------------------------------------------
// wp_color_representation_manager_v1 — Global
// ---------------------------------------------------------------------------

impl GlobalDispatch<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, ()> for MoonshineCompositor {
	fn bind(
		_state: &mut Self,
		_handle: &DisplayHandle,
		_client: &Client,
		resource: New<wp_color_representation_manager_v1::WpColorRepresentationManagerV1>,
		_global_data: &(),
		data_init: &mut DataInit<'_, Self>,
	) {
		let resource = data_init.init(resource, ());

		// Advertise supported alpha modes.
		resource.supported_alpha_mode(wp_color_representation_surface_v1::AlphaMode::PremultipliedElectrical);

		// Advertise identity coefficients (RGB) with full range.
		resource.supported_coefficients_and_ranges(
			wp_color_representation_surface_v1::Coefficients::Identity,
			wp_color_representation_surface_v1::Range::Full,
		);

		resource.done();
	}
}

impl Dispatch<wp_color_manager_v1::WpColorManagerV1, ()> for MoonshineCompositor {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &wp_color_manager_v1::WpColorManagerV1,
		request: wp_color_manager_v1::Request,
		_data: &(),
		_dhandle: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		tracing::trace!(?request, "wp_color_manager_v1 request");
		match request {
			wp_color_manager_v1::Request::Destroy => {},

			wp_color_manager_v1::Request::GetSurface { id, surface } => {
				// Initialize new IDs even on protocol errors: wayland-server
				// requires object data before returning from a constructor.
				let resource = data_init.init(
					id,
					ColorSurfaceData {
						surface: surface.clone(),
					},
				);
				if let Some(cm) = &mut state.color_management {
					if cm.surfaces.contains_key(&surface) {
						_resource.post_error(
							wp_color_manager_v1::Error::SurfaceExists,
							"Surface already has a color object",
						);
						return;
					}
					cm.surfaces.insert(surface, resource);
				}
			},

			wp_color_manager_v1::Request::GetOutput { id, output } => {
				let resource = data_init.init(id, ColorOutputData { output });
				if let Some(cm) = &mut state.color_management {
					cm.outputs.push(resource);
				}
			},

			wp_color_manager_v1::Request::GetSurfaceFeedback { id, surface } => {
				let resource = data_init.init(id, ColorSurfaceFeedbackData { _surface: surface });
				if let Some(cm) = &mut state.color_management {
					let (_, identity) = cm.preferred();
					send_preferred(&resource, identity);
					cm.feedback.push(resource);
				}
			},

			wp_color_manager_v1::Request::CreateParametricCreator { obj } => {
				data_init.init(
					obj,
					CreatorParamsUserData {
						params: Mutex::new(CreatorParams::default()),
					},
				);
			},

			wp_color_manager_v1::Request::CreateIccCreator { obj } => {
				data_init.init(obj, IccCreatorData);
				_resource.post_error(
					wp_color_manager_v1::Error::UnsupportedFeature,
					"ICC profiles are not supported",
				);
			},

			wp_color_manager_v1::Request::CreateWindowsBt2100 { image_description } => {
				// Predefined BT.2020/PQ space (HDR10) from the Windows-compatibility requests.
				let desc = ImageDescription::bt2020_pq();
				let resource = data_init.init(
					image_description,
					ImageDescriptionUserData {
						desc,
						valid: true,
						information_allowed: false,
					},
				);
				send_ready(&resource);
			},

			wp_color_manager_v1::Request::CreateWindowsScrgb { image_description } => {
				let desc = ImageDescription::scrgb_linear();
				let resource = data_init.init(
					image_description,
					ImageDescriptionUserData {
						desc,
						valid: true,
						information_allowed: false,
					},
				);
				send_ready(&resource);
			},

			_ => {
				tracing::debug!("Unhandled wp_color_manager_v1 request");
			},
		}
	}
}

// ---------------------------------------------------------------------------
// wp_color_management_surface_v1
// ---------------------------------------------------------------------------

impl Dispatch<wp_color_management_surface_v1::WpColorManagementSurfaceV1, ColorSurfaceData> for MoonshineCompositor {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &wp_color_management_surface_v1::WpColorManagementSurfaceV1,
		request: wp_color_management_surface_v1::Request,
		data: &ColorSurfaceData,
		_dhandle: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		if !data.surface.is_alive() {
			if !matches!(request, wp_color_management_surface_v1::Request::Destroy) {
				_resource.post_error(
					wp_color_management_surface_v1::Error::Inert,
					"Surface has been destroyed",
				);
			}
			return;
		}
		match request {
			wp_color_management_surface_v1::Request::Destroy => {
				if let Some(cm) = &mut state.color_management {
					cm.unset_pending(&data.surface);
					cm.surfaces.remove(&data.surface);
				}
			},

			wp_color_management_surface_v1::Request::SetImageDescription {
				image_description,
				render_intent,
			} => {
				if !matches!(
					render_intent.into_result(),
					Ok(wp_color_manager_v1::RenderIntent::Perceptual)
				) {
					_resource.post_error(
						wp_color_management_surface_v1::Error::RenderIntent,
						"Unsupported render intent",
					);
					return;
				}
				if let Some(desc_data) = image_description.data::<ImageDescriptionUserData>() {
					if !desc_data.valid {
						_resource.post_error(
							wp_color_management_surface_v1::Error::ImageDescription,
							"Image description is not ready",
						);
						return;
					}
					tracing::trace!(
						?desc_data.desc,
						"Surface set image description"
					);
					if let Some(cm) = &mut state.color_management {
						cm.set_pending(&data.surface, desc_data.desc);
					}
				}
			},

			wp_color_management_surface_v1::Request::UnsetImageDescription => {
				tracing::debug!("Surface unset image description");
				if let Some(cm) = &mut state.color_management {
					cm.unset_pending(&data.surface);
				}
			},

			_ => {},
		}
	}
}

// ---------------------------------------------------------------------------
// wp_image_description_v1
// ---------------------------------------------------------------------------

impl Dispatch<wp_image_description_v1::WpImageDescriptionV1, ImageDescriptionUserData> for MoonshineCompositor {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &wp_image_description_v1::WpImageDescriptionV1,
		request: wp_image_description_v1::Request,
		data: &ImageDescriptionUserData,
		_dhandle: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_image_description_v1::Request::Destroy => {},

			wp_image_description_v1::Request::GetInformation { information } => {
				let info = data_init.init(information, ImageDescriptionInfoData);
				if !data.information_allowed {
					_resource.post_error(
						wp_image_description_v1::Error::NoInformation,
						"This description does not allow information queries",
					);
					return;
				}
				tracing::debug!(?data.desc, "GetInformation: sending image description info");

				// Send parametric description events.
				match data.desc.primaries {
					Primaries::Srgb => info.primaries_named(wp_color_manager_v1::Primaries::Srgb),
					Primaries::Bt2020 => info.primaries_named(wp_color_manager_v1::Primaries::Bt2020),
				}
				match data.desc.transfer_function {
					TransferFunction::Srgb | TransferFunction::Gamma22 => {
						info.tf_named(if data.desc.transfer_function == TransferFunction::Srgb {
							wp_color_manager_v1::TransferFunction::Srgb
						} else {
							wp_color_manager_v1::TransferFunction::Gamma22
						});
						// sRGB: 0.2–80 cd/m², reference white 80 cd/m².
						info.luminances(2000, 80, 80);
						info.target_luminance(2000, 80);
					},
					TransferFunction::St2084Pq => {
						info.tf_named(wp_color_manager_v1::TransferFunction::St2084Pq);
						// PQ: 0–10000 cd/m², SDR reference white 203 cd/m².
						info.luminances(0, 10000, 203);
						match data.desc.mastering_luminance {
							// What the client's display can show.
							Some((min, max)) => {
								info.target_luminance(min, max / 10_000);
								if let Some(max_cll) = data.desc.max_cll {
									info.target_max_cll(max_cll);
								}
								if let Some(max_fall) = data.desc.max_fall {
									info.target_max_fall(max_fall);
								}
							},
							None => info.target_luminance(0, 10000),
						}
					},
					TransferFunction::ScrgbLinear => {
						info.tf_named(wp_color_manager_v1::TransferFunction::ExtLinear);
						// scRGB: linear with extended range, 1.0 == 80 cd/m² (IEC 61966-2-2).
						info.luminances(0, 80, 80);
						info.target_luminance(0, 10000);
					},
				}

				// done() is a destructor event that removes the child object from
				// the backend's map. Calling it here would panic because the
				// backend tries to set user_data on the deleted object after this
				// handler returns. Defer to after dispatch_clients.
				state.deferred_info_done.push(info);
			},

			_ => {},
		}
	}
}

// ---------------------------------------------------------------------------
// wp_color_management_output_v1 — minimal implementation
// ---------------------------------------------------------------------------

impl Dispatch<wp_color_management_output_v1::WpColorManagementOutputV1, ColorOutputData> for MoonshineCompositor {
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &wp_color_management_output_v1::WpColorManagementOutputV1,
		request: wp_color_management_output_v1::Request,
		_data: &ColorOutputData,
		_dhandle: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_color_management_output_v1::Request::Destroy => {
				if let Some(cm) = &mut state.color_management {
					cm.outputs.retain(|r| r != _resource);
				}
			},

			wp_color_management_output_v1::Request::GetImageDescription { image_description } => {
				let (desc, identity) = state.color_management.as_ref().map_or(
					(ImageDescription::srgb(), SRGB_IDENTITY),
					ColorManagementState::preferred,
				);
				let resource = data_init.init(
					image_description,
					ImageDescriptionUserData {
						desc,
						valid: true,
						information_allowed: true,
					},
				);
				send_identity(&resource, identity);
			},

			_ => {},
		}
	}
}

impl Dispatch<wp_color_representation_manager_v1::WpColorRepresentationManagerV1, ()> for MoonshineCompositor {
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &wp_color_representation_manager_v1::WpColorRepresentationManagerV1,
		request: wp_color_representation_manager_v1::Request,
		_data: &(),
		_dhandle: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_color_representation_manager_v1::Request::Destroy => {},

			wp_color_representation_manager_v1::Request::GetSurface { id, surface } => {
				data_init.init(id, ColorRepresentationSurfaceData { _surface: surface });
			},

			_ => {},
		}
	}
}
