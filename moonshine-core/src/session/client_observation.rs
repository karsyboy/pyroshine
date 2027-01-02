//! Generation-scoped client observations and display preferences.

use std::sync::Arc;

use moonshine_management::dto::{
	ClientCompatibility, ClientFamilyPreference, ClientFamilySource, ClientProfile, DisplayLuminance,
	DisplayLuminanceValues, EffectiveClientProfile, LuminanceSource, ResolvedLuminance,
};

use super::display_luminance::DisplayLuminance as DisplayReport;
use super::ids::AuthorizationGeneration;
use super::stream::video::NegotiatedVideoFormat;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FamilyHint {
	#[default]
	Unknown,
	MacEnhanced,
	QtVPlus,
	MoonlightApple,
	VoidLink,
	Nightjar,
	Conflicting,
}

impl FamilyHint {
	/// Match the leading HTTP/RTSP product exactly. Ignore everything after it
	/// (including versions, platform comments and OS-supplied device names).
	pub(crate) fn product(agent: &str) -> Self {
		let Some(product) = agent.split_ascii_whitespace().next() else {
			return Self::Unknown;
		};
		let name = match product.split_once('/') {
			Some((name, version)) if !version.is_empty() && version.bytes().all(is_product_token) => name,
			Some(_) => return Self::Unknown,
			None => product,
		};
		[
			("MoonlightEnhanced", Self::MacEnhanced),
			("MoonlightVPlus", Self::QtVPlus),
			("Moonlight-VPlus", Self::QtVPlus),
			("VPlus", Self::QtVPlus),
			("com.moonlight-stream.Moonlight", Self::MoonlightApple),
			("VoidLink", Self::VoidLink),
			("Nightjar", Self::Nightjar),
		]
		.into_iter()
		.find_map(|(brand, hint)| name.eq_ignore_ascii_case(brand).then_some(hint))
		.unwrap_or_default()
	}

	pub(crate) fn combine(self, other: Self) -> Self {
		match (self, other) {
			(Self::Unknown, hint) | (hint, Self::Unknown) => hint,
			(a, b) if a == b => a,
			_ => Self::Conflicting,
		}
	}

	pub(crate) fn client_name(name: &str) -> Self {
		if name.eq_ignore_ascii_case("VoidLink") {
			Self::VoidLink
		} else {
			Self::Unknown
		}
	}
}

fn is_product_token(byte: u8) -> bool {
	byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// Preserve explicit zero and distinguish unreadable or ambiguous values from absence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Field<T> {
	#[default]
	Absent,
	Invalid,
	Value(T),
}

impl<T: std::str::FromStr> Field<T> {
	pub(crate) fn parse(value: Option<&str>) -> Self {
		match value {
			Some(value) => value.parse().map_or(Self::Invalid, Self::Value),
			None => Self::Absent,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HttpPhase {
	Launch,
	Resume,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HttpObservation {
	pub phase: HttpPhase,
	pub paired: bool,
	pub profile: Option<ClientProfile>,
	pub server_info_agent: Option<FamilyHint>,
	pub agent: FamilyHint,
	pub client_name: FamilyHint,
	pub hdr_mode: Field<u32>,
	pub vrr: Field<u32>,
	pub luminance_triplet: LuminanceOffer,
	/// The display a Rubylight client reported with this request (`rlHdrPeakNits` and its
	/// companions). The compositor tells applications this range instead of the resolved one,
	/// unless the profile sets manual limits.
	pub display_report: Option<DisplayReport>,
	pub sdr_white: Field<()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DescribeObservation {
	pub agent: FamilyHint,
	pub host_codec_mask: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AnnounceOffer {
	pub dynamic_range: Field<u32>,
	pub bit_depth: Field<u32>,
	pub bitstream_format: Field<u32>,
	pub chroma: Field<u32>,
	pub encoder_csc: Field<u32>,
	pub feature_flags: Field<u32>,
	pub dynamic_hdr_caps: Field<u64>,
	pub dynamic_hdr_preference: Field<u32>,
	pub direct_surface: Field<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AnnounceObservation {
	pub agent: FamilyHint,
	/// Parsed, allowlisted attributes, if the SDP itself was readable.
	pub offer: Option<AnnounceOffer>,
	/// Format accepted by the session manager, if negotiation succeeded.
	pub accepted: Option<NegotiatedVideoFormat>,
	pub dynamic_hdr: Option<super::dynamic_hdr::Selection>,
}

pub(crate) enum RtspObservation {
	Describe(DescribeObservation),
	Announce(AnnounceObservation),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HdrRequest {
	pub game_mode: bool,
	pub hdr: Option<bool>,
	pub luminance: Option<ResolvedLuminance>,
	pub auto_hdr_permission: super::auto_hdr::ClientPermission,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AuthorizedClientProfile {
	pub fingerprint: Arc<str>,
	/// What the operator sees. Its luminance is the range applications are told at authorization.
	pub effective: EffectiveClientProfile,
	/// The range of the output without a display report: what the stream is configured with, and
	/// what applications are told once the client no longer reports an HDR display.
	pub output_luminance: ResolvedLuminance,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LuminanceOffer {
	#[default]
	Absent,
	Invalid(&'static str),
	Value(DisplayLuminance),
}

impl HttpObservation {
	fn family(&self) -> FamilyHint {
		self.server_info_agent
			.unwrap_or_default()
			.combine(self.agent)
			.combine(self.client_name)
	}

	pub(crate) fn resolve_luminance(&self, manual: Option<DisplayLuminance>) -> ResolvedLuminance {
		let (source, limits) = match (manual, self.luminance_triplet) {
			(Some(limits), _) => (LuminanceSource::Manual, limits),
			(None, LuminanceOffer::Value(limits)) => (LuminanceSource::Client, limits),
			(None, _) => (LuminanceSource::Host, DisplayLuminance::HOST_REFERENCE),
		};
		ResolvedLuminance { source, limits }
	}

	/// The range applications are told when this request is authorized: the client's display
	/// report wins over everything but manual limits, as in the compositor.
	fn told_luminance(&self, manual: Option<DisplayLuminance>) -> ResolvedLuminance {
		let resolved = self.resolve_luminance(manual);
		if resolved.source == LuminanceSource::Manual {
			return resolved;
		}
		let reported = self.display_report.and_then(|display| {
			DisplayLuminance::try_from(DisplayLuminanceValues {
				min_nits: f64::from(display.min) / 10_000.0,
				max_nits: f64::from(display.peak),
				max_average_nits: f64::from(display.full_frame),
			})
			.ok()
		});
		match reported {
			Some(limits) => ResolvedLuminance {
				source: LuminanceSource::Client,
				limits,
			},
			None => resolved,
		}
	}

	fn effective_profile(&self, profile: ClientProfile) -> EffectiveClientProfile {
		use ClientFamilyPreference as Preference;
		use ClientFamilySource as Source;

		let (family, family_source) = if profile.family != Preference::Auto {
			(Some(profile.family), Source::Manual)
		} else {
			match self.family() {
				FamilyHint::Unknown => (None, Source::Unknown),
				FamilyHint::Conflicting => (None, Source::Conflicting),
				FamilyHint::MacEnhanced => (Some(Preference::MacEnhanced), Source::Detected),
				FamilyHint::QtVPlus => (Some(Preference::QtVPlus), Source::Detected),
				FamilyHint::MoonlightApple => (Some(Preference::MoonlightApple), Source::Detected),
				FamilyHint::VoidLink => (Some(Preference::VoidLink), Source::Detected),
				FamilyHint::Nightjar => (Some(Preference::Nightjar), Source::Detected),
			}
		};
		EffectiveClientProfile {
			family,
			family_source,
			auto_hdr_veto: profile.auto_hdr_veto,
			auto_hdr_tuning: profile.auto_hdr_tuning,
			compatibility: profile.effective_compatibility(),
			luminance: Some(self.told_luminance(profile.luminance)),
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientObservation {
	pub http: HttpObservation,
	pub profile: Option<AuthorizedClientProfile>,
	pub describe: Option<DescribeObservation>,
	pub announce: Option<AnnounceObservation>,
}

impl ClientObservation {
	pub(crate) fn new(http: HttpObservation, verified_fingerprint: Option<&str>) -> Self {
		let profile = verified_fingerprint
			.zip(http.profile)
			.map(|(fingerprint, profile)| AuthorizedClientProfile {
				fingerprint: fingerprint.into(),
				effective: http.effective_profile(profile),
				output_luminance: http.resolve_luminance(profile.luminance),
			});
		Self {
			http,
			profile,
			describe: None,
			announce: None,
		}
	}

	/// Foundation Sunshine lets the operator enable variable pacing for V+
	/// without a client request. Apply that behavior only to the authorized
	/// compatibility profile and leave explicit client requests in charge.
	pub(crate) fn uses_foundation_vrr(&self) -> bool {
		self.http.vrr == Field::Absent
			&& self.profile.as_ref().is_some_and(|profile| {
				profile.effective.family == Some(ClientFamilyPreference::QtVPlus)
					&& profile.effective.compatibility == ClientCompatibility::Foundation
			})
	}

	pub(crate) fn luminance(&self) -> ResolvedLuminance {
		self.profile
			.as_ref()
			.map(|profile| profile.output_luminance)
			.unwrap_or_else(|| self.http.resolve_luminance(None))
	}

	pub(crate) fn record_rtsp(&mut self, generation: AuthorizationGeneration, observation: RtspObservation) {
		let changed = match observation {
			RtspObservation::Describe(mut describe) => {
				if let Some(previous) = self.describe {
					describe.agent = describe.agent.combine(previous.agent);
				}
				(self.describe.replace(describe) != Some(describe)).then_some("describe")
			},
			RtspObservation::Announce(mut announce) => {
				if let Some(previous) = self.announce {
					announce.agent = announce.agent.combine(previous.agent);
				}
				(self.announce.replace(announce) != Some(announce)).then_some("announce")
			},
		};
		if let Some(phase) = changed {
			self.log(generation, phase);
		}
	}

	pub(crate) fn family(&self) -> FamilyHint {
		self.http
			.family()
			.combine(self.describe.map_or(FamilyHint::Unknown, |describe| describe.agent))
			.combine(self.announce.map_or(FamilyHint::Unknown, |announce| announce.agent))
	}

	pub(crate) fn log(&self, generation: AuthorizationGeneration, phase: &'static str) {
		tracing::debug!(
			%generation,
			phase,
			family = ?self.family(),
			paired = self.http.paired,
			output_luminance_nits = ?self.luminance(),
			profile = ?self.profile.as_ref().map(|profile| profile.effective),
			http = ?self.http,
			describe = ?self.describe,
			announce = ?self.announce,
			"Game Mode client negotiation"
		);
	}
}
