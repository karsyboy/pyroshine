//! Native Wayland image descriptions are the sole source of surface color state.
//! Descriptions are applied at commit, looked up for the actual captured surface,
//! and carried with its pixels to the encoder. Unsupported encodings fail rather
//! than being mislabeled SDR. scRGB uses the encoder's 80 cd/m² linear scale.

use crate::session::compositor::color_management::description::CreatorParams;
use crate::session::display_luminance::DisplayLuminance;
use moonshine_management::dto::{DisplayLuminanceValues, LuminanceSource, ResolvedLuminance};
use std::collections::HashMap;

use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
	wp_color_management_output_v1, wp_color_management_surface_feedback_v1, wp_color_management_surface_v1,
	wp_color_manager_v1, wp_image_description_creator_icc_v1, wp_image_description_creator_params_v1,
	wp_image_description_info_v1, wp_image_description_v1,
};
use smithay::reexports::wayland_protocols::wp::color_representation::v1::server::{
	wp_color_representation_manager_v1, wp_color_representation_surface_v1,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, DisplayHandle, Resource};

use crate::session::capture::frame::{FrameColorSpace, HdrMetadata, MasteringDisplay};
use crate::session::compositor::state::MoonshineCompositor;

mod description;
mod protocol;

use self::description::supported_description;
pub(crate) use self::description::{ImageDescription, Primaries, TransferFunction};
pub(crate) use self::protocol::{
	ColorOutputData, ColorRepresentationSurfaceData, ColorSurfaceFeedbackData, CreatorParamsUserData, IccCreatorData,
	ImageDescriptionInfoData, ImageDescriptionUserData,
};
use self::protocol::{new_identity, send_identity, send_preferred, send_ready};

// ---------------------------------------------------------------------------
// Compositor-level color management state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct SurfaceColor {
	description: Option<ImageDescription>,
}
impl smithay::wayland::compositor::Cacheable for SurfaceColor {
	fn commit(&mut self, _: &DisplayHandle) -> Self {
		Self {
			description: self.description,
		}
	}
	fn merge_into(self, destination: &mut Self, _: &DisplayHandle) {
		destination.description = self.description;
	}
}

/// Tracks per-surface color space declarations.
pub(crate) struct ColorManagementState {
	/// Surface references used to resolve render-element IDs. Color itself is
	/// held in Smithay's transaction cache, atomically with its buffer.
	declared: HashMap<smithay::backend::renderer::element::Id, WlSurface>,
	observed: HashMap<smithay::backend::renderer::element::Id, Option<ImageDescription>>,
	/// Surfaces with an unlatched `set_pending`/`unset_pending` change and the
	/// expected committed description once their transaction latches. Empty in
	/// steady state so `refresh_color_state()` skips `with_states` locks.
	pending: HashMap<smithay::backend::renderer::element::Id, Option<ImageDescription>>,
	surfaces: HashMap<WlSurface, wp_color_management_surface_v1::WpColorManagementSurfaceV1>,
	outputs: Vec<wp_color_management_output_v1::WpColorManagementOutputV1>,
	feedback: Vec<wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1>,
	/// Whether HDR mode was negotiated with the Moonlight client.
	pub hdr: bool,
	display: Option<DisplayLuminance>,
	output_luminance: Option<ResolvedLuminance>,
	preferred_identity: u64,
}

impl ColorManagementState {
	/// Create a new state and register the protocol globals.
	pub fn new(
		display: &DisplayHandle,
		hdr: bool,
		client_display: Option<DisplayLuminance>,
		output_luminance: Option<ResolvedLuminance>,
	) -> Self {
		// Advertise wp_color_manager_v1 (interface version 3).
		display.create_global::<MoonshineCompositor, wp_color_manager_v1::WpColorManagerV1, _>(3, ());
		// Advertise wp_color_representation_manager_v1 (interface version 1).
		display
			.create_global::<MoonshineCompositor, wp_color_representation_manager_v1::WpColorRepresentationManagerV1, _>(
				1,
				(),
			);

		Self {
			declared: HashMap::new(),
			observed: HashMap::new(),
			pending: HashMap::new(),
			surfaces: HashMap::new(),
			outputs: Vec::new(),
			feedback: Vec::new(),
			hdr,
			display: client_display,
			output_luminance,
			preferred_identity: new_identity(),
		}
	}

	/// Output feedback changes with the negotiated stream, including reconnects.
	pub fn reconfigure(&mut self, hdr: bool, output_luminance: Option<ResolvedLuminance>) {
		let before = self.preferred().0;
		self.hdr = hdr;
		self.output_luminance = output_luminance;
		self.update_preferred(before);
	}

	/// Update the display from the current control peer.
	pub fn show_on(&mut self, display: Option<DisplayLuminance>) -> bool {
		let before = self.preferred().0;
		self.display = display;
		self.update_preferred(before)
	}

	fn preferred(&self) -> (ImageDescription, u64) {
		if !self.hdr {
			return (ImageDescription::srgb(), protocol::SRGB_IDENTITY);
		}
		let limits = self
			.output_luminance
			.filter(|limits| limits.source != LuminanceSource::Host);
		if let Some(display) = self.reported_display() {
			return (ImageDescription::bt2020_pq_for(display), self.preferred_identity);
		}
		match limits {
			Some(limits) => {
				let values = DisplayLuminanceValues::from(limits.limits);
				let peak = values.max_nits.ceil() as u32;
				let desc = ImageDescription {
					mastering_luminance: Some(((values.min_nits * 10_000.0).round() as u32, peak * 10_000)),
					max_fall: Some(values.max_average_nits.ceil() as u32),
					..ImageDescription::bt2020_pq()
				};
				(desc, self.preferred_identity)
			},
			None => (ImageDescription::bt2020_pq(), protocol::PQ_IDENTITY),
		}
	}

	// The manual profile remains authoritative when the peer changes displays.
	fn reported_display(&self) -> Option<DisplayLuminance> {
		self.display.filter(|_| {
			self.output_luminance
				.is_none_or(|limits| limits.source != LuminanceSource::Manual)
		})
	}

	fn update_preferred(&mut self, before: ImageDescription) -> bool {
		let (after, _) = self.preferred();
		if before == after {
			return false;
		}
		self.preferred_identity = new_identity();
		let (_, identity) = self.preferred();
		self.outputs.retain(Resource::is_alive);
		self.feedback.retain(Resource::is_alive);
		for resource in &self.outputs {
			resource.image_description_changed();
			if let Some(data) = resource.data::<ColorOutputData>()
				&& data.output.version() >= 2
			{
				data.output.done();
			}
		}
		for resource in &self.feedback {
			send_preferred(resource, identity);
		}
		true
	}

	/// Set a pending image description for a surface (from `set_image_description`).
	pub fn set_pending(&mut self, surface: &WlSurface, desc: ImageDescription) {
		tracing::trace!(
			surface_id = ?surface.id(),
			color_space = ?desc.to_frame_color_space(),
			"set_pending"
		);
		let id = smithay::backend::renderer::element::Id::from_wayland_resource(surface);
		self.declared.insert(id.clone(), surface.clone());
		self.pending.insert(id, Some(desc));
		smithay::wayland::compositor::with_states(surface, |states| {
			states.cached_state.get::<SurfaceColor>().pending().description = Some(desc);
		});
	}

	/// Reset on the next surface transaction, including synchronized children.
	pub fn unset_pending(&mut self, surface: &WlSurface) {
		let id = smithay::backend::renderer::element::Id::from_wayland_resource(surface);
		if self.declared.contains_key(&id) || self.observed.contains_key(&id) {
			self.pending.insert(id, None);
		}
		smithay::wayland::compositor::with_states(surface, |states| {
			states.cached_state.get::<SurfaceColor>().pending().description = None;
		});
	}

	/// Detect color changes after native buffer transactions have latched.
	/// A transfer-function change needs redraw even without pixel damage.
	pub fn refresh_color_state(&mut self) -> bool {
		if self.pending.is_empty() {
			return false;
		}
		let mut changed = false;
		let declared = &self.declared;
		let observed = &mut self.observed;
		self.pending.retain(|id, expected| {
			let Some(surface) = declared.get(id) else {
				return false;
			};
			let description = if surface.is_alive() {
				smithay::wayland::compositor::with_states(surface, Self::committed_description)
			} else {
				None
			};
			if observed.get(id).copied().flatten() != description {
				observed.insert(id.clone(), description);
				tracing::debug!(surface_id = ?surface.id(), ?description, "Native Wayland color state committed");
				changed = true;
			}
			// Keep watching synchronized subsurfaces until their parent latches the update.
			surface.is_alive() && description != *expected
		});
		changed
	}

	/// Read a surface's committed description while the caller already holds its
	/// `SurfaceData` lock (for example inside `with_surface_tree_upward`).
	pub(crate) fn committed_description(
		states: &smithay::wayland::compositor::SurfaceData,
	) -> Option<ImageDescription> {
		states.cached_state.get::<SurfaceColor>().current().description
	}

	/// Resolve only the surface whose pixels are being exported. Other live
	/// (including hidden) HDR surfaces cannot describe this DMA-BUF.
	pub fn surface_color_space(&self, surface: &WlSurface) -> FrameColorSpace {
		self.surface_description(surface)
			.map(ImageDescription::to_frame_color_space)
			.unwrap_or(FrameColorSpace::Srgb)
	}

	fn surface_description(&self, surface: &WlSurface) -> Option<ImageDescription> {
		if !surface.is_alive() {
			return None;
		}
		smithay::wayland::compositor::with_states(surface, Self::committed_description)
	}

	pub fn surface_hdr_metadata(&self, surface: &WlSurface) -> Option<HdrMetadata> {
		self.hdr_metadata(self.surface_description(surface)?)
	}

	/// Static metadata of an HDR description, keeping each group's presence.
	///
	/// The mastering display is reported only when the client declared its
	/// luminance range: the protocol's implied default (the primary
	/// luminance range, 10000 nits for PQ) and scRGB's 80-nit reference
	/// white describe the encoding, not a mastering display. Declared
	/// luminance without primaries uses the description's own primaries and
	/// D65, as the protocol defines.
	pub(crate) fn description_hdr_metadata(desc: ImageDescription) -> Option<HdrMetadata> {
		if !desc.to_frame_color_space().is_hdr()
			|| (desc.max_cll.is_none()
				&& desc.max_fall.is_none()
				&& desc.mastering_luminance.is_none()
				&& desc.mastering_primaries.is_none())
		{
			return None;
		}
		// Clamp u32 protocol values to u16 range for the Moonlight HDR metadata.
		// Well-behaved clients stay within range; clamp rather than truncate.
		let sat = |v: u32| -> u16 { u16::try_from(v).unwrap_or(u16::MAX) };
		let mastering = desc
			.mastering_luminance
			.map(|(min_luminance, max_luminance)| MasteringDisplay {
				display_primaries: desc.mastering_primaries.map_or(
					if desc.primaries == Primaries::Bt2020 {
						[(35400, 14600), (8500, 39850), (6550, 2300)]
					} else {
						[(32000, 16500), (15000, 30000), (7500, 3000)]
					},
					|p| {
						[
							(sat(p[0].0), sat(p[0].1)),
							(sat(p[1].0), sat(p[1].1)),
							(sat(p[2].0), sat(p[2].1)),
						]
					},
				),
				white_point: desc.white_point.map_or((15635, 16450), |(x, y)| (sat(x), sat(y))),
				max_luminance,
				min_luminance,
			});
		Some(HdrMetadata {
			mastering,
			max_cll: desc.max_cll.map(sat),
			max_fall: desc.max_fall.map(sat),
			assumed: false,
		})
	}

	/// The metadata to send with a picture of `desc`: what its application
	/// declared, or else the client's display, which the application was told to
	/// draw for.
	pub(crate) fn hdr_metadata(&self, desc: ImageDescription) -> Option<HdrMetadata> {
		Self::description_hdr_metadata(desc).or_else(|| {
			let display = self
				.reported_display()
				.filter(|_| desc.to_frame_color_space().is_hdr())?;
			Some(display.hdr_metadata())
		})
	}

	/// Resolve HDR only from a rendered element belonging to the primary
	/// application's actual surface tree, including native Vulkan children.
	pub fn hdr_element_surface(
		&self,
		id: &smithay::backend::renderer::element::Id,
		root: &WlSurface,
	) -> Option<WlSurface> {
		let surface = self.declared.get(id)?;
		if !self.surface_color_space(surface).is_hdr() {
			return None;
		}
		let mut ancestor = Some(surface.clone());
		while let Some(current) = ancestor {
			if &current == root {
				return Some(surface.clone());
			}
			ancestor = smithay::wayland::compositor::get_parent(&current);
		}
		None
	}

	pub(super) fn element_color_space(&self, id: &smithay::backend::renderer::element::Id) -> FrameColorSpace {
		self.declared
			.get(id)
			.map(|surface| self.surface_color_space(surface))
			.unwrap_or_default()
	}

	/// What a draw element's own surface declares; nothing for undeclared
	/// elements, including cursors and XWayland.
	pub fn element_description(&self, id: &smithay::backend::renderer::element::Id) -> Option<ImageDescription> {
		self.declared
			.get(id)
			.and_then(|surface| self.surface_description(surface))
	}

	/// Clean up tracking for a destroyed surface.
	pub fn surface_destroyed(&mut self, surface: &WlSurface) {
		let id = smithay::backend::renderer::element::Id::from_wayland_resource(surface);
		self.declared.remove(&id);
		self.surfaces.remove(surface);
		self.observed.remove(&id);
		self.pending.remove(&id);
	}
}

// ---------------------------------------------------------------------------
// wp_image_description_creator_params_v1
// ---------------------------------------------------------------------------

use wp_image_description_creator_params_v1::{Error as ParamsError, Request as ParamsRequest};

/// A protocol error: its code and message.
type Violation = (ParamsError, &'static str);

/// Set a parameter that may be given once.
fn set_once<T>(parameter: &mut Option<T>, value: T, message: &'static str) -> Result<(), Violation> {
	if parameter.is_some() {
		return Err((ParamsError::AlreadySet, message));
	}
	*parameter = Some(value);
	Ok(())
}

const ALREADY_SET: &str = "Parameter already set";

impl CreatorParams {
	/// Take one `set_*` request. Others are ignored.
	fn apply(&mut self, request: ParamsRequest) -> Result<(), Violation> {
		match request {
			ParamsRequest::SetTfNamed { tf } => {
				let tf = match tf.into_result() {
					Ok(wp_color_manager_v1::TransferFunction::St2084Pq) => TransferFunction::St2084Pq,
					Ok(wp_color_manager_v1::TransferFunction::Gamma22) => TransferFunction::Gamma22,
					Ok(wp_color_manager_v1::TransferFunction::Srgb) => TransferFunction::Srgb,
					Ok(wp_color_manager_v1::TransferFunction::ExtLinear) => TransferFunction::ScrgbLinear,
					_ => return Err((ParamsError::InvalidTf, "Unsupported transfer function")),
				};
				set_once(&mut self.transfer_function, tf, ALREADY_SET)
			},
			ParamsRequest::SetPrimariesNamed { primaries } => {
				let primaries = match primaries.into_result() {
					Ok(wp_color_manager_v1::Primaries::Bt2020) => Primaries::Bt2020,
					Ok(wp_color_manager_v1::Primaries::Srgb) => Primaries::Srgb,
					_ => return Err((ParamsError::InvalidPrimariesNamed, "Unsupported primaries")),
				};
				set_once(&mut self.primaries, primaries, ALREADY_SET)
			},
			ParamsRequest::SetMaxCll { max_cll } => {
				self.max_cll = Some(max_cll);
				Ok(())
			},
			ParamsRequest::SetMaxFall { max_fall } => {
				self.max_fall = Some(max_fall);
				Ok(())
			},
			ParamsRequest::SetMasteringLuminance { min_lum, max_lum } => {
				if u64::from(max_lum) * 10000 <= u64::from(min_lum) {
					return Err((ParamsError::InvalidLuminance, "Invalid mastering luminance range"));
				}
				// min_lum is in 0.0001 cd/m² units; max_lum is in 1 cd/m² units.
				// Normalize both to 0.0001 cd/m² units.
				let range = (min_lum, max_lum.saturating_mul(10000));
				set_once(&mut self.mastering_luminance, range, ALREADY_SET)
			},
			ParamsRequest::SetMasteringDisplayPrimaries {
				r_x,
				r_y,
				g_x,
				g_y,
				b_x,
				b_y,
				w_x,
				w_y,
			} => {
				// Protocol sends primaries as 1/1,000,000 chromaticity (i32).
				// Convert to 0.00002 units (divide by 20) to match CTA-861.G format.
				let point = |x: i32, y: i32| ((x.max(0) as u32) / 20, (y.max(0) as u32) / 20);
				let primaries = [point(r_x, r_y), point(g_x, g_y), point(b_x, b_y)];
				set_once(
					&mut self.mastering_primaries,
					primaries,
					"Mastering primaries already set",
				)?;
				self.white_point = Some(point(w_x, w_y));
				Ok(())
			},
			ParamsRequest::SetLuminances {
				min_lum,
				max_lum,
				reference_lum,
			} => {
				if u64::from(max_lum) * 10000 <= u64::from(min_lum)
					|| u64::from(reference_lum) * 10000 <= u64::from(min_lum)
				{
					return Err((ParamsError::InvalidLuminance, "Invalid luminance range"));
				}
				set_once(
					&mut self.luminances,
					(min_lum, max_lum, reference_lum),
					"Luminances already set",
				)
			},
			ParamsRequest::SetTfPower { .. } | ParamsRequest::SetPrimaries { .. } => Err((
				ParamsError::UnsupportedFeature,
				"Only advertised named encodings are supported",
			)),
			_ => Ok(()),
		}
	}

	/// The description the parameters ask for, once they are complete.
	fn description(&self) -> Option<ImageDescription> {
		Some(ImageDescription {
			transfer_function: self.transfer_function?,
			primaries: self.primaries?,
			max_cll: self.max_cll,
			max_fall: self.max_fall,
			mastering_luminance: self.mastering_luminance,
			mastering_primaries: self.mastering_primaries,
			white_point: self.white_point,
		})
	}
}

impl Dispatch<wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1, CreatorParamsUserData>
	for MoonshineCompositor
{
	fn request(
		_state: &mut Self,
		_client: &Client,
		resource: &wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1,
		request: ParamsRequest,
		data: &CreatorParamsUserData,
		_dhandle: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		let mut params = data.params.lock().unwrap();
		let ParamsRequest::Create { image_description } = request else {
			tracing::debug!(?request, "Image description parameter");
			if let Err((code, message)) = params.apply(request) {
				resource.post_error(code, message);
			}
			return;
		};
		let description = params.description();
		let valid = description.is_some_and(|desc| supported_description(desc, params.luminances));
		// Initialized even on a protocol error: wayland-server requires object
		// data before returning from a constructor.
		let created = data_init.init(
			image_description,
			ImageDescriptionUserData {
				desc: description.unwrap_or_else(ImageDescription::srgb),
				valid,
				information_allowed: false,
			},
		);
		if description.is_none() {
			resource.post_error(
				ParamsError::IncompleteSet,
				"Transfer function and primaries are required",
			);
		} else if valid {
			tracing::trace!(?description, "Created parametric image description");
			send_ready(&created);
		} else {
			created.failed(
				wp_image_description_v1::Cause::Unsupported,
				"Unsupported color encoding or luminance scale".to_string(),
			);
		}
	}
}

// ---------------------------------------------------------------------------
// wp_image_description_info_v1 — no client requests (events only)
// ---------------------------------------------------------------------------

impl Dispatch<wp_image_description_info_v1::WpImageDescriptionInfoV1, ImageDescriptionInfoData>
	for MoonshineCompositor
{
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &wp_image_description_info_v1::WpImageDescriptionInfoV1,
		_request: wp_image_description_info_v1::Request,
		_data: &ImageDescriptionInfoData,
		_dhandle: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		// wp_image_description_info_v1 has no client requests.
	}
}

// ---------------------------------------------------------------------------
// wp_color_management_surface_feedback_v1 — minimal implementation
// ---------------------------------------------------------------------------

impl Dispatch<wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1, ColorSurfaceFeedbackData>
	for MoonshineCompositor
{
	fn request(
		state: &mut Self,
		_client: &Client,
		_resource: &wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
		request: wp_color_management_surface_feedback_v1::Request,
		data: &ColorSurfaceFeedbackData,
		_dhandle: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_color_management_surface_feedback_v1::Request::Destroy => {
				if let Some(cm) = &mut state.color_management {
					cm.feedback.retain(|r| r != _resource);
				}
			},

			wp_color_management_surface_feedback_v1::Request::GetPreferred { image_description }
			| wp_color_management_surface_feedback_v1::Request::GetPreferredParametric { image_description } => {
				if !data._surface.is_alive() {
					data_init.init(
						image_description,
						ImageDescriptionUserData {
							desc: ImageDescription::srgb(),
							valid: false,
							information_allowed: false,
						},
					);
					_resource.post_error(
						wp_color_management_surface_feedback_v1::Error::Inert,
						"Surface has been destroyed",
					);
					return;
				}
				let (desc, identity) = state.color_management.as_ref().map_or(
					(ImageDescription::srgb(), protocol::SRGB_IDENTITY),
					ColorManagementState::preferred,
				);
				tracing::debug!(?desc, "GetPreferred: returning image description");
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

// ---------------------------------------------------------------------------
// wp_image_description_creator_icc_v1 — stub (not supported)
// ---------------------------------------------------------------------------

impl Dispatch<wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1, IccCreatorData>
	for MoonshineCompositor
{
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1,
		request: wp_image_description_creator_icc_v1::Request,
		_data: &IccCreatorData,
		_dhandle: &DisplayHandle,
		data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_image_description_creator_icc_v1::Request::Create { image_description } => {
				// ICC profiles are not supported. Create a default sRGB description
				// and signal failure with the `failed` event.
				let resource = data_init.init(
					image_description,
					ImageDescriptionUserData {
						desc: ImageDescription::srgb(),
						valid: false,
						information_allowed: false,
					},
				);
				resource.failed(
					wp_image_description_v1::Cause::Unsupported,
					"ICC profiles are not supported".to_string(),
				);
			},

			_ => {
				// set_icc_file — accept but ignore.
			},
		}
	}
}

// ---------------------------------------------------------------------------
// wp_color_representation_surface_v1
// ---------------------------------------------------------------------------

impl Dispatch<wp_color_representation_surface_v1::WpColorRepresentationSurfaceV1, ColorRepresentationSurfaceData>
	for MoonshineCompositor
{
	fn request(
		_state: &mut Self,
		_client: &Client,
		_resource: &wp_color_representation_surface_v1::WpColorRepresentationSurfaceV1,
		request: wp_color_representation_surface_v1::Request,
		_data: &ColorRepresentationSurfaceData,
		_dhandle: &DisplayHandle,
		_data_init: &mut DataInit<'_, Self>,
	) {
		match request {
			wp_color_representation_surface_v1::Request::Destroy => {},

			wp_color_representation_surface_v1::Request::SetAlphaMode { alpha_mode } => {
				tracing::debug!(?alpha_mode, "Surface set alpha mode");
				if !matches!(
					alpha_mode.into_result(),
					Ok(wp_color_representation_surface_v1::AlphaMode::PremultipliedElectrical)
				) {
					_resource.post_error(
						wp_color_representation_surface_v1::Error::AlphaMode,
						"Only premultiplied electrical alpha is supported",
					);
				}
			},

			wp_color_representation_surface_v1::Request::SetCoefficientsAndRange { coefficients, range } => {
				tracing::debug!(?coefficients, ?range, "Surface set coefficients and range");
				if !matches!(
					coefficients.into_result(),
					Ok(wp_color_representation_surface_v1::Coefficients::Identity)
				) || !matches!(range.into_result(), Ok(wp_color_representation_surface_v1::Range::Full))
				{
					_resource.post_error(
						wp_color_representation_surface_v1::Error::Coefficients,
						"Only identity/full-range RGB is supported",
					);
				}
			},

			wp_color_representation_surface_v1::Request::SetChromaLocation { chroma_location } => {
				tracing::debug!(?chroma_location, "Surface set chroma location");
				// Accept but don't act — passthrough.
			},

			_ => {},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState};
	use std::{os::unix::net::UnixStream, sync::Arc};
	use wayland_client::{
		Connection, QueueHandle,
		protocol::{wl_compositor, wl_registry, wl_subcompositor, wl_subsurface, wl_surface},
	};
	struct Server {
		compositor: CompositorState,
		surfaces: Vec<WlSurface>,
	}
	struct ClientData {
		compositor: CompositorClientState,
	}
	impl smithay::reexports::wayland_server::backend::ClientData for ClientData {}
	impl CompositorHandler for Server {
		fn compositor_state(&mut self) -> &mut CompositorState {
			&mut self.compositor
		}
		fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
			&client.get_data::<ClientData>().unwrap().compositor
		}
		fn new_surface(&mut self, surface: &WlSurface) {
			self.surfaces.push(surface.clone());
		}
		fn commit(&mut self, _: &WlSurface) {}
	}
	smithay::delegate_dispatch2!(Server);
	#[derive(Default)]
	struct Peer {
		compositor_name: u32,
		subcompositor_name: u32,
		color_manager_name: u32,
		preferred_identity: Option<u64>,
		luminances: Option<(u32, u32, u32)>,
		target_luminance: Option<(u32, u32)>,
		target_max_fall: Option<u32>,
	}
	impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Peer {
		fn event(
			state: &mut Self,
			_: &wl_registry::WlRegistry,
			event: wl_registry::Event,
			_: &(),
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
			if let wl_registry::Event::Global { name, interface, .. } = event {
				match interface.as_str() {
					"wl_compositor" => state.compositor_name = name,
					"wl_subcompositor" => state.subcompositor_name = name,
					"wp_color_manager_v1" => state.color_manager_name = name,
					_ => {},
				}
			}
		}
	}
	wayland_client::delegate_noop!(Peer: ignore wl_compositor::WlCompositor);
	wayland_client::delegate_noop!(Peer: ignore wl_surface::WlSurface);
	wayland_client::delegate_noop!(Peer: ignore wl_subcompositor::WlSubcompositor);
	wayland_client::delegate_noop!(Peer: ignore wl_subsurface::WlSubsurface);
	use wayland_protocols::wp::color_management::v1::client as native;
	wayland_client::delegate_noop!(Peer: ignore native::wp_color_manager_v1::WpColorManagerV1);
	wayland_client::delegate_noop!(Peer: ignore native::wp_color_management_surface_v1::WpColorManagementSurfaceV1);
	wayland_client::delegate_noop!(Peer: ignore native::wp_image_description_creator_params_v1::WpImageDescriptionCreatorParamsV1);
	wayland_client::delegate_noop!(Peer: ignore native::wp_image_description_creator_icc_v1::WpImageDescriptionCreatorIccV1);
	wayland_client::delegate_noop!(Peer: ignore native::wp_image_description_v1::WpImageDescriptionV1);
	impl wayland_client::Dispatch<native::wp_image_description_info_v1::WpImageDescriptionInfoV1, ()> for Peer {
		fn event(
			state: &mut Self,
			_: &native::wp_image_description_info_v1::WpImageDescriptionInfoV1,
			event: native::wp_image_description_info_v1::Event,
			_: &(),
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
			use native::wp_image_description_info_v1::Event;
			match event {
				Event::Luminances {
					min_lum,
					max_lum,
					reference_lum,
				} => {
					state.luminances = Some((min_lum, max_lum, reference_lum));
				},
				Event::TargetLuminance { min_lum, max_lum } => state.target_luminance = Some((min_lum, max_lum)),
				Event::TargetMaxFall { max_fall } => state.target_max_fall = Some(max_fall),
				_ => {},
			}
		}
	}

	impl
		wayland_client::Dispatch<
			native::wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
			(),
		> for Peer
	{
		fn event(
			state: &mut Self,
			_: &native::wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1,
			event: native::wp_color_management_surface_feedback_v1::Event,
			_: &(),
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
			if let native::wp_color_management_surface_feedback_v1::Event::PreferredChanged2 {
				identity_hi,
				identity_lo,
			} = event
			{
				state.preferred_identity = Some(u64::from(identity_hi) << 32 | u64::from(identity_lo));
			}
		}
	}

	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn preferred_luminance_follows_pq_output_across_reconfigure() {
		use super::super::{Compositor, CompositorConfig, CompositorContext};
		use crate::session::capture::{CapturePacing, OutputMode};
		use crate::session::manager::SessionShutdownReason;
		use moonshine_management::dto::DisplayLuminanceValues;

		let limits = moonshine_management::dto::DisplayLuminance::try_from(DisplayLuminanceValues {
			min_nits: 0.001234,
			max_nits: 650.25,
			max_average_nits: 400.0,
		})
		.unwrap();
		let display = ResolvedLuminance {
			source: LuminanceSource::Client,
			limits,
		};
		let stop = async_shutdown::ShutdownManager::new();
		let (foreground, _) = tokio::sync::watch::channel(None);
		let (compositor, _handles) = Compositor::new(
			CompositorConfig::default(),
			CompositorContext {
				width: 1280,
				height: 720,
				refresh_rate: 60,
				hdr: true,
				display_luminance: None,
				output_luminance: Some(display),
				auto_hdr: Default::default(),
				auto_hdr_game_executable: None,
				output_scale: 1.0,
				log_stats: false,
			},
			stop.clone(),
			foreground,
		);
		let mut launched = compositor.launch().unwrap();
		assert!(launched.ready().capabilities.hdr(), "test GPU must support HDR capture");
		let path = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		let connection = Connection::from_socket(UnixStream::connect(path).unwrap()).unwrap();
		let mut queue = connection.new_event_queue::<Peer>();
		let qh = queue.handle();
		let registry = connection.display().get_registry(&qh, ());
		let mut peer = Peer::default();
		queue.roundtrip(&mut peer).unwrap();
		let manager: native::wp_color_manager_v1::WpColorManagerV1 = registry.bind(peer.color_manager_name, 3, &qh, ());
		let compositor: wl_compositor::WlCompositor = registry.bind(peer.compositor_name, 6, &qh, ());
		let surface = compositor.create_surface(&qh, ());
		let feedback = manager.get_surface_feedback(&surface, &qh, ());
		let snapshot = feedback.get_preferred(&qh, ());
		queue.roundtrip(&mut peer).unwrap();
		let first_identity = peer.preferred_identity.unwrap();

		let mut read = |description: &native::wp_image_description_v1::WpImageDescriptionV1| {
			let mut readings = Peer::default();
			let _info = description.get_information(&qh, ());
			queue.roundtrip(&mut readings).unwrap();
			readings
		};
		let readings = read(&snapshot);
		assert_eq!(readings.target_luminance, Some((12, 651)));
		assert_eq!(readings.target_max_fall, Some(400));
		assert_eq!(readings.luminances, Some((0, 10000, 203)));
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap();
		let mode = OutputMode {
			width: 1280,
			height: 720,
			refresh_rate: 60,
			hdr: true,
			output_luminance: None,
			auto_hdr_output: None,
			capture_pacing: CapturePacing::Fixed,
		};
		assert!(runtime.block_on(launched.reconfigure(mode)).unwrap());
		let new = feedback.get_preferred(&qh, ());
		let readings = read(&new);
		assert_ne!(readings.preferred_identity.unwrap(), first_identity);
		assert_eq!(readings.target_luminance, Some((0, 10000)));
		assert_eq!(readings.target_max_fall, None);
		assert_eq!(read(&snapshot).target_luminance, Some((12, 651)));

		assert!(
			!runtime
				.block_on(launched.reconfigure(OutputMode { hdr: false, ..mode }))
				.unwrap()
		);
		let sdr = feedback.get_preferred(&qh, ());
		let readings = read(&sdr);
		assert_eq!(readings.target_luminance, Some((2000, 80)));
		assert_eq!(readings.target_max_fall, None);
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		runtime.block_on(async {
			tokio::time::timeout(std::time::Duration::from_secs(10), stop.wait_shutdown_complete())
				.await
				.unwrap();
		});
	}

	/// What a game learns about the display: the preferred identities announced, and the luminance of
	/// the description it asked for.
	#[derive(Default)]
	struct Game {
		color_manager_name: u32,
		compositor_name: u32,
		preferred: Vec<u32>,
		target: Option<(u32, u32)>,
		max_cll: Option<u32>,
		max_fall: Option<u32>,
	}
	impl wayland_client::Dispatch<wl_registry::WlRegistry, ()> for Game {
		fn event(
			state: &mut Self,
			_: &wl_registry::WlRegistry,
			event: wl_registry::Event,
			_: &(),
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
			if let wl_registry::Event::Global { name, interface, .. } = event {
				match interface.as_str() {
					"wl_compositor" => state.compositor_name = name,
					"wp_color_manager_v1" => state.color_manager_name = name,
					_ => {},
				}
			}
		}
	}
	type Feedback = native::wp_color_management_surface_feedback_v1::WpColorManagementSurfaceFeedbackV1;
	impl wayland_client::Dispatch<Feedback, ()> for Game {
		fn event(
			state: &mut Self,
			_: &Feedback,
			event: <Feedback as wayland_client::Proxy>::Event,
			_: &(),
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
			use native::wp_color_management_surface_feedback_v1::Event;
			match event {
				Event::PreferredChanged { identity } => state.preferred.push(identity),
				Event::PreferredChanged2 { identity_lo, .. } => state.preferred.push(identity_lo),
				_ => {},
			}
		}
	}
	type Info = native::wp_image_description_info_v1::WpImageDescriptionInfoV1;
	impl wayland_client::Dispatch<Info, ()> for Game {
		fn event(
			state: &mut Self,
			_: &Info,
			event: <Info as wayland_client::Proxy>::Event,
			_: &(),
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
			use native::wp_image_description_info_v1::Event;
			match event {
				Event::TargetLuminance { min_lum, max_lum } => state.target = Some((min_lum, max_lum)),
				Event::TargetMaxCll { max_cll } => state.max_cll = Some(max_cll),
				Event::TargetMaxFall { max_fall } => state.max_fall = Some(max_fall),
				_ => {},
			}
		}
	}
	wayland_client::delegate_noop!(Game: ignore wl_compositor::WlCompositor);
	wayland_client::delegate_noop!(Game: ignore wl_surface::WlSurface);
	wayland_client::delegate_noop!(Game: ignore native::wp_color_manager_v1::WpColorManagerV1);
	wayland_client::delegate_noop!(Game: ignore native::wp_image_description_v1::WpImageDescriptionV1);

	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn games_are_told_how_bright_the_clients_display_is() {
		use super::super::{Compositor, CompositorConfig, CompositorContext};
		use crate::session::capture::input::CaptureInputEvent;
		use crate::session::manager::SessionShutdownReason;

		let first = DisplayLuminance {
			min: 50,
			peak: 800,
			full_frame: 300,
		};
		let second = DisplayLuminance {
			min: 500,
			peak: 400,
			full_frame: 160,
		};
		let stop = async_shutdown::ShutdownManager::new();
		let (foreground, _) = tokio::sync::watch::channel(None);
		let (compositor, handles) = Compositor::new(
			CompositorConfig {
				hdr: true,
				..Default::default()
			},
			CompositorContext {
				width: 1280,
				height: 720,
				refresh_rate: 60,
				hdr: true,
				display_luminance: Some(first),
				output_luminance: None,
				auto_hdr_game_executable: None,
				auto_hdr: Default::default(),
				output_scale: 1.0,
				log_stats: false,
			},
			stop.clone(),
			foreground,
		);
		let launched = compositor.launch().unwrap();
		assert!(launched.ready().capabilities.hdr(), "needs a GPU that captures HDR");
		let socket = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		let connection = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
		let mut queue = connection.new_event_queue::<Game>();
		let qh = queue.handle();
		let registry = connection.display().get_registry(&qh, ());
		let mut game = Game::default();
		queue.roundtrip(&mut game).unwrap();
		let manager: native::wp_color_manager_v1::WpColorManagerV1 = registry.bind(game.color_manager_name, 3, &qh, ());
		let wl_compositor: wl_compositor::WlCompositor = registry.bind(game.compositor_name, 6, &qh, ());
		let surface = wl_compositor.create_surface(&qh, ());
		let feedback = manager.get_surface_feedback(&surface, &qh, ());

		let mut ask = |game: &mut Game| {
			(game.target, game.max_cll, game.max_fall) = Default::default();
			let description = feedback.get_preferred(&qh, ());
			queue.roundtrip(game).unwrap();
			let _info = description.get_information(&qh, ());
			queue.roundtrip(game).unwrap();
			(game.target, game.max_cll, game.max_fall)
		};
		assert_eq!(ask(&mut game), (Some((50, 800)), Some(800), Some(300)));
		assert_eq!(game.preferred.len(), 1);

		let mut show_on = |game: &mut Game, display, announced: usize| {
			handles
				.input
				.send(CaptureInputEvent::DisplayLuminance(display))
				.unwrap();
			let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
			loop {
				let told = ask(game);
				if game.preferred.len() == announced || std::time::Instant::now() > deadline {
					return (told, ask(game));
				}
			}
		};
		let (_, told) = show_on(&mut game, Some(second), 2);
		assert_eq!(told, (Some((500, 400)), Some(400), Some(160)));
		// The same display is no change.
		show_on(&mut game, Some(second), 2);
		assert_eq!(game.preferred.len(), 2);
		// A client that does not know: the whole range of the stream, as before.
		let (_, told) = show_on(&mut game, None, 3);
		assert_eq!(told, (Some((0, 10_000)), None, None));
		// The first display again. Its description is a new one, never a reused identity.
		let (_, told) = show_on(&mut game, Some(first), 4);
		assert_eq!(told, (Some((50, 800)), Some(800), Some(300)));
		let mut identities = game.preferred.clone();
		identities.sort_unstable();
		identities.dedup();
		assert_eq!(identities.len(), 4, "{:?}", game.preferred);

		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap()
			.block_on(async {
				tokio::time::timeout(std::time::Duration::from_secs(10), stop.wait_shutdown_complete())
					.await
					.unwrap();
			});
	}

	#[test]
	fn live_display_and_game_mode_profile_share_the_preferred_description() {
		let mut cm = colors();
		let limits = moonshine_management::dto::DisplayLuminance::try_from(DisplayLuminanceValues {
			min_nits: 0.001234,
			max_nits: 650.25,
			max_average_nits: 400.0,
		})
		.unwrap();
		let client = ResolvedLuminance {
			limits,
			source: LuminanceSource::Client,
		};
		let manual = ResolvedLuminance {
			source: LuminanceSource::Manual,
			..client
		};
		let display = DisplayLuminance {
			min: 50,
			peak: 800,
			full_frame: 300,
		};
		cm.reconfigure(true, Some(client));
		let legacy = cm.preferred();
		assert_eq!(legacy.0.mastering_luminance, Some((12, 6_510_000)));
		assert!(cm.show_on(Some(display)));
		assert_eq!(cm.preferred().0, ImageDescription::bt2020_pq_for(display));
		assert_ne!(cm.preferred().1, legacy.1);
		cm.reconfigure(true, Some(manual));
		let saved = cm.preferred();
		assert_eq!(saved.0, legacy.0);
		assert!(!cm.show_on(None));
		assert_eq!(cm.preferred(), saved);
		assert!(cm.hdr_metadata(ImageDescription::bt2020_pq()).is_none());
		cm.reconfigure(false, None);
		assert_eq!(cm.preferred(), (ImageDescription::srgb(), protocol::SRGB_IDENTITY));
		cm.reconfigure(true, None);
		assert_eq!(cm.preferred(), (ImageDescription::bt2020_pq(), protocol::PQ_IDENTITY));
	}

	#[test]
	fn undeclared_hdr_content_was_drawn_for_the_clients_display() {
		let mut cm = colors();
		assert_eq!(cm.hdr_metadata(ImageDescription::bt2020_pq()), None);
		cm.show_on(Some(DisplayLuminance {
			min: 500,
			peak: 600,
			full_frame: 240,
		}));
		let metadata = cm.hdr_metadata(ImageDescription::bt2020_pq()).unwrap();
		let mastering = metadata.mastering.unwrap();
		assert_eq!((mastering.min_luminance, mastering.max_luminance), (500, 6_000_000));
		assert_eq!((metadata.max_cll, metadata.max_fall), (Some(600), Some(240)));
		assert!(metadata.assumed);
		assert_eq!(cm.hdr_metadata(ImageDescription::srgb()), None);
		// Content that says what it is keeps that.
		let declared = ImageDescription {
			max_cll: Some(1500),
			..ImageDescription::bt2020_pq()
		};
		let metadata = cm.hdr_metadata(declared).unwrap();
		assert_eq!((metadata.mastering, metadata.max_cll), (None, Some(1500)));
		assert!(!metadata.assumed);
	}

	#[test]
	#[ignore = "needs a GPU render node and Xwayland"]
	fn invalid_native_color_constructors_disconnect_only_the_offending_client() {
		use super::super::{Compositor, CompositorConfig, CompositorContext};
		use crate::session::manager::SessionShutdownReason;
		let stop = async_shutdown::ShutdownManager::new();
		let (foreground, _) = tokio::sync::watch::channel(None);
		let (compositor, _handles) = Compositor::new(
			CompositorConfig::default(),
			CompositorContext {
				width: 1280,
				height: 720,
				refresh_rate: 60,
				hdr: false,
				display_luminance: None,
				output_luminance: None,
				auto_hdr_game_executable: None,
				auto_hdr: Default::default(),
				output_scale: 1.0,
				log_stats: false,
			},
			stop.clone(),
			foreground,
		);
		let launched = compositor.launch().unwrap();
		let socket_path = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
			.join(&launched.ready().display.wayland_display);
		for case in 0..4 {
			let connection = Connection::from_socket(UnixStream::connect(&socket_path).unwrap()).unwrap();
			let mut queue = connection.new_event_queue::<Peer>();
			let qh = queue.handle();
			let registry = connection.display().get_registry(&qh, ());
			let mut peer = Peer::default();
			queue.roundtrip(&mut peer).unwrap();
			let manager: native::wp_color_manager_v1::WpColorManagerV1 =
				registry.bind(peer.color_manager_name, 3, &qh, ());
			let compositor: wl_compositor::WlCompositor = registry.bind(peer.compositor_name, 6, &qh, ());
			let surface = compositor.create_surface(&qh, ());
			match case {
				0 => {
					let _a = manager.get_surface(&surface, &qh, ());
					let _b = manager.get_surface(&surface, &qh, ());
				},
				1 => {
					let creator = manager.create_parametric_creator(&qh, ());
					let _desc = creator.create(&qh, ());
				},
				2 => {
					let _icc = manager.create_icc_creator(&qh, ());
				},
				3 => {
					let desc = manager.create_windows_scrgb(&qh, ());
					queue.roundtrip(&mut peer).unwrap();
					let _info = desc.get_information(&qh, ());
				},
				_ => unreachable!(),
			}
			assert!(
				queue.roundtrip(&mut peer).is_err(),
				"case {case} did not reject invalid protocol use"
			);
		}
		// A fresh, valid client must still be served after every invalid one.
		let connection = Connection::from_socket(UnixStream::connect(socket_path).unwrap()).unwrap();
		let mut queue = connection.new_event_queue::<Peer>();
		let _registry = connection.display().get_registry(&queue.handle(), ());
		queue.roundtrip(&mut Peer::default()).unwrap();
		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.build()
			.unwrap()
			.block_on(async {
				tokio::time::timeout(std::time::Duration::from_secs(10), stop.wait_shutdown_complete())
					.await
					.unwrap();
			});
	}

	struct Harness {
		display: smithay::reexports::wayland_server::Display<Server>,
		server: Server,
		connection: Connection,
		a: wl_surface::WlSurface,
		b: wl_surface::WlSurface,
		subcompositor: wl_subcompositor::WlSubcompositor,
		qh: QueueHandle<Peer>,
	}
	impl Harness {
		fn new() -> Self {
			let mut display = smithay::reexports::wayland_server::Display::<Server>::new().unwrap();
			let mut handle = display.handle();
			let compositor = CompositorState::new_v6::<Server>(&handle);
			let mut server = Server {
				compositor,
				surfaces: Vec::new(),
			};
			let (socket, peer) = UnixStream::pair().unwrap();
			handle
				.insert_client(
					socket,
					Arc::new(ClientData {
						compositor: CompositorClientState::default(),
					}),
				)
				.unwrap();
			let connection = Connection::from_socket(peer).unwrap();
			let mut queue = connection.new_event_queue::<Peer>();
			let qh = queue.handle();
			let registry = connection.display().get_registry(&qh, ());
			connection.flush().unwrap();
			display.dispatch_clients(&mut server).unwrap();
			handle.flush_clients().unwrap();
			queue.prepare_read().unwrap().read().unwrap();
			let mut state = Peer::default();
			queue.dispatch_pending(&mut state).unwrap();
			let compositor: wl_compositor::WlCompositor = registry.bind(state.compositor_name, 6, &qh, ());
			let subcompositor = registry.bind(state.subcompositor_name, 1, &qh, ());
			let a = compositor.create_surface(&qh, ());
			let b = compositor.create_surface(&qh, ());
			connection.flush().unwrap();
			display.dispatch_clients(&mut server).unwrap();
			assert_eq!(server.surfaces.len(), 2);
			Self {
				display,
				server,
				connection,
				a,
				b,
				subcompositor,
				qh,
			}
		}
		fn commit(&mut self, index: usize) {
			if index == 0 {
				self.a.commit();
			} else {
				self.b.commit();
			}
			self.dispatch();
		}
		fn dispatch(&mut self) {
			self.connection.flush().unwrap();
			self.display.dispatch_clients(&mut self.server).unwrap();
		}
	}
	fn colors() -> ColorManagementState {
		ColorManagementState {
			declared: HashMap::new(),
			observed: HashMap::new(),
			pending: HashMap::new(),
			surfaces: HashMap::new(),
			outputs: Vec::new(),
			feedback: Vec::new(),
			hdr: true,
			display: None,
			output_luminance: None,
			preferred_identity: protocol::PQ_IDENTITY,
		}
	}
	#[test]
	fn native_surface_color_lifecycle_and_metadata_isolation() {
		let mut h = Harness::new();
		let a = h.server.surfaces[0].clone();
		let b = h.server.surfaces[1].clone();
		let mut cm = colors();
		assert_eq!(cm.surface_color_space(&a), FrameColorSpace::Srgb);
		let mut pq = ImageDescription::bt2020_pq();
		pq.max_cll = Some(2000);
		pq.max_fall = Some(500);
		pq.mastering_luminance = Some((10, 12_000_000));
		pq.mastering_primaries = Some([(35400, 14600), (8500, 39850), (6550, 2300)]);
		pq.white_point = Some((15635, 16450));
		cm.set_pending(&a, pq);
		assert_eq!(cm.surface_color_space(&a), FrameColorSpace::Srgb);
		h.commit(0);
		assert_eq!(cm.surface_color_space(&a), FrameColorSpace::Bt2020Pq);
		let metadata = cm.surface_hdr_metadata(&a).unwrap();
		assert_eq!(metadata.max_cll, Some(2000));
		assert_eq!(metadata.max_fall, Some(500));
		let mastering = metadata.mastering.unwrap();
		assert_eq!(mastering.max_luminance, 12_000_000);
		assert_eq!(mastering.min_luminance, 10);
		assert_eq!(
			mastering.display_primaries,
			[(35400, 14600), (8500, 39850), (6550, 2300)]
		);
		assert_eq!(mastering.white_point, (15635, 16450));
		assert_eq!(cm.surface_color_space(&b), FrameColorSpace::Srgb);
		assert!(cm.surface_hdr_metadata(&b).is_none());
		cm.set_pending(&b, ImageDescription::scrgb_linear());
		h.commit(1);
		assert_eq!(cm.surface_color_space(&b), FrameColorSpace::ScrgbLinear);
		assert!(cm.surface_hdr_metadata(&b).is_none());
		cm.set_pending(&a, ImageDescription::srgb());
		h.commit(0);
		assert_eq!(cm.surface_color_space(&a), FrameColorSpace::Srgb);
		assert!(cm.surface_hdr_metadata(&a).is_none());
		cm.set_pending(&a, pq);
		h.commit(0);
		assert_eq!(cm.surface_color_space(&a), FrameColorSpace::Bt2020Pq);
		cm.unset_pending(&a);
		h.commit(0);
		assert_eq!(cm.surface_color_space(&a), FrameColorSpace::Srgb);
		cm.set_pending(&a, pq);
		h.commit(0);
		cm.surface_destroyed(&a);
		h.a.destroy();
		h.dispatch();
		assert!(
			cm.declared
				.keys()
				.all(|id| id != &smithay::backend::renderer::element::Id::from_wayland_resource(&a))
		);
		assert_eq!(cm.surface_color_space(&b), FrameColorSpace::ScrgbLinear);
	}
	#[test]
	fn synchronized_subsurface_color_follows_its_parent_transaction() {
		let mut h = Harness::new();
		let child = h.server.surfaces[1].clone();
		let _subsurface = h.subcompositor.get_subsurface(&h.b, &h.a, &h.qh, ());
		h.dispatch();
		let mut cm = colors();
		cm.set_pending(&child, ImageDescription::scrgb_linear());
		h.commit(1);
		assert_eq!(cm.surface_color_space(&child), FrameColorSpace::Srgb);
		h.commit(0);
		assert_eq!(cm.surface_color_space(&child), FrameColorSpace::ScrgbLinear);
		let id = smithay::backend::renderer::element::Id::from_wayland_resource(&child);
		assert_eq!(cm.hdr_element_surface(&id, &h.server.surfaces[0]), Some(child.clone()));
		assert!(cm.hdr_element_surface(&id, &child).is_some());
		cm.unset_pending(&child);
		h.commit(1);
		assert_eq!(cm.surface_color_space(&child), FrameColorSpace::ScrgbLinear);
		h.commit(0);
		assert_eq!(cm.surface_color_space(&child), FrameColorSpace::Srgb);
	}

	#[test]
	fn refresh_color_state_tracks_direct_and_synchronized_commits_then_goes_idle() {
		let mut h = Harness::new();
		let child = h.server.surfaces[1].clone();
		let _subsurface = h.subcompositor.get_subsurface(&h.b, &h.a, &h.qh, ());
		h.dispatch();
		let mut cm = colors();
		assert!(!cm.refresh_color_state());
		assert!(cm.pending.is_empty());

		cm.set_pending(&child, ImageDescription::bt2020_pq());
		// Child commits while synchronized: not latched yet, so stay pending.
		h.commit(1);
		assert!(!cm.refresh_color_state());
		assert!(!cm.pending.is_empty());

		// Parent commits: child color latches, reported once, then pending drains.
		h.commit(0);
		assert!(cm.refresh_color_state());
		assert!(cm.pending.is_empty());
		assert!(!cm.refresh_color_state());

		// Unset follows the same synchronized lifecycle.
		cm.unset_pending(&child);
		h.commit(1);
		assert!(!cm.refresh_color_state());
		assert!(!cm.pending.is_empty());
		h.commit(0);
		assert!(cm.refresh_color_state());
		assert!(cm.pending.is_empty());
		assert!(!cm.refresh_color_state());
	}

	#[test]
	fn partial_scrgb_metadata_keeps_reference_white_distinct_from_mastering_peak() {
		let desc = ImageDescription {
			max_cll: Some(2000),
			max_fall: Some(500),
			..ImageDescription::scrgb_linear()
		};
		let metadata = ColorManagementState::description_hdr_metadata(desc).unwrap();
		assert_eq!(metadata.max_cll, Some(2000));
		assert_eq!(metadata.max_fall, Some(500));
		// The 80-nit unit is not a mastering peak; none was declared.
		assert_eq!(metadata.mastering, None);
	}

	#[test]
	fn content_light_levels_alone_do_not_invent_a_mastering_display() {
		// PQ with only MaxCLL: the protocol's implied 10000-nit primary range
		// is not reported as the mastering display.
		let cll_only = ImageDescription {
			max_cll: Some(1500),
			..ImageDescription::bt2020_pq()
		};
		let metadata = ColorManagementState::description_hdr_metadata(cll_only).unwrap();
		assert_eq!(metadata.mastering, None);
		assert_eq!((metadata.max_cll, metadata.max_fall), (Some(1500), None));

		// Declared luminance without primaries uses the container primaries.
		let luminance_only = ImageDescription {
			mastering_luminance: Some((50, 6_000_000)),
			..ImageDescription::bt2020_pq()
		};
		let mastering = ColorManagementState::description_hdr_metadata(luminance_only)
			.unwrap()
			.mastering
			.unwrap();
		assert_eq!(mastering.max_luminance, 6_000_000);
		assert_eq!(mastering.min_luminance, 50);
		assert_eq!(
			mastering.display_primaries,
			[(35400, 14600), (8500, 39850), (6550, 2300)]
		);
		assert_eq!(
			ColorManagementState::description_hdr_metadata(ImageDescription::bt2020_pq()),
			None
		);
	}

	#[test]
	fn supported_encodings_and_luminance_scales() {
		assert!(supported_description(ImageDescription::srgb(), None));
		assert!(supported_description(
			ImageDescription::bt2020_pq(),
			Some((50, 10000, 203))
		));
		assert!(supported_description(
			ImageDescription::scrgb_linear(),
			Some((0, 80, 80))
		));
		assert!(!supported_description(
			ImageDescription::scrgb_linear(),
			Some((0, 1000, 203))
		));
		assert!(!supported_description(
			ImageDescription {
				primaries: Primaries::Bt2020,
				..ImageDescription::srgb()
			},
			None
		));
	}
}
