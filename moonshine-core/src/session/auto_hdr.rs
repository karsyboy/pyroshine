//! Auto HDR eligibility. The decision observes the base scene before conversion.

use moonshine_management::dto::AutoHdrTuning;
use serde::{Deserialize, Serialize};

use super::capture::frame::{FrameColorSpace, HdrMetadata, MasteringDisplay};
use super::stream::video::{BitDepth, NegotiatedVideoFormat, TransferFunction, VideoCodec};

pub(crate) fn windows_basename(path: &str) -> &str {
	path.rsplit(['/', '\\']).next().unwrap_or(path)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoHdrMode {
	#[default]
	Off,
	Auto,
	ExplicitSdr,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoHdrBackend {
	#[default]
	Auto,
	VulkanItm,
	TrueHdr,
}

/// Sparse application settings. Units and defaults are shared by validation and the editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoHdrConfig {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_mode: Option<AutoHdrMode>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_backend: Option<AutoHdrBackend>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_peak_nits: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_sdr_white_nits: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_middle_gray_nits: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_intensity_percent: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_contrast_percent: Option<u16>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auto_hdr_saturation_percent: Option<u16>,
}

impl AutoHdrConfig {
	pub(crate) fn game_mode_defaults() -> Self {
		Self {
			auto_hdr_mode: Some(AutoHdrMode::Auto),
			..Self::default()
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AutoHdrParameters {
	pub peak_nits: u16,
	pub sdr_white_nits: u16,
	pub middle_gray_nits: u16,
	pub intensity_percent: u16,
	pub contrast_percent: u16,
	pub saturation_percent: u16,
}

pub(crate) const HLG_REFERENCE_PEAK_NITS: u16 = 1000;

macro_rules! parameters {
	($($field:ident, $key:ident, $label:literal, $min:literal, $max:literal, $default:literal, $unit:literal;)*) => {
		impl AutoHdrConfig {
			pub(crate) const FIELDS: &'static [(&'static str, &'static str, u16, u16, u16, &'static str)] = &[
				$((stringify!($key), $label, $min, $max, $default, $unit),)*
			];

			pub(crate) fn with_overrides(self, overrides: Self) -> Self {
				Self {
					auto_hdr_mode: overrides.auto_hdr_mode.or(self.auto_hdr_mode),
					auto_hdr_backend: overrides.auto_hdr_backend.or(self.auto_hdr_backend),
					$($key: overrides.$key.or(self.$key),)*
				}
			}

			pub(crate) fn from_tuning(tuning: AutoHdrTuning) -> Self {
				Self { $($key: tuning.$field,)* ..Self::default() }
			}

			pub(crate) fn parameters(self) -> AutoHdrParameters {
				AutoHdrParameters { $($field: self.$key.unwrap_or($default),)* }
			}

			pub(crate) fn validate(self, owner: &str) -> Result<(), String> {
				self.validate_overrides(owner)?;
				let parameters = self.parameters();
				if parameters.middle_gray_nits >= parameters.sdr_white_nits {
					return Err(format!("{owner}: auto_hdr_middle_gray_nits must be below auto_hdr_sdr_white_nits"));
				}
				if parameters.sdr_white_nits >= parameters.peak_nits {
					return Err(format!("{owner}: auto_hdr_sdr_white_nits must be below auto_hdr_peak_nits"));
				}
				Ok(())
			}

			pub(crate) fn validate_overrides(self, owner: &str) -> Result<(), String> {
				$(if self.$key.is_some_and(|value| !($min..=$max).contains(&value)) {
					return Err(format!("{owner}: {} must be in {}..={} {}", stringify!($key), $min, $max, $unit));
				})*
				if self.auto_hdr_middle_gray_nits.zip(self.auto_hdr_sdr_white_nits).is_some_and(|(gray, white)| gray >= white) {
					return Err(format!("{owner}: auto_hdr_middle_gray_nits must be below auto_hdr_sdr_white_nits"));
				}
				if self.auto_hdr_sdr_white_nits.zip(self.auto_hdr_peak_nits).is_some_and(|(white, peak)| white >= peak) {
					return Err(format!("{owner}: auto_hdr_sdr_white_nits must be below auto_hdr_peak_nits"));
				}
				Ok(())
			}
		}
	}
}

parameters! {
	peak_nits, auto_hdr_peak_nits, "Auto HDR peak", 100, 10000, 1000, "nit";
	sdr_white_nits, auto_hdr_sdr_white_nits, "Auto HDR SDR white", 80, 500, 203, "nit";
	middle_gray_nits, auto_hdr_middle_gray_nits, "Auto HDR middle gray", 1, 200, 36, "nit";
	intensity_percent, auto_hdr_intensity_percent, "Auto HDR intensity", 0, 100, 100, "%";
	contrast_percent, auto_hdr_contrast_percent, "Auto HDR contrast", 50, 200, 100, "%";
	saturation_percent, auto_hdr_saturation_percent, "Auto HDR saturation", 0, 200, 100, "%";
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientPermission {
	#[default]
	Unverified,
	Allow,
	AllowWithTuning(AutoHdrTuning),
	Veto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Primary {
	Game,
	Unidentified,
	Launcher,
	Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scene {
	pub primary: Primary,
	pub source: FrameColorSpace,
	pub mixed: bool,
	pub inseparable_overlay: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exclusion {
	Off,
	DeviceVeto,
	UnverifiedDevice,
	NoPrimary,
	Launcher,
	MixedScene,
	NativeHdr,
	UnidentifiedGame,
	EightBit,
	SdrDestination,
	UnsupportedProfile,
	HlgRequiresExplicitSdr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expansion {
	Excluded(Exclusion),
	Convert(SdrToHdr),
}

/// Conversion of an SDR base in the video pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SdrToHdr {
	VulkanItm(AutoHdrParameters),
	TrueHdr {
		parameters: AutoHdrParameters,
		fallback: bool,
	},
	/// Keep the negotiated HDR transfer when a visible SDR layer cannot be separated.
	ReferenceWhite(u16),
}

pub(crate) fn frame_status(
	hdr: bool,
	conversion: Option<SdrToHdr>,
) -> Option<moonshine_management::dto::AutoHdrStatus> {
	use moonshine_management::dto::AutoHdrStatus;

	hdr.then_some(match conversion {
		Some(SdrToHdr::VulkanItm(_)) => AutoHdrStatus::VulkanItm,
		Some(SdrToHdr::TrueHdr { .. }) => AutoHdrStatus::TrueHdr,
		Some(SdrToHdr::ReferenceWhite(_)) | None => AutoHdrStatus::Inactive,
	})
}

impl SdrToHdr {
	pub(crate) fn expands(self) -> bool {
		matches!(self, Self::VulkanItm(_) | Self::TrueHdr { .. })
	}
}

impl Expansion {
	pub(crate) fn conversion(self) -> Option<SdrToHdr> {
		match self {
			Self::Convert(conversion) => Some(conversion),
			_ => None,
		}
	}
}

pub(crate) fn decide(
	config: AutoHdrConfig,
	client: ClientPermission,
	format: NegotiatedVideoFormat,
	scene: Scene,
) -> Expansion {
	static TRUE_HDR_CONFIGURED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
	let true_hdr_configured = *TRUE_HDR_CONFIGURED
		.get_or_init(|| std::env::var_os("MOONSHINE_TRUEHDR_LIBRARY").is_some_and(|path| !path.is_empty()));
	decide_with_runtime(config, client, format, scene, true_hdr_configured)
}

fn decide_with_runtime(
	config: AutoHdrConfig,
	client: ClientPermission,
	format: NegotiatedVideoFormat,
	scene: Scene,
	true_hdr_configured: bool,
) -> Expansion {
	use Exclusion::*;

	let mode = config.auto_hdr_mode.unwrap_or_default();
	let exclusion = match (mode, client, scene) {
		(AutoHdrMode::Off, _, _) => Off,
		(_, ClientPermission::Veto, _) => DeviceVeto,
		(_, ClientPermission::Unverified, _) => UnverifiedDevice,
		(
			_,
			_,
			Scene {
				primary: Primary::Missing,
				..
			},
		) => NoPrimary,
		(
			_,
			_,
			Scene {
				primary: Primary::Launcher,
				..
			},
		) => Launcher,
		(_, _, Scene { mixed: true, .. }) => MixedScene,
		(_, _, scene) if scene.source.is_hdr() => NativeHdr,
		(
			AutoHdrMode::Auto,
			_,
			Scene {
				primary: Primary::Unidentified,
				..
			},
		) => UnidentifiedGame,
		_ if format.bit_depth != BitDepth::Ten => EightBit,
		_ if !format.hdr || !matches!(format.transfer, TransferFunction::Pq | TransferFunction::Hlg) => SdrDestination,
		_ if !matches!(format.codec, VideoCodec::Hevc | VideoCodec::Av1 | VideoCodec::PyroWave) => UnsupportedProfile,
		_ if format.transfer == TransferFunction::Hlg && mode != AutoHdrMode::ExplicitSdr => HlgRequiresExplicitSdr,
		_ => {
			let parameters = config.parameters();
			let backend = config.auto_hdr_backend.unwrap_or_default();
			return Expansion::Convert(if scene.inseparable_overlay {
				SdrToHdr::ReferenceWhite(parameters.sdr_white_nits)
			} else if backend == AutoHdrBackend::TrueHdr
				|| (backend == AutoHdrBackend::Auto && true_hdr_configured && parameters.true_hdr_compatible())
			{
				SdrToHdr::TrueHdr {
					parameters,
					fallback: backend == AutoHdrBackend::Auto,
				}
			} else {
				SdrToHdr::VulkanItm(parameters)
			});
		},
	};
	Expansion::Excluded(exclusion)
}

impl AutoHdrParameters {
	pub(crate) fn true_hdr_compatible(self) -> bool {
		(400..=2000).contains(&self.peak_nits)
			&& self.middle_gray_nits == AutoHdrConfig::default().parameters().middle_gray_nits
			&& self.intensity_percent == 100
	}

	/// The synthetic mastering target, in 0.0001 nits. Actual content light
	/// levels remain unknown without measurements.
	pub(crate) fn mastering(self) -> HdrMetadata {
		let white = u32::from(self.sdr_white_nits);
		let headroom = u32::from(self.peak_nits) - white;
		let peak = white * 10_000 + headroom * u32::from(self.intensity_percent) * 100;
		HdrMetadata {
			mastering: Some(MasteringDisplay {
				max_luminance: peak,
				min_luminance: 0,
				..MasteringDisplay::HDR10_FALLBACK
			}),
			max_cll: None,
			max_fall: None,
			assumed: false,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::{ChromaFormat, ColorRange};

	fn pq() -> NegotiatedVideoFormat {
		NegotiatedVideoFormat::hdr10(VideoCodec::Hevc, ChromaFormat::Yuv420, ColorRange::Limited)
	}

	#[test]
	fn selection_matrix_keeps_native_color_and_requires_supported_hevc() {
		use Exclusion::*;
		use FrameColorSpace::*;
		use Primary::{Game, Missing, Unidentified};

		let eight = NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Eight,
			ColorRange::Limited,
		);
		let ten = NegotiatedVideoFormat::sdr(
			VideoCodec::Hevc,
			ChromaFormat::Yuv420,
			BitDepth::Ten,
			ColorRange::Limited,
		);
		let pyrowave = NegotiatedVideoFormat::hdr10(VideoCodec::PyroWave, ChromaFormat::Yuv420, ColorRange::Limited);
		let eligible = Expansion::Convert(SdrToHdr::VulkanItm(AutoHdrConfig::default().parameters()));
		let allow = ClientPermission::Allow;
		let auto = AutoHdrMode::Auto;
		let explicit = AutoHdrMode::ExplicitSdr;
		let blocked = Expansion::Excluded;
		for (mode, permission, format, primary, source, mixed, expected) in [
			(AutoHdrMode::Off, allow, pq(), Game, Srgb, false, blocked(Off)),
			(
				explicit,
				ClientPermission::Veto,
				pq(),
				Game,
				Srgb,
				false,
				blocked(DeviceVeto),
			),
			(
				explicit,
				ClientPermission::Unverified,
				pq(),
				Game,
				Srgb,
				false,
				blocked(UnverifiedDevice),
			),
			(auto, allow, pq(), Missing, Srgb, false, blocked(NoPrimary)),
			(auto, allow, pq(), Primary::Launcher, Srgb, false, blocked(Launcher)),
			(explicit, allow, pq(), Primary::Launcher, Srgb, false, blocked(Launcher)),
			(auto, allow, pq(), Unidentified, Srgb, false, blocked(UnidentifiedGame)),
			(explicit, allow, pq(), Unidentified, Srgb, false, eligible),
			(auto, allow, pq(), Game, Srgb, false, eligible),
			(explicit, allow, pq(), Game, Bt2020Pq, false, blocked(NativeHdr)),
			(auto, allow, pq(), Game, ScrgbLinear, false, blocked(NativeHdr)),
			(explicit, allow, pq(), Unidentified, Srgb, true, blocked(MixedScene)),
			(explicit, allow, eight, Game, Srgb, false, blocked(EightBit)),
			(explicit, allow, ten, Game, Srgb, false, blocked(SdrDestination)),
			(explicit, allow, pyrowave, Game, Srgb, false, eligible),
		] {
			let config = AutoHdrConfig {
				auto_hdr_mode: Some(mode),
				auto_hdr_backend: Some(AutoHdrBackend::VulkanItm),
				..Default::default()
			};
			let scene = Scene {
				primary,
				source,
				mixed,
				inseparable_overlay: false,
			};
			assert_eq!(
				decide(config, permission, format, scene),
				expected,
				"{mode:?} {scene:?} {format:?}"
			);
		}
	}

	#[test]
	fn hdr_profiles_preserve_auto_hdr_mode_and_layer_policy() {
		let mut config = AutoHdrConfig {
			auto_hdr_mode: Some(AutoHdrMode::ExplicitSdr),
			auto_hdr_backend: Some(AutoHdrBackend::VulkanItm),
			..Default::default()
		};
		let scene = Scene {
			primary: Primary::Game,
			source: FrameColorSpace::Srgb,
			mixed: false,
			inseparable_overlay: false,
		};
		let format = pq();
		let decide = |config, format, scene| super::decide(config, ClientPermission::Allow, format, scene);
		assert!(matches!(
			decide(config, format, scene),
			Expansion::Convert(SdrToHdr::VulkanItm(_))
		));
		assert_eq!(
			decide(
				config,
				format,
				Scene {
					inseparable_overlay: true,
					..scene
				}
			),
			Expansion::Convert(SdrToHdr::ReferenceWhite(config.parameters().sdr_white_nits)),
		);
		for codec in [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::PyroWave] {
			for chroma in [ChromaFormat::Yuv420, ChromaFormat::Yuv444] {
				for range in [ColorRange::Limited, ColorRange::Full] {
					let pq = NegotiatedVideoFormat::hdr10(codec, chroma, range);
					let hlg = NegotiatedVideoFormat::hlg(codec, chroma, range);
					for (backend, expected) in [
						(AutoHdrBackend::VulkanItm, SdrToHdr::VulkanItm(config.parameters())),
						(
							AutoHdrBackend::TrueHdr,
							SdrToHdr::TrueHdr {
								parameters: config.parameters(),
								fallback: false,
							},
						),
					] {
						config.auto_hdr_backend = Some(backend);
						for (mode, format) in [(AutoHdrMode::Auto, pq), (AutoHdrMode::ExplicitSdr, hlg)] {
							config.auto_hdr_mode = Some(mode);
							assert_eq!(decide(config, format, scene), Expansion::Convert(expected));
							assert_eq!(
								decide(
									config,
									format,
									Scene {
										source: FrameColorSpace::Bt2020Pq,
										..scene
									}
								),
								Expansion::Excluded(Exclusion::NativeHdr),
							);
							assert_eq!(
								decide(
									config,
									format,
									Scene {
										inseparable_overlay: true,
										..scene
									}
								),
								Expansion::Convert(SdrToHdr::ReferenceWhite(config.parameters().sdr_white_nits)),
							);
						}
					}
					config.auto_hdr_mode = Some(AutoHdrMode::Auto);
					assert_eq!(
						decide(config, hlg, scene),
						Expansion::Excluded(Exclusion::HlgRequiresExplicitSdr)
					);
				}
			}
		}
		config.auto_hdr_backend = Some(AutoHdrBackend::Auto);
		assert!(matches!(
			decide_with_runtime(config, ClientPermission::Allow, format, scene, true),
			Expansion::Convert(SdrToHdr::TrueHdr { fallback: true, .. })
		));
		assert!(matches!(
			decide_with_runtime(config, ClientPermission::Allow, format, scene, false),
			Expansion::Convert(SdrToHdr::VulkanItm(_))
		));
		config.auto_hdr_intensity_percent = Some(50);
		assert!(matches!(
			decide_with_runtime(config, ClientPermission::Allow, format, scene, true),
			Expansion::Convert(SdrToHdr::VulkanItm(_))
		));
	}

	#[test]
	fn flattened_game_settings_share_defaults_and_validation() {
		use crate::app_scanner::overrides::ApplicationOverride;
		use crate::session::application::ApplicationConfig;

		let application = toml::from_str::<ApplicationConfig>("title = 'legacy'\ncommand = ['game']").unwrap();
		assert_eq!(application.auto_hdr, AutoHdrConfig::default());
		let game = toml::from_str::<ApplicationOverride>(
			"key = 'steam:42'\nauto_hdr_mode = 'explicit_sdr'\nauto_hdr_peak_nits = 750",
		)
		.unwrap();
		assert_eq!(game.auto_hdr.auto_hdr_mode, Some(AutoHdrMode::ExplicitSdr));
		assert_eq!(game.auto_hdr.parameters().peak_nits, 750);
		assert!(game.validate().is_ok());
		let invalid = toml::from_str::<ApplicationOverride>(
			"key = 'steam:42'\nauto_hdr_sdr_white_nits = 80\nauto_hdr_middle_gray_nits = 100",
		)
		.unwrap();
		assert!(invalid.validate().unwrap_err().contains("auto_hdr_middle_gray_nits"));
		assert!(toml::from_str::<ApplicationOverride>("key = 'steam:42'\nauto_hdr_typo = 750").is_err());
	}
}
